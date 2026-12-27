// Changes are applied in memory at once and saved later: what a save, a crash and a restored
// database make of that.
use super::*;
use memento_core::{VectorKind, VectorWrite};
use std::sync::mpsc::{Receiver, Sender, channel};

const SECOND: Duration = Duration::from_secs(1);
fn add(store: &Store, id: &str, seq: i64, cosine: f32) {
    add_all(store, &[(id.into(), seq, cosine)]);
}
fn add_all(store: &Store, memories: &[(String, i64, f32)]) {
    store
        .write(|tx| {
            tx.sql().execute(
                "INSERT INTO graph_commits SELECT 'test','test','{}','{}','owner','Fixture','2026' WHERE NOT EXISTS(SELECT 1 FROM graph_commits)",
                [],
            )?;
            for (id, seq, cosine) in memories {
                tx.sql().execute(
                    "INSERT INTO node_versions VALUES(?,1,'test','knowledge','A recorded memory','active',NULL,NULL,NULL,0,'[\"personal\"]')",
                    [id],
                )?;
                let mut vector = [0f32; 768];
                (vector[0], vector[1]) = (*cosine, (1. - cosine * cosine).sqrt());
                tx.put_vector(&VectorWrite {
                    seq: *seq,
                    target: id.clone(),
                    kind: VectorKind::Node,
                    version: 1,
                    current: true,
                    tier: Tier::Hot,
                    embedding: F32Blob::from_values(&vector)?,
                })?;
            }
            Ok(())
        })
        .unwrap();
}
fn fixture() -> (tempfile::TempDir, Arc<Store>, Arc<Projection>) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data")).unwrap();
    let index = Projection::open(store.clone(), ModelSignature::pinned()).unwrap();
    add(&store, "first", 1, 0.1);
    index.rebuild(Tier::Hot, &AtomicBool::new(false)).unwrap();
    (dir, store, index)
}
fn nearest(index: &Projection, within: Duration) -> Result<String> {
    let mut query = [0f32; 768];
    query[0] = 1.;
    index.snapshot_until(true, false, Instant::now() + within, |_, view| {
        Ok(view.search(Tier::Hot, &query, 1, "node", Pool::Ordinary, None, None)?.remove(0).target)
    })
}
fn on_disk(index: &Projection) -> Checkpoint {
    load_checkpoint(&index.hot.path).unwrap().unwrap()
}
fn in_memory(index: &Projection) -> Checkpoint {
    index.hot.current().unwrap().1
}
fn follow_all(index: &Projection) {
    while !index.follow(Tier::Hot).unwrap() {
        assert!(!index.ready(Tier::Hot));
    }
    assert!(index.ready(Tier::Hot));
}
fn unacknowledged(store: &Store) -> usize {
    store.read(|tx| Ok(tx.dirty(Tier::Hot, i64::MAX)?.len())).unwrap()
}
// A save that stands still until told to go on, as on a slow disk.
fn slow_save(index: &Arc<Projection>) -> (std::thread::JoinHandle<Result<EventFence>>, Receiver<()>, Sender<()>) {
    let ((started, begun), (go_on, wait)) = (channel(), channel::<()>());
    let index = index.clone();
    let save = std::thread::spawn(move || {
        index.hot.save_with(false, |shard| {
            started.send(()).unwrap();
            wait.recv_timeout(20 * SECOND).unwrap();
            edge(shard.flush())
        })
    });
    (save, begun, go_on)
}

// Pause only the synchronizing thread, with the real save lock held.
thread_local! {
    static PAUSE: std::cell::Cell<Option<(Sender<()>, Receiver<()>)>> = const { std::cell::Cell::new(None) };
}
pub(super) fn pause_flush() {
    if let Some((started, resume)) = PAUSE.take() {
        started.send(()).unwrap();
        resume.recv_timeout(20 * SECOND).unwrap();
    }
}

#[test]
fn explicit_lag_during_a_background_save() {
    let (_dir, store, index) = fixture();
    store.write(|tx| {
        for _ in 0..4000 {
            tx.touch_vector(1, Tier::Hot)?;
        }
        Ok(())
    }).unwrap();
    let ((started, saving), (resume, paused)) = (channel(), channel());
    let worker = index.clone();
    let save = std::thread::spawn(move || {
        PAUSE.set(Some((started, paused)));
        worker.synchronize(Tier::Hot)
    });
    saving.recv_timeout(10 * SECOND).unwrap();
    let recall = |within| {
        let mut query = [0f32; 768];
        query[0] = 1.;
        let mut timing = SnapshotTiming::default();
        let hits = index.snapshot_hot_timed(
            Instant::now() + within, true, &mut timing,
            |_, view| view.search(Tier::Hot, &query, 1, "node", Pool::Ordinary, None, None),
            |_, hits| Ok(hits),
        )?;
        assert!(timing.behind);
        Ok::<_, Error>(hits)
    };
    std::thread::scope(|scope| {
        let callers: Vec<_> = (0..8).map(|_| scope.spawn(|| recall(8 * SECOND))).collect();
        // Catch-up waits for the save lock before checking lag in either mode.
        assert!(matches!(nearest(&index, SECOND / 10), Err(Error::Unavailable(DEADLINE))));
        assert!(matches!(recall(SECOND / 10), Err(Error::Unavailable(DEADLINE))));
        resume.send(()).unwrap();
        for caller in callers {
            assert_eq!(caller.join().unwrap().unwrap()[0].target, "first");
        }
    });
    assert!(!save.join().unwrap().unwrap());
}

#[test]
fn a_save_holds_up_changes_but_no_search() {
    let (_dir, store, index) = fixture();
    add(&store, "second", 2, 0.2);
    assert!(index.follow(Tier::Hot).unwrap());
    let (save, begun, go_on) = slow_save(&index);
    begun.recv_timeout(10 * SECOND).unwrap();
    for _ in 0..3 {
        assert_eq!(nearest(&index, SECOND).unwrap(), "second");
    }
    let found = store.read(|tx| Ok(index.indexed(tx, &[1, 2], Instant::now() + SECOND))).unwrap().unwrap();
    assert!(found.exact && found.points.len() == 2);
    // The next change has to wait for the disk, and with it whoever asks after it.
    add(&store, "third", 3, 0.3);
    let late = nearest(&index, SECOND / 5);
    assert!(matches!(late, Err(Error::Unavailable(DEADLINE))), "{late:?}");
    let patient = {
        let index = index.clone();
        std::thread::spawn(move || nearest(&index, 20 * SECOND))
    };
    std::thread::sleep(SECOND / 10);
    go_on.send(()).unwrap();
    let cursor = save.join().unwrap().unwrap();
    assert_eq!(patient.join().unwrap().unwrap(), "third");
    // What was saved is what the index held then.
    assert!(cursor.id < in_memory(&index).cursor.id);
    assert_eq!(on_disk(&index).cursor, cursor);
}

#[test]
fn a_search_applies_a_change_and_leaves_its_save_to_the_background() {
    let (_dir, store, index) = fixture();
    let saved = on_disk(&index);
    add(&store, "second", 2, 0.2);
    assert_eq!(nearest(&index, SECOND).unwrap(), "second");
    let (memory, disk) = (in_memory(&index), on_disk(&index));
    // Announced on disk before it was applied; the cursor there is still that of the last save.
    assert_eq!((&disk.cursor, &disk.pending), (&saved.cursor, &Some(memory.cursor.clone())));
    assert!(memory.cursor.id > saved.cursor.id && memory.pending.is_none());
    assert!(unacknowledged(&store) > 0);
    // Another change is announced as well, one already announced is not written again.
    add(&store, "third", 3, 0.3);
    assert!(index.follow(Tier::Hot).unwrap());
    assert_eq!(on_disk(&index).pending, Some(in_memory(&index).cursor));
    assert!(index.synchronize(Tier::Hot).unwrap());
    assert_eq!(on_disk(&index), in_memory(&index));
    assert_eq!(unacknowledged(&store), 0);
    // Nothing new: nothing is forced to disk, unless segments were replaced.
    let mut flushed = 0;
    index.hot.save_with(false, |_| { flushed += 1; Ok(()) }).unwrap();
    assert_eq!(flushed, 0);
    index.hot.save_with(true, |_| { flushed += 1; Ok(()) }).unwrap();
    assert_eq!(flushed, 1);
}

#[test]
fn a_failed_save_is_no_save() {
    let (_dir, store, index) = fixture();
    let saved = on_disk(&index);
    add(&store, "second", 2, 0.2);
    assert!(index.follow(Tier::Hot).unwrap());
    assert!(index.hot.save_with(false, |_| Err(unavailable())).is_err());
    assert_eq!(on_disk(&index).cursor, saved.cursor);
    assert!(index.synchronize(Tier::Hot).unwrap());
    assert_eq!(on_disk(&index), in_memory(&index));
}

// The files as another process finds them after this one was killed.
fn killed(dir: &tempfile::TempDir, name: &str) -> (Arc<Store>, Arc<Projection>) {
    fn copy(from: &Path, to: &Path) {
        std::fs::DirBuilder::new().mode(0o700).create(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap().map(|e| e.unwrap()) {
            let to = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy(&entry.path(), &to);
            } else {
                std::fs::copy(entry.path(), to).unwrap();
            }
        }
    }
    copy(&dir.path().join("data"), &dir.path().join(name));
    let store = Store::open(dir.path().join(name)).unwrap();
    let index = Projection::open(store.clone(), ModelSignature::pinned()).unwrap();
    (store, index)
}

#[test]
fn changes_not_saved_before_a_crash_are_applied_again() {
    let (dir, store, index) = fixture();
    add(&store, "second", 2, 0.2);
    assert_eq!(nearest(&index, SECOND).unwrap(), "second");
    store
        .write(|tx| {
            tx.sql().execute("UPDATE vector_blobs SET current=0 WHERE seq=2", [])?;
            tx.touch_target("second")?;
            Ok(())
        })
        .unwrap();
    add(&store, "third", 3, 0.15);
    assert!(index.follow(Tier::Hot).unwrap());
    let (store, index) = killed(&dir, "after");
    let disk = on_disk(&index);
    assert!(disk.pending.as_ref().is_some_and(|p| p.id > disk.cursor.id));
    assert_eq!(nearest(&index, SECOND).unwrap(), "third");
    assert!(index.synchronize(Tier::Hot).unwrap());
    assert_eq!(on_disk(&index), in_memory(&index));
    assert_eq!(unacknowledged(&store), 0);
}

// A crash can leave more changes in the files than one step applies again. Until all of them
// are, the index says so: in memory, and on disk also after a save.
#[test]
fn what_a_crash_left_stays_announced_until_all_of_it_is_applied_again() {
    let (dir, store, index) = fixture();
    let many: Vec<_> = (0..600).map(|i| (format!("m-{i}"), 10 + i, 0.2)).collect();
    add_all(&store, &many[..300]);
    follow_all(&index);
    add_all(&store, &many[300..]);
    follow_all(&index);
    let all = in_memory(&index).cursor;
    let (store, index) = killed(&dir, "after");
    assert_eq!(on_disk(&index).pending, Some(all.clone()));
    let mut steps = 0;
    while !index.synchronize(Tier::Hot).unwrap() {
        steps += 1;
        let (memory, disk) = (in_memory(&index), on_disk(&index));
        assert!(memory.cursor.id < all.id);
        assert_eq!((&memory.pending, &disk), (&Some(all.clone()), &memory));
        let found = store.read(|tx| Ok(index.indexed(tx, &[1], Instant::now() + SECOND).is_some())).unwrap();
        assert!(!found);
        assert_eq!(unacknowledged(&store), 600 - steps * BATCH);
    }
    assert_eq!(steps, 2);
    assert_eq!((in_memory(&index).cursor, on_disk(&index).pending), (all, None));
}

#[test]
fn an_older_database_does_not_meet_changes_that_were_never_saved() {
    let (dir, store, index) = fixture();
    let backup = dir.path().join("before.sqlite");
    store
        .read(|tx| {
            tx.sql().backup("main", &backup, None)?;
            Ok(())
        })
        .unwrap();
    add(&store, "future", 2, 0.9);
    assert_eq!(nearest(&index, SECOND).unwrap(), "future");
    drop((store, index));
    let data = dir.path().join("data");
    for suffix in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(data.join(format!("memory.sqlite{suffix}")));
    }
    std::fs::rename(&backup, data.join("memory.sqlite")).unwrap();
    let store = Store::open(&data).unwrap();
    let index = Projection::open(store, ModelSignature::pinned()).unwrap();
    assert!(nearest(&index, SECOND).is_err());
    index.rebuild(Tier::Hot, &AtomicBool::new(false)).unwrap();
    assert_eq!(nearest(&index, SECOND).unwrap(), "first");
}

// Between a recall's look at the index and its turn to change it, others can bring the index
// past everything the recall has seen.
#[test]
fn a_recall_the_index_overtook_is_answered() {
    let (_dir, store, index) = fixture();
    add(&store, "second", 2, 0.2);
    let mut saved = index.hot.saved.lock().unwrap();
    let recall = {
        let index = index.clone();
        std::thread::spawn(move || nearest(&index, 20 * SECOND))
    };
    std::thread::sleep(SECOND / 5);
    add(&store, "third", 3, 0.3);
    store.read(|tx| index.sync(tx, Tier::Hot, &index.hot, &mut saved, None)).unwrap();
    drop(saved);
    assert_eq!(recall.join().unwrap().unwrap(), "third");
}

// The library replaces segments beside the searches; that needs a save of its own.
#[test]
fn replaced_segments_are_saved_as_well() {
    let (_dir, _store, index) = fixture();
    let released = Arc::new(AtomicBool::new(false));
    let mut holder = None;
    index
        .synchronize_with(Tier::Hot, |_| {
            let (index, released, (held, holds)) = (index.clone(), released.clone(), channel());
            holder = Some(std::thread::spawn(move || {
                let _saved = index.hot.saved.lock().unwrap();
                held.send(()).unwrap();
                std::thread::sleep(SECOND / 5);
                released.store(true, Ordering::Release);
            }));
            holds.recv_timeout(10 * SECOND).unwrap();
            Ok(true)
        })
        .unwrap();
    // Nobody saves without the gate, so the last save came after it was given back.
    assert!(released.load(Ordering::Acquire));
    holder.unwrap().join().unwrap();
}

// Points in the index and vectors in the database, as one recall sees them.
fn seen(tx: &ReadTxn<'_>, view: &SearchView<'_>) -> (usize, usize) {
    let vectors: i64 = tx
        .sql()
        .query_row("SELECT count(*) FROM vector_blobs WHERE tier='hot'", [], |r| r.get(0))
        .unwrap();
    (view.hot.unwrap().info().unwrap().points_count, vectors as usize)
}

#[test]
fn the_index_stands_still_under_a_search_but_its_gate_is_free() {
    let (_dir, store, index) = fixture();
    add(&store, "second", 2, 0.2);
    let mut change = None;
    index
        .snapshot_until(true, false, Instant::now() + 20 * SECOND, |tx, view| {
            // This recall applied the second memory itself. Saves can go on beside its search.
            assert!(index.hot.saved.try_lock().is_ok());
            add(&store, "third", 3, 0.3);
            let other = index.clone();
            change = Some(std::thread::spawn(move || other.follow(Tier::Hot)));
            std::thread::sleep(SECOND / 5);
            assert_eq!(seen(tx, view), (2, 2));
            Ok(())
        })
        .unwrap();
    assert!(change.unwrap().join().unwrap().unwrap());
    assert_eq!(nearest(&index, SECOND).unwrap(), "third");
}

#[test]
fn recalls_beside_constant_change_see_one_moment() {
    let (_dir, store, index) = fixture();
    let stop = Arc::new(AtomicBool::new(false));
    let changes = {
        let (store, index, stop) = (store.clone(), index.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut seq = 2;
            while !stop.load(Ordering::Acquire) {
                add(&store, &format!("m-{seq}"), seq, 0.2);
                if seq % 5 == 0 {
                    store
                        .write(|tx| {
                            tx.sql().execute("DELETE FROM vector_blobs WHERE seq=?", [seq - 1])?;
                            tx.touch_vector(seq - 1, Tier::Hot).map(|_| ())
                        })
                        .unwrap();
                }
                // Some changes are left to whichever recall comes first.
                if seq % 3 == 0 {
                    index.follow(Tier::Hot).unwrap();
                }
                seq += 1;
            }
        })
    };
    let recalls: Vec<_> = (0..3)
        .map(|_| {
            let index = index.clone();
            std::thread::spawn(move || {
                for _ in 0..40 {
                    index
                        .snapshot_until(true, false, Instant::now() + 20 * SECOND, |tx, view| {
                            let (points, vectors) = seen(tx, view);
                            assert_eq!(points, vectors);
                            Ok(())
                        })
                        .unwrap();
                }
            })
        })
        .collect();
    let recalls: Vec<_> = recalls.into_iter().map(|r| r.join()).collect();
    stop.store(true, Ordering::Release);
    changes.join().unwrap();
    assert!(recalls.iter().all(|r| r.is_ok()));
}

// More changes than are applied at once, and the last of them cannot be read.
#[test]
fn a_recall_stopped_halfway_leaves_the_rest_to_the_next() {
    let (_dir, store, index) = fixture();
    let last = |sql: &str| {
        store
            .write(|tx| {
                assert_eq!(tx.sql().execute(sql, [])?, 1);
                Ok(())
            })
            .unwrap()
    };
    let many: Vec<_> = (0..300).map(|i| (format!("m-{i}"), 10 + i, 0.2)).collect();
    add_all(&store, &many);
    last("UPDATE vector_blobs SET embedding=zeroblob(3072) WHERE seq=309");
    let saved = in_memory(&index).cursor;
    assert!(nearest(&index, 20 * SECOND).is_err());
    assert_eq!(in_memory(&index).cursor, saved);
    last("UPDATE vector_blobs SET embedding=(SELECT embedding FROM vector_blobs WHERE seq=10) WHERE seq=309");
    index
        .snapshot_until(true, false, Instant::now() + 20 * SECOND, |tx, view| {
            assert_eq!(seen(tx, view), (301, 301));
            Ok(())
        })
        .unwrap();
}
