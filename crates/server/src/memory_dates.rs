//! Stored source dates (`memory_dates_v1`), so a date range reads one index instead of the
//! original sources of every memory. A mark per source table says which rows the stored dates
//! have seen; a background thread moves the marks. A read dates everything past them itself,
//! on its own snapshot: its answer is exact however far that thread got, or refused when too
//! much is left to date within one request (the one-time fill of an existing database).
use memento_ann::eligibility::{ACTIVE_CANDIDATE, visible_sql};
use memento_core::{Error, ReadTxn, Result, Store, memory_dates::FEEDS};
use rusqlite::{Connection, Row, params};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// `memory_dates_v1.kind`, which is also the search kind of the point.
pub const CANDIDATE: i64 = 1;
/// Rows of each table one background batch covers: under a second of reading on a slow disk.
const BATCH: i64 = 128;
const INTERVAL: Duration = Duration::from_secs(60);
/// What one read still dates itself. A minute of ordinary writing is far below both.
const UNSEEN_ROWS: i64 = 5_000;
const UNSEEN_MEMORIES: usize = 2_000;
pub const PREPARING: &str = "Memory dates are still being prepared after an update; try a period again later";

/// The memories whose date, scope, visibility or search points rows ?1 (exclusive) to ?2
/// (inclusive) of each table may have changed.
const CHANGED: [(&str, &str); 8] = [
    // A file read again moves to its new memory, so the date rule of the old one changes too.
    (
        "nodes",
        "SELECT n.id FROM node_versions n WHERE n.rowid>?1 AND n.rowid<=?2 AND n.version=(SELECT \
         max(x.version) FROM node_versions x WHERE x.id=n.id) \
         UNION ALL SELECT o.node_id FROM node_versions n CROSS JOIN media_files m ON m.node_id=n.id CROSS \
         JOIN media_files o ON o.sha256=m.sha256 WHERE n.rowid>?1 AND n.rowid<=?2",
    ),
    ("candidates", "SELECT id FROM candidates WHERE rowid>?1 AND rowid<=?2"),
    ("decisions", "SELECT candidate_id FROM candidate_decisions WHERE rowid>?1 AND rowid<=?2"),
    ("evidence", "SELECT target FROM graph_evidence WHERE rowid>?1 AND rowid<=?2"),
    (
        "references",
        "SELECT c.node_id FROM captured_media_refs r CROSS JOIN captured_media c ON c.sha256=r.sha256 \
         WHERE r.rowid>?1 AND r.rowid<=?2 AND c.node_id IS NOT NULL",
    ),
    // A forgotten source dates nothing and hides the candidates extracted from it.
    (
        "sources",
        "WITH gone AS MATERIALIZED (SELECT e.id FROM forgotten_sources f CROSS JOIN episodes e ON \
         e.source=f.source AND e.event_id=f.event_id WHERE f.rowid>?1 AND f.rowid<=?2) \
         SELECT g.target FROM gone CROSS JOIN graph_evidence g ON g.episode_id=gone.id \
         UNION ALL SELECT c.node_id FROM gone CROSS JOIN captured_media_refs r ON r.episode_id=gone.id \
         CROSS JOIN captured_media c ON c.sha256=r.sha256 WHERE c.node_id IS NOT NULL \
         UNION ALL SELECT c.id FROM gone CROSS JOIN extraction_runs r ON r.episode_id=gone.id CROSS JOIN \
         candidates c ON c.run_id=r.id",
    ),
    // Forgetting one memory of a file hides every memory of the same file.
    (
        "targets",
        "SELECT target FROM forgotten_targets WHERE rowid>?1 AND rowid<=?2 \
         UNION ALL SELECT c.node_id FROM forgotten_targets f CROSS JOIN media_files m ON m.node_id=f.target \
         CROSS JOIN captured_media c ON c.sha256=m.sha256 WHERE f.rowid>?1 AND f.rowid<=?2 AND c.node_id IS NOT NULL",
    ),
    (
        "vectors",
        "SELECT target FROM vector_items WHERE kind='node' AND seq>?1 AND seq<=?2 \
         UNION ALL SELECT target FROM vector_items WHERE kind='candidate' AND seq>?1 AND seq<=?2 \
         UNION ALL SELECT s.node_id FROM vector_items i CROSS JOIN segments s ON s.id=i.target WHERE \
         i.kind='segment' AND i.seq>?1 AND i.seq<=?2",
    ),
];

/// The rows `memory_dates_v1` should hold for the memories in ?1: those recall can show, dated
/// by their latest known original source. Captured files use their references, all else the
/// evidence of the current version.
static DATED: LazyLock<String> = LazyLock::new(|| {
    let latest = |sources: &str| {
        format!(
            "(SELECT max(julianday(e.occurred_at)) FROM {sources} AND e.occurred_at IS NOT NULL AND NOT EXISTS \
             (SELECT 1 FROM forgotten_sources f WHERE f.source=e.source AND f.event_id=e.event_id))"
        )
    };
    let scope = |name: &str| format!("EXISTS(SELECT 1 FROM json_each(iif(json_valid(l.scope),l.scope,'[]')) WHERE value='{name}')");
    format!(
        "WITH live AS MATERIALIZED (SELECT n.id,0 AS kind,n.version,n.scope,EXISTS(SELECT 1 FROM captured_media \
         cm WHERE cm.node_id=n.id) AS captured FROM json_each(?1) a CROSS JOIN node_versions n ON n.id=a.value AND \
         n.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=a.value) WHERE n.state='active' AND NOT \
         EXISTS (SELECT 1 FROM forgotten_targets f WHERE f.target=n.id) AND {} \
         UNION ALL SELECT c.id,1,1,c.scope,0 FROM json_each(?1) a CROSS JOIN candidates c ON c.id=a.value WHERE \
         {ACTIVE_CANDIDATE}),\
         dated AS MATERIALIZED (SELECT l.id,l.kind,iif(l.captured,{},{}) AS latest,{}+2*{} AS scopes FROM live l) \
         SELECT d.id,d.kind,coalesce(i.seq,-1),d.latest,d.scopes FROM dated d LEFT JOIN vector_items i ON \
         i.target=d.id AND i.kind=iif(d.kind=0,'node','candidate') WHERE d.latest IS NOT NULL \
         UNION ALL SELECT d.id,2,i.seq,d.latest,d.scopes FROM dated d CROSS JOIN segments s ON s.node_id=d.id CROSS \
         JOIN vector_items i ON i.target=s.id AND i.kind='segment' WHERE d.latest IS NOT NULL",
        visible_sql("n.id"),
        latest(
            "captured_media cm CROSS JOIN captured_media_refs r ON r.sha256=cm.sha256 CROSS JOIN episodes e ON \
             e.id=r.episode_id WHERE cm.node_id=l.id"
        ),
        latest(
            "graph_evidence g CROSS JOIN episodes e ON e.id=g.episode_id WHERE g.target=l.id AND g.version=l.version"
        ),
        scope("personal"),
        scope("professional"),
    )
});

const STORED: &str = "SELECT d.id,d.kind,d.point,d.latest,d.scopes FROM json_each(?1) a CROSS JOIN memory_dates_v1 d ON d.id=a.value";
const WALK: &str = "SELECT id,kind,point,latest,scopes FROM memory_dates_v1 WHERE latest>=?1 AND latest<?2 ORDER BY latest DESC,id";
/// Raw passages take most vector numbers, so this counts the memories' own: the last of the
/// next ?2 after ?1.
const NEXT_VECTORS: &str = "SELECT max(seq) FROM (SELECT seq FROM (SELECT * FROM (SELECT seq FROM vector_items WHERE \
    kind='node' AND seq>?1 ORDER BY seq LIMIT ?2) UNION ALL SELECT * FROM (SELECT seq FROM vector_items WHERE \
    kind='candidate' AND seq>?1 ORDER BY seq LIMIT ?2) UNION ALL SELECT * FROM (SELECT seq FROM vector_items WHERE \
    kind='segment' AND seq>?1 ORDER BY seq LIMIT ?2)) ORDER BY seq LIMIT ?2)";

/// One search point of a dated memory; the memory itself while it has none.
#[derive(Clone, Debug, PartialEq)]
pub struct Dated {
    pub id: String,
    pub kind: i64,
    pub point: i64,
    pub latest: f64,
    pub scopes: i64,
}
impl Dated {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self { id: row.get(0)?, kind: row.get(1)?, point: row.get(2)?, latest: row.get(3)?, scopes: row.get(4)? })
    }
    pub fn within(&self, scope: Option<&str>) -> bool {
        match scope {
            None => true,
            Some("personal") => self.scopes & 1 != 0,
            Some("professional") => self.scopes & 2 != 0,
            Some(_) => false,
        }
    }
}
/// The rows of one table a pass takes: after `mark` up to `end`, of `top`.
struct Span {
    feed: &'static str,
    changed: &'static str,
    mark: i64,
    end: i64,
    top: i64,
}
fn spans(db: &Connection, rows: i64) -> Result<Vec<Span>> {
    let mut statement = db.prepare_cached(&format!(
        "SELECT t.top,m.mark FROM ({FEEDS}) t JOIN memory_dates_marks_v1 m ON m.feed=t.feed WHERE t.feed=?1"
    ))?;
    CHANGED
        .iter()
        .map(|&(feed, changed)| {
            let (top, mark): (i64, i64) = statement.query_row([feed], |r| Ok((r.get(0)?, r.get(1)?)))?;
            let end = if feed == "vectors" && top - mark > rows {
                db.prepare_cached(NEXT_VECTORS)?.query_row([mark, rows], |r| r.get(0))?
            } else {
                top.min(mark.saturating_add(rows))
            };
            Ok(Span { feed, changed, mark, end, top })
        })
        .collect()
}
fn changed(db: &Connection, spans: &[Span]) -> Result<BTreeSet<String>> {
    let mut ids = BTreeSet::new();
    for span in spans.iter().filter(|span| span.end > span.mark) {
        let mut statement = db.prepare_cached(span.changed)?;
        for id in statement.query_map([span.mark, span.end], |r| r.get(0))? {
            ids.insert(id?);
        }
    }
    Ok(ids)
}
fn rows(db: &Connection, sql: &str, ids: &BTreeSet<String>) -> Result<Vec<Dated>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut statement = db.prepare_cached(sql)?;
    let rows = statement.query_map([serde_json::to_string(ids)?], Dated::read)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Every dated search point with `since <= latest < until` on this snapshot, newest first and
/// then by memory ID, until `visit` returns false.
pub fn walk(
    tx: &ReadTxn<'_>,
    since: f64,
    until: f64,
    mut visit: impl FnMut(&Dated) -> Result<bool>,
) -> Result<()> {
    let db = tx.sql();
    let unseen = spans(db, UNSEEN_ROWS)?;
    if unseen.iter().any(|span| span.end < span.top) {
        return Err(Error::Unavailable(PREPARING));
    }
    let ids = changed(db, &unseen)?;
    if ids.len() > UNSEEN_MEMORIES {
        return Err(Error::Unavailable(PREPARING));
    }
    let mut fresh = rows(db, &DATED, &ids)?;
    fresh.retain(|row| since <= row.latest && row.latest < until);
    let newest = |a: &Dated, b: &Dated| b.latest.total_cmp(&a.latest).then_with(|| a.id.cmp(&b.id));
    fresh.sort_by(newest);
    let mut fresh = fresh.iter().peekable();
    let mut statement = db.prepare_cached(WALK)?;
    let mut stored = statement.query([since, until])?;
    while let Some(row) = stored.next()? {
        let row = Dated::read(row)?;
        if ids.contains(&row.id) {
            continue;
        }
        while let Some(first) = fresh.next_if(|first| newest(first, &row).is_lt()) {
            if !visit(first)? {
                return Ok(());
            }
        }
        if !visit(&row)? {
            return Ok(());
        }
    }
    for row in fresh {
        if !visit(row)? {
            break;
        }
    }
    Ok(())
}

/// One background batch: dates what the next `batch` rows of every table changed, then moves the
/// marks past them. True while rows remain. Marks and rows change together, from one snapshot, and a
/// single thread runs this, so an interrupted or repeated batch loses nothing.
pub fn step(store: &Store, batch: i64) -> Result<bool> {
    type Point = (String, i64, i64);
    let points = |rows: Vec<Dated>| -> BTreeMap<Point, (f64, i64)> {
        rows.into_iter().map(|row| ((row.id, row.kind, row.point), (row.latest, row.scopes))).collect()
    };
    let (spans, stored, dated) = store.read(|tx| {
        let db = tx.sql();
        let spans = spans(db, batch)?;
        let ids = changed(db, &spans)?;
        let stored = rows(db, STORED, &ids)?;
        Ok((spans, points(stored), points(rows(db, &DATED, &ids)?)))
    })?;
    if spans.iter().any(|span| span.end > span.mark) {
        store.write(|tx| {
            let db = tx.sql();
            let mut delete = db.prepare_cached("DELETE FROM memory_dates_v1 WHERE id=?1 AND kind=?2 AND point=?3")?;
            for (id, kind, point) in stored.keys().filter(|key| !dated.contains_key(key)) {
                delete.execute(params![id, kind, point])?;
            }
            let mut put = db.prepare_cached(
                "INSERT OR REPLACE INTO memory_dates_v1(id,kind,point,latest,scopes) VALUES(?1,?2,?3,?4,?5)",
            )?;
            for (key, value) in dated.iter().filter(|(key, value)| stored.get(*key) != Some(*value)) {
                put.execute(params![key.0, key.1, key.2, value.0, value.1])?;
            }
            let mut mark = db.prepare_cached("UPDATE memory_dates_marks_v1 SET mark=?2 WHERE feed=?1")?;
            for span in spans.iter().filter(|span| span.end > span.mark) {
                mark.execute(params![span.feed, span.end])?;
            }
            Ok(())
        })?;
    }
    Ok(spans.iter().any(|span| span.end < span.top))
}

/// Never `eprintln!`: it panics on a closed stderr. A lost line is ignored.
fn log(line: serde_json::Value) {
    use std::io::Write as _;
    let _ = std::io::stderr().write_all(format!("memory_dates {line}\n").as_bytes());
}
/// Keeps the stored dates current until `stop`. Filling an existing database reads old sources
/// for hours, so between batches the disk stays free three times as long as a batch took.
pub fn follow_in_background(store: Arc<Store>, stop: Arc<AtomicBool>) -> std::io::Result<JoinHandle<()>> {
    thread::Builder::new().name("memento-dates".into()).spawn(move || {
        let (started, mut batches, mut current) = (Instant::now(), 0u64, false);
        let mut wait = INTERVAL;
        loop {
            crate::runtime::pause(&stop, wait);
            if stop.load(Ordering::Acquire) {
                return;
            }
            let at = Instant::now();
            let more = step(&store, BATCH);
            batches += 1;
            wait = match more {
                Ok(true) => at.elapsed() * 3,
                Ok(false) => {
                    if !current {
                        current = true;
                        log(json!({"current": true, "batches": batches, "seconds": started.elapsed().as_secs()}));
                    }
                    INTERVAL
                }
                Err(error) => {
                    log(json!({"error": error.to_string(), "retry_seconds": INTERVAL.as_secs()}));
                    INTERVAL
                }
            };
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn plan(db: &Connection, sql: &str) -> Vec<String> {
        let mut statement = db.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let bound = vec![rusqlite::types::Value::Null; statement.parameter_count()];
        statement
            .query_map(rusqlite::params_from_iter(bound), |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }
    // Tables are entered only by key or by the new rows after a mark: no statement here may
    // read a whole one, however large it grows.
    #[test]
    fn stored_dates_never_scan_a_source_table() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        store
            .read(|tx| {
                let statements = CHANGED.iter().map(|(_, sql)| *sql).chain([DATED.as_str(), NEXT_VECTORS, STORED, WALK, FEEDS]);
                for sql in statements {
                    for line in plan(tx.sql(), sql) {
                        let scan = line.strip_prefix("SCAN ").map(|rest| rest.split_whitespace().next().unwrap());
                        // Bound IDs, and rows an earlier part of the statement has just made.
                        let small = ["a", "gone", "l", "d", "json_each", "CONSTANT"];
                        assert!(scan.is_none_or(|table| small.contains(&table) || table.starts_with('(')), "{line}\n{sql}");
                    }
                }
                let walk = plan(tx.sql(), WALK);
                assert_eq!(walk, ["SEARCH memory_dates_v1 USING COVERING INDEX memory_dates_latest_v1 (latest>? AND latest<?)"]);
                Ok(())
            })
            .unwrap();
    }
}
