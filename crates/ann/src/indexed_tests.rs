use super::*;
use memento_core::{VectorKind, VectorWrite};

const SECOND: Duration = Duration::from_secs(1);
// Some direction, of unit length.
fn direction(i: i64) -> [f32; 768] {
    let mut v = [0f32; 768];
    for (n, x) in v.iter_mut().enumerate() {
        *x = ((i * 31 + n as i64 * 17) % 101) as f32 / 101. - 0.45;
    }
    let length = v.iter().map(|x| f64::from(*x).powi(2)).sum::<f64>().sqrt();
    v.iter_mut().for_each(|x| *x = (f64::from(*x) / length) as f32);
    v
}
fn vector(tx: &memento_core::WriteTxn, seq: i64, target: &str, version: i64) -> Result<()> {
    tx.put_vector(&VectorWrite {
        seq,
        target: target.into(),
        kind: VectorKind::Node,
        version,
        current: true,
        tier: Tier::Hot,
        embedding: F32Blob::from_values(&direction(seq))?,
    })?;
    Ok(())
}
fn memory(tx: &memento_core::WriteTxn, target: &str, version: i64, kind: &str, state: &str) -> Result<()> {
    // Automatic recall leaves out anything as short as two words.
    let text = if target.ends_with('7') { "Two words" } else { "A recorded memory" };
    tx.sql().execute(
        "INSERT INTO node_versions VALUES(?,?,'test',?,?,?,NULL,NULL,NULL,0,'[\"personal\"]')",
        params![target, version, kind, text, state],
    )?;
    tx.touch_target(target)?;
    Ok(())
}
// Memories m-1 .. m-n; every third one is a decision, every fifth one is retired, m-7, m-17 .. are short.
fn fixture(n: i64) -> (tempfile::TempDir, Arc<Store>, Arc<Projection>) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data")).unwrap();
    let index = Projection::open(store.clone(), ModelSignature::pinned()).unwrap();
    store
        .write(|tx| {
            tx.sql().execute("INSERT INTO graph_commits VALUES('test','test','{}','{}','owner','Fixture','2026')", [])?;
            for i in 1..=n {
                let id = format!("m-{i}");
                let kind = if i % 3 == 0 { "decision" } else { "knowledge" };
                memory(tx, &id, 1, kind, if i % 5 == 0 { "retired" } else { "active" })?;
                vector(tx, i, &id, 1)?;
            }
            Ok(())
        })
        .unwrap();
    for tier in [Tier::Hot, Tier::Cold] {
        index.rebuild(tier, &AtomicBool::new(false)).unwrap();
    }
    (dir, store, index)
}
fn follow(index: &Projection) {
    index.snapshot_until(true, false, Instant::now() + 10 * SECOND, |_, _| Ok(())).unwrap();
}
fn soon() -> Instant {
    Instant::now() + SECOND
}

#[test]
fn the_index_gives_the_vectors_and_flags_the_database_has() {
    let (_dir, store, index) = fixture(40);
    // No longer current, and never there.
    store
        .write(|tx| {
            tx.sql().execute("UPDATE vector_blobs SET current=0 WHERE seq=7", [])?;
            tx.touch_target("m-7")?;
            Ok(())
        })
        .unwrap();
    follow(&index);
    store
        .read(|tx| {
            let seqs: Vec<i64> = (1..=41).collect();
            let found = index.indexed(tx, &seqs, soon()).expect("the index stands at this snapshot");
            assert!(found.exact);
            assert_eq!(found.points.len(), 39);
            assert!(!found.points.contains_key(&7) && !found.points.contains_key(&41));
            let (mut ordinary, mut explicit_only, mut same) = (0, 0, 0);
            for (seq, point) in &found.points {
                let (target, version, embedding, generation): (String, i64, Vec<u8>, i64) = tx.sql().query_row(
                    "SELECT i.target,i.version,b.embedding,b.generation FROM vector_items i JOIN vector_blobs b ON b.seq=i.seq WHERE i.seq=?",
                    [seq],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )?;
                assert_eq!((point.row.seq, &point.row.target, point.row.kind.as_str()), (*seq, &target, "node"));
                assert_eq!((point.row.version, point.row.current, point.row.generation), (version, true, generation));
                same += usize::from(point.row.embedding.as_bytes() == embedding);
                let flags = eligibility::payload(tx.sql(), &point.row)?;
                assert_eq!(json!([point.ordinary, point.automatic]), json!([flags["ordinary"], flags["automatic"]]), "{target}");
                assert_eq!(point.memory_type.as_deref().unwrap_or(""), flags["type"], "{target}");
                ordinary += usize::from(point.ordinary);
                explicit_only += usize::from(point.ordinary && !point.automatic);
            }
            // The library keeps a vector of unit length as it is, to the bit.
            assert_eq!(same, 39);
            assert_eq!((ordinary, explicit_only), (32 - 1, 3));
            Ok(())
        })
        .unwrap();
}

#[test]
fn an_index_behind_the_snapshot_says_nothing_and_one_ahead_says_so() {
    let (_dir, store, index) = fixture(6);
    let seqs = [1, 2, 3, 4];
    store
        .read(|old| {
            assert!(index.indexed(old, &seqs, soon()).unwrap().exact);
            let bytes = |found: &Indexed, seq: i64| found.points[&seq].row.embedding.as_bytes().to_vec();
            let before = index.indexed(old, &seqs, soon()).unwrap();
            // 1 gets a new version that keeps its vector, 2 is retired, 3 loses its vector.
            store
                .write(|tx| {
                    memory(tx, "m-1", 2, "knowledge", "active")?;
                    tx.sql().execute("UPDATE vector_items SET version=2 WHERE seq=1", [])?;
                    memory(tx, "m-2", 2, "knowledge", "retired")?;
                    tx.sql().execute("UPDATE vector_blobs SET current=0 WHERE seq=3", [])?;
                    tx.touch_target("m-3")?;
                    Ok(())
                })
                .unwrap();
            store
                .read(|new| {
                    assert!(index.indexed(new, &seqs, soon()).is_none(), "the index has not seen the change");
                    // It still answers for the snapshot it stands at.
                    assert!(index.indexed(old, &seqs, soon()).unwrap().exact);
                    follow(&index);
                    let found = index.indexed(new, &seqs, soon()).unwrap();
                    assert!(found.exact);
                    assert_eq!(found.points[&1].row.version, 2);
                    assert!(!found.points[&2].ordinary && !found.points.contains_key(&3));
                    Ok(())
                })
                .unwrap();
            // For the older snapshot the vectors are the same ones; the flags are not its own.
            let found = index.indexed(old, &seqs, soon()).unwrap();
            assert!(!found.exact);
            for seq in [1, 2, 4] {
                assert_eq!(bytes(&found, seq), bytes(&before, seq));
            }
            assert!(before.points[&2].ordinary && !found.points[&2].ordinary);
            Ok(())
        })
        .unwrap();
}

#[test]
fn a_busy_index_is_not_waited_for_past_the_bound() {
    let (_dir, store, index) = fixture(3);
    let guard = index.hot.state.write().unwrap();
    store
        .read(|tx| {
            let started = Instant::now();
            assert!(index.indexed(tx, &[1], started + SECOND / 20).is_none());
            assert!(started.elapsed() < SECOND, "{:?}", started.elapsed());
            Ok(())
        })
        .unwrap();
    drop(guard);
    store
        .read(|tx| {
            assert_eq!(index.indexed(tx, &[1], soon()).unwrap().points.len(), 1);
            Ok(())
        })
        .unwrap();
}

#[test]
fn a_building_unfinished_or_missing_index_says_nothing() {
    let (_dir, store, index) = fixture(3);
    let ask = || store.read(|tx| Ok(index.indexed(tx, &[1], soon()).is_some())).unwrap();
    assert!(ask());
    index.hot.state.write().unwrap().checkpoint.as_mut().unwrap().building = true;
    assert!(!ask());
    index.hot.state.write().unwrap().checkpoint.as_mut().unwrap().building = false;
    assert!(ask());
    // Some of its points may be newer than its cursor.
    let set_pending = |on: bool| {
        let mut state = index.hot.state.write().unwrap();
        let checkpoint = state.checkpoint.as_mut().unwrap();
        checkpoint.pending = on.then(|| checkpoint.cursor.clone());
    };
    set_pending(true);
    assert!(!ask());
    set_pending(false);
    assert!(ask());
    index.hot.state.write().unwrap().checkpoint.as_mut().unwrap().signature.revision.push('x');
    assert!(!ask());
    index.hot.state.write().unwrap().checkpoint = None;
    assert!(!ask());
}
