//! Whole-prompt exact-name lookup (J2). A process-local phrase index over the
//! append-only name sources (entity node versions, merge aliases, entity
//! candidates), caught up by rowid on each read cut. It only proposes targets:
//! visibility, current version, merges, forgetting and scope are decided live by
//! the caller's SQL on its own cut, so a stale phrase is never exposed.
//!
//! The service builds it once in the background at startup; until that build is
//! ready, `lookup` returns `None` and the caller uses the previous bounded lookup.
//! Each completed build logs its size and time (`name_index_build`): the tripwire for
//! moving to a writer-maintained SQLite phrase table.
use memento_core::{Result, Store};
use memento_domain::unicode::name_tokens;
use rusqlite::Connection;
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, LazyLock, Mutex},
    time::Instant,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    Node,
    Alias,
    Candidate,
}
// Each source reads strictly in rowid order and its watermark follows the last row
// indexed, so a read interrupted part-way (deadline, error) resumes after that row and
// never indexes a row twice. Nodes index the same 240-character spelling the live
// containment check reads.
const SOURCES: [(Kind, &str); 3] = [
    // Every version of every entity node: the caller keeps only current names.
    (
        Kind::Node,
        "SELECT rowid,substr(text,1,240) FROM node_versions n WHERE rowid>?1 AND rowid<=?2 AND (n.type IN \
        ('person','organization','project','concept','place','tool') OR EXISTS(SELECT 1 FROM memory_types t \
        WHERE t.name=n.type AND t.category='entity')) ORDER BY rowid",
    ),
    (Kind::Alias, "SELECT rowid,text FROM alias_fts WHERE rowid>?1 AND rowid<=?2 ORDER BY rowid"),
    (
        Kind::Candidate,
        "SELECT rowid,text FROM candidates WHERE rowid>?1 AND rowid<=?2 AND kind='entity' ORDER BY rowid",
    ),
];
const TABLES: [&str; 3] = ["node_versions", "alias_fts", "candidates"];
// Tripwire (J2 reuse decision): past either bound the in-memory cache gives way to a
// writer-maintained SQLite phrase table.
const BYTES_BUDGET: usize = 256 << 20;
const BUILD_BUDGET_MS: u128 = 3_000;

#[derive(Default, Debug, PartialEq)]
pub struct NameIndex {
    // rowid watermarks per source, then memory_types' max rowid (entity typing).
    marks: [i64; 4],
    // First token -> (whole token sequence -> source rows that spell it).
    by_first: HashMap<String, HashMap<Vec<String>, Vec<(Kind, i64)>>>,
    // Set while a build from scratch is incomplete; cleared and logged when it completes.
    building: Option<Instant>,
}
impl NameIndex {
    fn catch_up(&mut self, db: &Connection) -> Result<()> {
        let max = |table: &str| -> Result<i64> {
            Ok(db.query_row(&format!("SELECT coalesce(max(rowid),0) FROM {table}"), [], |r| r.get(0))?)
        };
        let tops = [max(TABLES[0])?, max(TABLES[1])?, max(TABLES[2])?, max("memory_types")?];
        // A reader on an older cut than the index needs nothing: the index is a superset
        // and live SQL drops rows that cut cannot see. A newer entity typing rebuilds;
        // append-only sources otherwise only extend.
        if tops[3] > self.marks[3] {
            *self = Self { building: Some(Instant::now()), ..Self::default() };
            self.marks[3] = tops[3];
        } else if self.marks == [0; 4] && tops.iter().any(|top| *top > 0) && self.building.is_none() {
            self.building = Some(Instant::now());
        }
        for (i, (kind, sql)) in SOURCES.iter().enumerate() {
            if tops[i] <= self.marks[i] {
                continue;
            }
            let mut statement = db.prepare_cached(sql)?;
            let mut found = statement.query(rusqlite::params![self.marks[i], tops[i]])?;
            while let Some(row) = found.next()? {
                let (rowid, text): (i64, String) = (row.get(0)?, row.get(1)?);
                let tokens = name_tokens(&text);
                if let Some(first) = tokens.first().cloned() {
                    self.by_first
                        .entry(first)
                        .or_default()
                        .entry(tokens)
                        .or_default()
                        .push((*kind, rowid));
                }
                self.marks[i] = rowid;
            }
            self.marks[i] = tops[i];
        }
        if let Some(started) = self.building.take() {
            report(self, started.elapsed().as_millis());
        }
        Ok(())
    }
    /// Source rows whose whole name appears as a contiguous token window anywhere in
    /// `prompt`; no token cap, no ranking before containment.
    fn lookup(&self, prompt: &[String]) -> Vec<(Kind, i64)> {
        let mut found = HashSet::new();
        for (start, token) in prompt.iter().enumerate() {
            let Some(names) = self.by_first.get(token) else {
                continue;
            };
            for (name, rows) in names {
                if prompt[start..].starts_with(name) {
                    found.extend(rows.iter().copied());
                }
            }
        }
        let mut found = found.into_iter().collect::<Vec<_>>();
        found.sort();
        found
    }
    /// Indexed rows (R) and an estimate of the heap they hold: map entries, token
    /// strings and postings.
    fn size(&self) -> (usize, usize) {
        let (mut rows, mut bytes) = (0, 0);
        for (first, names) in &self.by_first {
            bytes += 64 + first.len();
            for (name, postings) in names {
                rows += postings.len();
                bytes += 80 + name.iter().map(|t| 24 + t.len()).sum::<usize>() + 16 * postings.capacity();
            }
        }
        (rows, bytes)
    }
}

/// One stderr line per completed build: rows, estimated bytes, build time, and whether
/// either tripwire bound was crossed.
fn report(index: &NameIndex, build_ms: u128) {
    let (rows, bytes) = index.size();
    let over = bytes > BYTES_BUDGET || build_ms > BUILD_BUDGET_MS;
    let line = format!(
        "name_index_build {}",
        serde_json::json!({"rows": rows, "approx_bytes": bytes, "build_ms": build_ms, "over_budget": over})
    );
    #[cfg(test)]
    if let Ok(mut lines) = LINES.lock() {
        lines.push(line.clone());
    }
    // Never `eprintln!`: it panics on a closed stderr. A lost line is ignored.
    use std::io::Write as _;
    let _ = std::io::stderr().write_all(format!("{line}\n").as_bytes());
}
#[cfg(test)]
pub static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());

enum Slot {
    // The startup build is still reading: callers use the previous bounded lookup.
    Building,
    Ready(NameIndex),
}
static INDEXES: LazyLock<Mutex<HashMap<String, Slot>>> = LazyLock::new(Default::default);
fn uuid(db: &Connection) -> Result<String> {
    Ok(db.query_row("SELECT db_uuid FROM runtime_state WHERE singleton=1", [], |r| r.get(0))?)
}
fn locked() -> Result<std::sync::MutexGuard<'static, HashMap<String, Slot>>> {
    INDEXES
        .lock()
        .map_err(|_| memento_core::Error::Unavailable("Name index requires recovery"))
}

/// Rows (by source and rowid) spelling a whole name contained in `prompt`, read at
/// the caller's cut. Rows newer than that cut may be proposed; the caller's live
/// SQL simply does not find them. `None` while the startup build is not ready.
pub fn lookup(db: &Connection, prompt: &[String]) -> Result<Option<Vec<(Kind, i64)>>> {
    let uuid = uuid(db)?;
    let mut indexes = locked()?;
    // One live database per process: another database replaces the index, never accumulates.
    if !indexes.contains_key(&uuid) {
        indexes.clear();
    }
    // Without a startup build for this database (none started, or it failed) the request
    // builds; an interrupted build keeps its rows and resumes on the next request.
    let slot = indexes.entry(uuid).or_insert_with(|| Slot::Ready(NameIndex::default()));
    let Slot::Ready(index) = slot else {
        return Ok(None);
    };
    index.catch_up(db)?;
    Ok(Some(index.lookup(prompt)))
}

/// Builds this database's index on its own thread and read; requests meanwhile use the
/// previous bounded lookup. A failed build is dropped and the next request builds.
pub fn build_in_background(store: Arc<Store>) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new().name("name-index".into()).spawn(move || {
        let Ok(uuid) = store.read(|tx| uuid(tx.sql())) else {
            return;
        };
        match locked() {
            Ok(mut indexes) if !matches!(indexes.get(&uuid), Some(Slot::Ready(_))) => {
                indexes.retain(|key, _| *key == uuid);
                indexes.insert(uuid.clone(), Slot::Building);
            }
            _ => return,
        }
        let mut index = NameIndex::default();
        let built = store.read(|tx| index.catch_up(tx.sql()));
        if let Ok(mut indexes) = locked() {
            if matches!(indexes.get(&uuid), Some(Slot::Building)) {
                match built {
                    Ok(()) => indexes.insert(uuid, Slot::Ready(index)),
                    Err(_) => indexes.remove(&uuid),
                };
            }
        }
    })
}

#[cfg(test)]
pub fn rebuilt(db: &Connection) -> Result<NameIndex> {
    let mut index = NameIndex::default();
    index.catch_up(db)?;
    Ok(index)
}
#[cfg(test)]
pub fn incremental(db: &Connection, index: &mut NameIndex) -> Result<()> {
    index.catch_up(db)
}
#[cfg(test)]
pub fn mark_building(db: &Connection) -> Result<()> {
    let uuid = uuid(db)?;
    let mut indexes = locked()?;
    indexes.clear();
    indexes.insert(uuid, Slot::Building);
    Ok(())
}
#[cfg(test)]
pub fn normalized(index: &NameIndex) -> Vec<(Vec<String>, Vec<(Kind, i64)>)> {
    let mut out = index
        .by_first
        .values()
        .flat_map(|names| names.iter().map(|(name, rows)| {
            let mut rows = rows.clone();
            rows.sort();
            (name.clone(), rows)
        }))
        .collect::<Vec<_>>();
    out.sort();
    out
}
