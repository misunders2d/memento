//! Whole-prompt exact-name lookup (J2). A process-local phrase index over the
//! append-only name sources (entity node versions, merge aliases, entity
//! candidates), caught up by rowid on each read cut. It only proposes targets:
//! visibility, current version, merges, forgetting and scope are decided live by
//! the caller's SQL on its own cut, so a stale phrase is never exposed.
//!
//! The service registers it before serving and builds it in the background; until that
//! build is ready, `lookup` returns `Building` and the caller keeps main's selection
//! alone (whole-prompt names are additive only) and reports reduced coverage.
//! Each completed build logs its size and time (`name_index_build`): the tripwire for
//! moving to a writer-maintained SQLite phrase table.
use memento_core::{Result, Store};
use memento_domain::unicode::{collision_tokens, name_tokens};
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
// Widest posting list a collision check reads (every version of every name or alias spelling
// one token). A wider one is not evidence either way: the caller declines.
const TOKEN_ROWS: usize = 256;
const BUILD_BUDGET_MS: u128 = 3_000;

#[derive(Default, Debug, PartialEq)]
pub struct NameIndex {
    // rowid watermarks per source, then memory_types' max rowid (entity typing).
    marks: [i64; 4],
    // First token -> (whole token sequence -> source rows that spell it).
    by_first: HashMap<String, HashMap<Vec<String>, Vec<(Kind, i64)>>>,
    // Collision token (see `collision_tokens`) -> source rows spelling it anywhere in the name,
    // gloss included. Collision evidence only; no lookup of a name reads it.
    by_token: HashMap<String, Vec<(Kind, i64)>>,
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
                let mut spelled = collision_tokens(&text);
                spelled.sort();
                spelled.dedup();
                for token in spelled {
                    self.by_token.entry(token).or_default().push((*kind, rowid));
                }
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
    /// The bound is checked every 1024 compared names and postings (one heavy first-token
    /// bucket cannot run past it) and again before the final sort (recheck2-B #4).
    fn lookup(&self, prompt: &[String], until: Instant) -> Result<Vec<(Kind, i64)>> {
        let expired = || {
            (Instant::now() >= until)
                .then_some(memento_core::Error::Unavailable(memento_core::store::READ_DEADLINE))
        };
        let mut found = HashSet::new();
        let mut work = 0usize;
        for (start, token) in prompt.iter().enumerate() {
            if let Some(error) = expired() {
                return Err(error);
            }
            let Some(names) = self.by_first.get(token) else {
                continue;
            };
            for (name, rows) in names {
                work += 1 + rows.len();
                if work >= 1024 {
                    work = 0;
                    if let Some(error) = expired() {
                        return Err(error);
                    }
                }
                if prompt[start..].starts_with(name) {
                    found.extend(rows.iter().copied());
                }
            }
        }
        if let Some(error) = expired() {
            return Err(error);
        }
        let mut found = found.into_iter().collect::<Vec<_>>();
        found.sort();
        Ok(found)
    }
    /// Source rows spelling `token` anywhere (collision tokens), at most `TOKEN_ROWS` of them;
    /// `None` when there are more. The copy stops one past the cap, so a wide posting list never
    /// costs more than the cap while the index lock is held.
    fn token_rows(&self, token: &str) -> Option<Vec<(Kind, i64)>> {
        let mut rows = self
            .by_token
            .get(token)
            .map(|postings| postings.iter().copied().take(TOKEN_ROWS + 1).collect::<Vec<_>>())
            .unwrap_or_default();
        (rows.len() <= TOKEN_ROWS).then(|| {
            rows.sort();
            rows
        })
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
        for (token, postings) in &self.by_token {
            bytes += 64 + token.len() + 16 * postings.capacity();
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
    // Registered at service start; the background build owns it until it is ready.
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
/// A request's view of the whole-prompt index. Only `Ready` proposes names; otherwise the
/// caller keeps main's selection alone and reports reduced coverage.
#[derive(Debug, PartialEq)]
pub enum Lookup {
    Ready(Vec<(Kind, i64)>),
    // Not built yet for this database (startup build running or retrying, or never
    // registered). A request never builds it.
    Building,
    // Another request held the index past this request's deadline.
    Busy,
}
impl Lookup {
    pub fn coverage(&self) -> Option<&'static str> {
        match self {
            Self::Ready(_) => None,
            Self::Building => Some("building"),
            Self::Busy => Some("busy"),
        }
    }
}
/// Rows (by source and rowid) spelling a whole name contained in `prompt`, read at the
/// caller's cut. Rows newer than that cut may be proposed; the caller's live SQL simply
/// does not find them. The index lock is waited for only until `until`, and the token
/// match stops there too; catch-up SQL is bounded by the caller's progress handler.
pub fn lookup(db: &Connection, prompt: &[String], until: Instant) -> Result<Lookup> {
    Ok(match with_ready(db, until, |index| index.lookup(prompt, until))? {
        Ok(found) => Lookup::Ready(found),
        Err(state) => state,
    })
}
/// The source rows spelling the collision `token` anywhere in their name (see
/// `memento_domain::unicode::collision_tokens`), read at the caller's cut under the same lock,
/// building and busy rules as [`lookup`]. `None` when that cannot be shown complete: index not
/// ready, lock busy until `until`, or more than `TOKEN_ROWS` postings. A proposal only: the
/// caller re-reads every row live.
pub fn token_rows(db: &Connection, token: &str, until: Instant) -> Result<Option<Vec<(Kind, i64)>>> {
    Ok(with_ready(db, until, |index| Ok(index.token_rows(token)))?.ok().flatten())
}
// Runs `read` on this database's ready index after catching it up to the caller's cut;
// `Err(Building | Busy)` when it cannot, never building one itself.
fn with_ready<T>(
    db: &Connection,
    until: Instant,
    read: impl FnOnce(&NameIndex) -> Result<T>,
) -> Result<std::result::Result<T, Lookup>> {
    let uuid = uuid(db)?;
    let mut indexes = loop {
        match INDEXES.try_lock() {
            Ok(guard) => break guard,
            Err(std::sync::TryLockError::Poisoned(_)) => {
                return Err(memento_core::Error::Unavailable("Name index requires recovery"));
            }
            Err(std::sync::TryLockError::WouldBlock) if Instant::now() < until => {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            Err(std::sync::TryLockError::WouldBlock) => return Ok(Err(Lookup::Busy)),
        }
    };
    let Some(Slot::Ready(index)) = indexes.get_mut(&uuid) else {
        return Ok(Err(Lookup::Building));
    };
    index.catch_up(db)?;
    Ok(Ok(read(index)?))
}
/// Registers this database's index as building. Called synchronously at service start,
/// before any request is served, so a request never finds an unregistered slot to build.
pub fn register(store: &Store) -> Result<String> {
    let uuid = store.read(|tx| uuid(tx.sql()))?;
    let mut indexes = locked()?;
    if !matches!(indexes.get(&uuid), Some(Slot::Ready(_))) {
        indexes.insert(uuid.clone(), Slot::Building);
    }
    Ok(uuid)
}
// One full build on its own read; on success the slot becomes ready.
fn build(store: &Store, uuid: &str) -> Result<()> {
    let mut index = NameIndex::default();
    store.read(|tx| index.catch_up(tx.sql()))?;
    let mut indexes = locked()?;
    if matches!(indexes.get(uuid), Some(Slot::Building)) {
        indexes.insert(uuid.to_owned(), Slot::Ready(index));
    }
    Ok(())
}
/// Builds a registered database's index on its own thread and read; requests meanwhile
/// keep main's selection and report `building`. A failed build is retried by this thread
/// (1 s doubling to 60 s) until it succeeds or `stop` is set; requests never build.
pub fn build_in_background(
    store: Arc<Store>,
    uuid: String,
    stop: Arc<std::sync::atomic::AtomicBool>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    use std::sync::atomic::Ordering;
    std::thread::Builder::new().name("name-index".into()).spawn(move || {
        let mut wait = std::time::Duration::from_secs(1);
        while !stop.load(Ordering::Acquire) {
            if build(&store, &uuid).is_ok() {
                return;
            }
            use std::io::Write as _;
            let _ = std::io::stderr().write_all(b"name_index_build_failed {\"retry\":true}\n");
            let until = Instant::now() + wait;
            while Instant::now() < until && !stop.load(Ordering::Acquire) {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            wait = (wait * 2).min(std::time::Duration::from_secs(60));
        }
    })
}
/// Registers and builds synchronously (tests and tools that need the index ready).
#[cfg(test)]
pub fn build_now(store: &Store) {
    let uuid = register(store).unwrap();
    build(store, &uuid).unwrap();
}

#[cfg(test)]
pub fn propose(index: &NameIndex, prompt: &[String]) -> Vec<(Kind, i64)> {
    index.lookup(prompt, Instant::now() + std::time::Duration::from_secs(3600)).unwrap()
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

// Recheck-B prior #4: request lock admission and token matching stop at the request's
// bound. A held index lock yields `Busy` by the bound (never an unbounded wait), and a
// bound reached during matching fails as the read deadline.
#[cfg(test)]
mod admission_tests {
    use super::*;
    use std::time::Duration;
    #[test]
    fn held_index_lock_and_long_matching_stop_at_the_request_bound() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        build_now(&store);
        let prompt: Vec<String> = (0..5000).map(|i| format!("token{i}")).collect();
        let (held, release) = (std::sync::Barrier::new(2), std::sync::Barrier::new(2));
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let _guard = INDEXES.lock().unwrap();
                held.wait();
                release.wait();
            });
            held.wait();
            let started = Instant::now();
            let result = store.read(|tx| lookup(tx.sql(), &prompt, started + Duration::from_millis(30))).unwrap();
            let waited = started.elapsed();
            release.wait();
            assert_eq!(result, Lookup::Busy);
            assert!(waited < Duration::from_millis(500), "lock admission waited {waited:?}");
        });
        // Uncontended, an expired bound stops token matching as the read deadline.
        let mut index = NameIndex::default();
        store.read(|tx| index.catch_up(tx.sql())).unwrap();
        let expired = index.lookup(&prompt, Instant::now() - Duration::from_millis(1));
        assert!(
            matches!(expired, Err(memento_core::Error::Unavailable(memento_core::store::READ_DEADLINE))),
            "{expired:?}"
        );
    }
}
