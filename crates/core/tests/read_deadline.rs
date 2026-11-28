//! J4/N4: a deadline-bounded read interrupts runaway SQL and never affects the next read.
use memento_core::{Error, Store, store::READ_DEADLINE};
use std::time::{Duration, Instant};

#[test]
fn read_until_interrupts_slow_sql_at_the_deadline_and_the_next_read_is_isolated() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data")).unwrap();
    let endless = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c) SELECT count(*) FROM c";
    let started = Instant::now();
    let result = store.read_until(started + Duration::from_millis(200), |tx| {
        Ok(tx.sql().query_row(endless, [], |r| r.get::<_, i64>(0))?)
    });
    let waited = started.elapsed();
    assert!(matches!(result, Err(Error::Unavailable(READ_DEADLINE))), "{result:?}");
    assert!(waited >= Duration::from_millis(200) && waited < Duration::from_secs(3), "{waited:?}");
    // A fresh read and a fresh deadline-bounded read both complete normally.
    let count = |tx: &memento_core::ReadTxn<'_>| {
        Ok(tx.sql().query_row("SELECT count(*) FROM runtime_state", [], |r| r.get::<_, i64>(0))?)
    };
    assert_eq!(store.read(count).unwrap(), 1);
    assert_eq!(store.read_until(Instant::now() + Duration::from_secs(5), count).unwrap(), 1);
    // An already expired deadline fails as a deadline, not as storage corruption.
    let expired = store.read_until(Instant::now() - Duration::from_millis(1), count);
    assert!(matches!(expired, Err(Error::Unavailable(READ_DEADLINE))), "{expired:?}");
}

// Prior 7f: a held lock is waited for only until the request deadline, not for the fixed
// 2 s busy timeout, and the wait fails as a deadline. Test-only lock holder: the writer
// connection in exclusive locking mode keeps its lock after a write, so a reader gets BUSY.
#[test]
fn read_until_waits_for_a_held_lock_only_until_its_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data")).unwrap();
    let writer = |sql: &str| {
        store
            .write(|tx| {
                tx.sql().execute_batch(sql)?;
                Ok(())
            })
            .unwrap()
    };
    // The mode applies from the next transaction; that write then keeps the lock.
    writer("PRAGMA locking_mode=EXCLUSIVE;");
    writer("UPDATE runtime_state SET generation=generation;");
    let count = |tx: &memento_core::ReadTxn<'_>| {
        Ok(tx.sql().query_row("SELECT count(*) FROM runtime_state", [], |r| r.get::<_, i64>(0))?)
    };
    let started = Instant::now();
    let result = store.read_until(started + Duration::from_millis(200), count);
    let waited = started.elapsed();
    assert!(result.is_err(), "the held lock must block the read: {result:?}");
    assert!(waited < Duration::from_millis(1000), "waited {waited:?} past a 200 ms deadline");
    assert!(matches!(result, Err(Error::Unavailable(READ_DEADLINE))), "{result:?}");
    writer("PRAGMA locking_mode=NORMAL;");
    writer("UPDATE runtime_state SET generation=generation;");
    assert_eq!(store.read_until(Instant::now() + Duration::from_secs(5), count).unwrap(), 1);
}

// recheck2-B 7f: a lock wait that ends before the deadline (its 2 s cap) is a lock
// failure, not a deadline; only a wait that ends at a passed deadline is READ_DEADLINE.
#[test]
fn busy_before_the_deadline_is_not_reported_as_the_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data")).unwrap();
    let writer = |sql: &str| {
        store
            .write(|tx| {
                tx.sql().execute_batch(sql)?;
                Ok(())
            })
            .unwrap()
    };
    writer("PRAGMA locking_mode=EXCLUSIVE;");
    writer("UPDATE runtime_state SET generation=generation;");
    let count = |tx: &memento_core::ReadTxn<'_>| {
        Ok(tx.sql().query_row("SELECT count(*) FROM runtime_state", [], |r| r.get::<_, i64>(0))?)
    };
    let started = Instant::now();
    let result = store.read_until(started + Duration::from_secs(4), count);
    let waited = started.elapsed();
    assert!(waited >= Duration::from_millis(1900) && waited < Duration::from_millis(3500), "{waited:?}");
    assert!(
        matches!(&result, Err(Error::Storage(e)) if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy)),
        "a capped wait before the deadline stays a lock failure: {result:?}"
    );
    writer("PRAGMA locking_mode=NORMAL;");
    writer("UPDATE runtime_state SET generation=generation;");
}
