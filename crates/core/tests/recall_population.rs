// MEL-740: recall's exact latest-active population counter against direct SQL.
use memento_core::{Error, Store};
use rusqlite::{Connection, params};

const SCOPES: &[&str] = &["[\"a\"]", "[\"b\"]", "[\"a\",\"b\"]", "[\"a\",\"a\"]", "[]", "[1]", "[\"1\"]", "not json"];
const STATES: &[&str] = &["active", "active", "active", "retired", "superseded", "merged"];

fn rng(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}
// Direct SQL: latest version active, in total and per scope value (text not JSON counts in total only).
fn direct(db: &Connection) -> Vec<(i64, String, i64)> {
    let mut out = vec![(
        0,
        String::new(),
        db.query_row(
            "SELECT count(*) FROM node_versions n WHERE n.state='active' AND n.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=n.id)",
            [],
            |r| r.get(0),
        )
        .unwrap(),
    )];
    for scope in ["a", "b", "1"] {
        out.push((
            1,
            scope.into(),
            db.query_row(
                "SELECT count(*) FROM node_versions n WHERE n.state='active' AND n.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=n.id) \
                 AND json_valid(n.scope,2) AND EXISTS(SELECT 1 FROM json_each(n.scope) WHERE value=?1)",
                [scope],
                |r| r.get(0),
            )
            .unwrap(),
        ));
    }
    // Integer 1 is a different scope value from text "1", as on the read path.
    out.push((
        1,
        "int:1".into(),
        db.query_row(
            "SELECT count(*) FROM node_versions n WHERE n.state='active' AND n.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=n.id) \
             AND json_valid(n.scope,2) AND EXISTS(SELECT 1 FROM json_each(n.scope) WHERE value=1)",
            [],
            |r| r.get(0),
        )
        .unwrap(),
    ));
    out
}
fn counted(db: &Connection) -> Vec<(i64, String, i64)> {
    let get = |kind: i64, scope: rusqlite::types::Value| -> i64 {
        db.query_row("SELECT coalesce((SELECT active FROM recall_population_v1 WHERE kind=?1 AND scope=?2),0)", params![kind, scope], |r| r.get(0))
            .unwrap()
    };
    let mut out = vec![(0, String::new(), get(0, "".to_owned().into()))];
    for scope in ["a", "b", "1"] {
        out.push((1, scope.into(), get(1, scope.to_owned().into())));
    }
    out.push((1, "int:1".into(), get(1, 1i64.into())));
    out
}
fn insert(db: &Connection, id: &str, version: i64, state: &str, scope: &str) -> rusqlite::Result<usize> {
    db.execute(
        "INSERT INTO node_versions VALUES(?1,?2,'c0','knowledge','Population fixture',?3,NULL,NULL,NULL,0,?4)",
        params![id, version, state, scope],
    )
}
fn seed(store: &Store) {
    store
        .write(|tx| {
            tx.sql().execute("INSERT INTO graph_commits VALUES('c0','c0','{}','{}','owner','Population fixture','2026-01-01T00:00:00Z')", [])?;
            Ok(())
        })
        .unwrap();
}

#[test]
fn counter_matches_direct_sql_through_out_of_order_scope_changes_and_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data")).unwrap();
    seed(&store);
    let mut state = 0x2545f4914f6cdd1du64;
    let mut used = std::collections::HashMap::<String, Vec<i64>>::new();
    let mut checked = 0;
    for step in 0..400 {
        let id = format!("n{}", rng(&mut state) % 24);
        let taken = used.entry(id.clone()).or_default();
        // Mostly the next version; sometimes an unused older one (out of order).
        let version = loop {
            let v = if rng(&mut state) % 4 == 0 { 1 + (rng(&mut state) % 12) as i64 } else { taken.iter().max().unwrap_or(&0) + 1 };
            if !taken.contains(&v) {
                break v;
            }
        };
        let node_state = STATES[rng(&mut state) as usize % STATES.len()];
        let scope = SCOPES[rng(&mut state) as usize % SCOPES.len()];
        let rollback = step % 11 == 5;
        let result = store.write(|tx| {
            insert(tx.sql(), &id, version, node_state, scope)?;
            if rollback {
                return Err(Error::Validation("synthetic rollback"));
            }
            Ok(())
        });
        if rollback {
            assert!(result.is_err());
        } else {
            result.unwrap();
            taken.push(version);
        }
        store
            .read(|tx| {
                assert_eq!(counted(tx.sql()), direct(tx.sql()), "step {step}: {id} v{version} {node_state} {scope}");
                Ok(())
            })
            .unwrap();
        checked += 1;
    }
    assert_eq!(checked, 400);
}

#[test]
fn old_reader_keeps_its_snapshot_and_reopen_rebuilds_only_when_out_of_step() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let store = Store::open(&data).unwrap();
    seed(&store);
    store.write(|tx| Ok(insert(tx.sql(), "x", 1, "active", "[\"a\"]")?)).unwrap();
    // A reader pinned before a write keeps counts that match its own snapshot.
    let reader = Connection::open(data.join("memory.sqlite")).unwrap();
    reader.execute_batch("BEGIN").unwrap();
    let before = counted(&reader);
    assert_eq!(before, direct(&reader));
    store.write(|tx| Ok(insert(tx.sql(), "y", 1, "active", "[\"a\",\"b\"]")?)).unwrap();
    store.write(|tx| Ok(insert(tx.sql(), "x", 2, "retired", "[\"a\"]")?)).unwrap();
    assert_eq!(counted(&reader), before);
    assert_eq!(direct(&reader), before);
    reader.execute_batch("COMMIT").unwrap();
    assert_eq!(counted(&reader), direct(&reader));
    assert_ne!(counted(&reader), before);
    // An older binary writing with the trigger in place (plain SQL, no UDFs) keeps it exact.
    insert(&reader, "z", 1, "active", "[\"b\"]").unwrap();
    assert_eq!(counted(&reader), direct(&reader));
    drop(store);
    // A healthy reopen performs no DDL.
    let schema = |db: &Connection| db.query_row("PRAGMA schema_version", [], |r| r.get::<_, i64>(0)).unwrap();
    let version = schema(&reader);
    let store = Store::open(&data).unwrap();
    assert_eq!(schema(&reader), version);
    drop(store);
    // Prior code: no counter at all, rows written meanwhile. Reopen backfills exactly.
    reader.execute_batch("DROP TRIGGER recall_population_v1; DROP TABLE recall_population_v1;").unwrap();
    insert(&reader, "w", 1, "active", "[\"a\"]").unwrap();
    let store = Store::open(&data).unwrap();
    store.read(|tx| Ok(assert_eq!(counted(tx.sql()), direct(tx.sql())))).unwrap();
    drop(store);
    // Rows copied while every trigger was dropped and then restored (as legacy import does):
    // the trigger is present but its row count is behind, so reopen rebuilds.
    let trigger: String = reader
        .query_row("SELECT sql FROM sqlite_schema WHERE type='trigger' AND name='recall_population_v1'", [], |r| r.get(0))
        .unwrap();
    reader.execute_batch("DROP TRIGGER recall_population_v1").unwrap();
    insert(&reader, "v", 1, "active", "[\"b\"]").unwrap();
    reader.execute_batch(&trigger).unwrap();
    assert_ne!(counted(&reader), direct(&reader));
    let store = Store::open(&data).unwrap();
    store.read(|tx| Ok(assert_eq!(counted(tx.sql()), direct(tx.sql())))).unwrap();
}
