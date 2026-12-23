// Opening a database creates the stored source dates once, and again only when their marks no
// longer describe it. Filling them is the service's work (crates/server/src/memory_dates.rs).
use memento_core::{Store, memory_dates::FEEDS};
use rusqlite::Connection;
use std::{collections::BTreeMap, path::Path};

fn marks(db: &Connection) -> BTreeMap<String, i64> {
    let mut statement = db.prepare("SELECT feed,mark FROM memory_dates_marks_v1").unwrap();
    statement.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().collect::<rusqlite::Result<_>>().unwrap()
}
fn dated(db: &Connection) -> i64 {
    db.query_row("SELECT count(*) FROM memory_dates_v1", [], |r| r.get(0)).unwrap()
}
fn schema(db: &Connection) -> i64 {
    db.query_row("PRAGMA schema_version", [], |r| r.get(0)).unwrap()
}
/// Three memories, two candidates and one new row in every other table that dates them.
fn seed(store: &Store) {
    store
        .write(|tx| {
            let db = tx.sql();
            db.execute("INSERT INTO graph_commits VALUES('c0','c0','{}','{}','owner','Date fixture','2026-01-01T00:00:00Z')", [])?;
            for id in ["n1", "n2", "n3"] {
                db.execute("INSERT INTO node_versions VALUES(?1,1,'c0','knowledge','Date fixture','active',NULL,NULL,NULL,0,'[]')", [id])?;
            }
            for id in ["k1", "k2"] {
                db.execute("INSERT INTO candidates VALUES(?1,'r0','memory','knowledge','Date fixture','why',NULL,NULL,0.5,NULL,NULL,'[]')", [id])?;
            }
            db.execute_batch(
                "INSERT INTO candidate_decisions VALUES('d1','k1','c0','defer',NULL,NULL);
                 INSERT INTO graph_evidence VALUES('n1',1,'e1',0,1,'x');
                 INSERT INTO captured_media VALUES('s1','image','x.png','ready',NULL,NULL,NULL);
                 INSERT INTO captured_media_refs VALUES('s1','e1',0,1,'x');
                 INSERT INTO forgotten_sources VALUES('synthetic','e9','n9','c0');
                 INSERT INTO forgotten_targets VALUES('n9','c0','node');
                 INSERT INTO vector_items VALUES(7,'n1','node',1);
                 INSERT INTO vector_items VALUES(9,'e1','episode',1);",
            )?;
            Ok(())
        })
        .unwrap();
}
/// As left by a service that dated everything written so far.
fn follow(db: &Connection) {
    db.execute("INSERT INTO memory_dates_v1 VALUES('n1',0,7,2461000.5,0)", []).unwrap();
    db.execute(&format!("UPDATE memory_dates_marks_v1 SET mark=(SELECT top FROM ({FEEDS}) t WHERE t.feed=memory_dates_marks_v1.feed)"), []).unwrap();
}
fn raw(data: &Path) -> Connection {
    Connection::open(data.join("memory.sqlite")).unwrap()
}

#[test]
fn an_existing_database_gets_empty_dates_with_only_its_memories_left_to_walk() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let store = Store::open(&data).unwrap();
    let db = raw(&data);
    assert_eq!(marks(&db).len(), 8);
    assert!(marks(&db).values().all(|mark| *mark == 0));
    seed(&store);
    drop(store);
    // A database from before the stored dates.
    db.execute_batch("DROP TABLE memory_dates_v1; DROP TABLE memory_dates_marks_v1;").unwrap();
    drop(Store::open(&data).unwrap());
    assert_eq!(dated(&db), 0);
    let expected = [
        ("candidates", 0), ("decisions", 1), ("evidence", 1), ("nodes", 0),
        ("references", 1), ("sources", 1), ("targets", 1), ("vectors", 7),
    ];
    assert_eq!(marks(&db), expected.map(|(feed, mark)| (feed.to_owned(), mark)).into());
}

#[test]
fn a_reopen_keeps_followed_dates_and_starts_again_only_when_out_of_step() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let store = Store::open(&data).unwrap();
    seed(&store);
    drop(store);
    let db = raw(&data);
    follow(&db);
    let (followed, version) = (marks(&db), schema(&db));
    assert_eq!((followed["nodes"], followed["candidates"], followed["vectors"]), (3, 2, 7));
    // Healthy, also with rows written after the marks: nothing is created again.
    drop(Store::open(&data).unwrap());
    db.execute("INSERT INTO node_versions VALUES('n4',1,'c0','knowledge','Later','active',NULL,NULL,NULL,0,'[]')", []).unwrap();
    drop(Store::open(&data).unwrap());
    assert_eq!((schema(&db), marks(&db), dated(&db)), (version, followed.clone(), 1));
    // Compaction rewrites the file; every row keeps the number the marks count by.
    let numbers = |db: &Connection| -> Vec<(i64, String)> {
        let mut statement = db.prepare("SELECT rowid,id FROM node_versions ORDER BY rowid").unwrap();
        statement.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().collect::<rusqlite::Result<_>>().unwrap()
    };
    let before = numbers(&db);
    db.execute_batch("VACUUM").unwrap();
    assert_eq!(numbers(&db), before);
    drop(Store::open(&data).unwrap());
    assert_eq!((marks(&db), dated(&db)), (followed, 1));
    // Out of step: rows replaced by fewer, a table without its mark, or a missing part.
    for damage in [
        "UPDATE memory_dates_marks_v1 SET mark=2 WHERE feed='evidence'",
        "UPDATE memory_dates_marks_v1 SET mark=8 WHERE feed='vectors'",
        "DELETE FROM memory_dates_marks_v1 WHERE feed='targets'",
        "DROP INDEX memory_dates_latest_v1",
        "DROP TABLE memory_dates_v1",
        "DROP TABLE memory_dates_marks_v1",
    ] {
        db.execute_batch(damage).unwrap();
        drop(Store::open(&data).unwrap());
        assert_eq!((dated(&db), marks(&db)["nodes"], marks(&db)["evidence"], marks(&db).len()), (0, 0, 1, 8), "{damage}");
        follow(&db);
    }
}
