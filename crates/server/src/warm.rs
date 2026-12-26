//! Keeps the small tables that every recall reads in the system's file cache.
//!
//! Names, aliases, candidates and their word indexes are less than one hundredth of the
//! database, and a recall reads them in thousands of places. Whatever reads much of the rest
//! once, such as a backup or an import, pushes them out, and then each question waits for the
//! disk until its own names have been read again. Reading them all every minute tells the
//! system that they are in use; while they are in memory that takes a fraction of a second.
use crate::{memory_log::active, runtime::pause};
use memento_core::{Result, Store};
use rusqlite::{Connection, OpenFlags};
use serde_json::json;
use std::{
    io::Write,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

const EVERY: Duration = Duration::from_secs(60);
/// Longest read of one table: a longer one would hold back the write-ahead log. What it reached
/// is in memory, so the next round gets further.
const ONE: Duration = Duration::from_secs(10);
/// More than this is not small any more: the round ends, and says so.
const MOST: u64 = 1 << 30;
/// Pages between two looks at the clock and at `stop`.
const LOOK: usize = 256;
/// `LOOK` pages from memory take a few milliseconds. When they take longer, the disk is read,
/// and recalls get it for as long again.
const DISK: Duration = Duration::from_millis(40);
/// A round that takes longer has read much from the disk and is logged.
const SLOW: Duration = Duration::from_secs(10);
/// The large tables that recall also reads, the evidence and the messages, are not among them.
const TABLES: &str = "SELECT name FROM sqlite_master WHERE rootpage>0 AND tbl_name IN (\
    'node_versions','node_stats','node_fts_data','node_fts_idx','node_fts_content','node_fts_docsize',\
    'node_fts_documents','alias_fts_data','alias_fts_idx','alias_fts_content','alias_fts_docsize',\
    'candidates','candidate_decisions','candidate_entity_matches','candidate_fts_data','candidate_fts_idx',\
    'candidate_fts_content','candidate_fts_docsize','edge_versions','entity_merges','forgotten_targets',\
    'memory_types','memory_dates_v1','recall_population_v1','historical_parked_candidates') ORDER BY name";

/// Off with `MEMENTO_KEEP_NAMES_IN_MEMORY=0`.
pub(crate) fn wanted() -> bool {
    std::env::var("MEMENTO_KEEP_NAMES_IN_MEMORY").map_or(true, |v| v != "0")
}
/// Reads until `stop`.
pub(crate) fn run(store: &Store, stop: &AtomicBool) {
    while !stop.load(Ordering::Acquire) {
        let step = active("keep_names_in_memory");
        let start = Instant::now();
        let read = open(store).and_then(|db| round(&db, stop, MOST));
        drop(step);
        let ms = start.elapsed().as_millis() as u64;
        // A closed error output must not end the service.
        let mut log = std::io::stderr().lock();
        let _ = match read {
            Ok(bytes) if start.elapsed() > SLOW || bytes >= MOST => {
                writeln!(log, "keep_names_in_memory {}", json!({"mb": bytes >> 20, "ms": ms, "too_much": bytes >= MOST}))
            }
            Ok(_) => Ok(()),
            Err(error) => writeln!(log, "Reading the name tables failed ({}); tried again", memento_domain::jobs::error_category(&error)),
        };
        drop(log);
        pause(stop, EVERY);
    }
}
/// A connection of its own, for one round: the pages that the recalls' connections keep are worth
/// more than these, and `compact` may put another file in the place of this one.
fn open(store: &Store) -> Result<Connection> {
    let db = Connection::open_with_flags(
        store.data_dir().join("memory.sqlite"),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    db.execute_batch("PRAGMA query_only=ON; PRAGMA cache_size=-1024; PRAGMA mmap_size=0;")?;
    Ok(db)
}
/// Reads every page of the small tables and their indexes once, up to `most` bytes. How many
/// bytes that were.
fn round(db: &Connection, stop: &AtomicBool, most: u64) -> Result<u64> {
    let names = db
        .prepare_cached(TABLES)?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    // One row for each page of a table or index, also those of long values.
    let mut pages = db.prepare_cached("SELECT pgsize FROM dbstat WHERE name=?")?;
    let mut bytes = 0;
    for name in names {
        let start = Instant::now();
        let (mut count, mut look) = (0, start);
        let mut rows = pages.query([&name])?;
        while let Some(row) = rows.next()? {
            bytes += row.get::<_, u32>(0)? as u64;
            count += 1;
            if bytes >= most {
                return Ok(bytes);
            }
            if count % LOOK == 0 {
                let took = look.elapsed();
                if took > DISK {
                    pause(stop, took.min(ONE));
                }
                if stop.load(Ordering::Acquire) {
                    return Ok(bytes);
                }
                if start.elapsed() > ONE {
                    break;
                }
                look = Instant::now();
            }
        }
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_round_reads_the_name_tables_and_leaves_the_large_ones() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path().join("data")).unwrap();
        let stop = AtomicBool::new(false);
        let db = open(&store).unwrap();
        let size = |name: &str| {
            store
                .read(|tx| Ok(tx.sql().query_row("SELECT coalesce(sum(pgsize),0) FROM dbstat WHERE name=?", [name], |r| r.get::<_, i64>(0))?))
                .unwrap()
        };
        let before = round(&db, &stop, MOST).unwrap();
        assert!(before > 0);
        store
            .write(|tx| {
                let text = "x".repeat(400_000);
                tx.sql().execute(
                    "INSERT INTO episodes(seq,id,source,event_id,conversation_id,kind,text,metadata,captured_at) VALUES(1,'e','test','e','test','user',?,'{}','2026')",
                    [&text],
                )?;
                Ok(())
            })
            .unwrap();
        assert!(size("episodes") > 400_000);
        assert_eq!(round(&db, &stop, MOST).unwrap(), before);
        store
            .write(|tx| Ok(tx.sql().execute("INSERT INTO node_fts(id,version,text) VALUES('n',1,?)", ["garden ".repeat(50_000)])?))
            .unwrap();
        assert!(round(&db, &stop, MOST).unwrap() > before + 300_000);
        // Every table named here exists: a renamed one would silently stay cold.
        let named = TABLES.matches("'").count() / 2;
        let found: i64 = store
            .read(|tx| Ok(tx.sql().query_row(&TABLES.replace("SELECT name", "SELECT count(DISTINCT tbl_name)").replace(" ORDER BY name", ""), [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(found as usize, named);
        // It ends at its limit, and soon after `stop`.
        assert!(round(&db, &stop, 200_000).unwrap() < 210_000);
        let all = round(&db, &stop, MOST).unwrap();
        stop.store(true, Ordering::Release);
        assert!(round(&db, &stop, MOST).unwrap() <= all);
        run(&store, &stop);
    }
}
