use super::*;
use memento_core::{VectorKind, VectorWrite};

const SECOND: Duration = Duration::from_secs(1);
fn axis(cos: f32) -> [f32; 768] {
    let mut v = [0.; 768];
    v[0] = cos;
    v[1] = (1. - cos * cos).sqrt();
    v
}
// Archived messages of one passage each, with their cosine to `axis(1.)`.
fn messages(store: &Store, all: impl IntoIterator<Item = (i64, f32)>) {
    store
        .write(|tx| {
            for (seq, cos) in all {
                let (episode, chunk) = (format!("message-{seq}"), format!("chunk-{seq}"));
                tx.sql().execute(
                    "INSERT INTO episodes(seq,id,source,event_id,conversation_id,kind,text,metadata,captured_at) \
                    VALUES(?1,?2,'fixture',?2,'archive','user','An archived message','{}','2026')",
                    rusqlite::params![seq, episode],
                )?;
                tx.sql()
                    .execute("INSERT INTO episode_chunks VALUES(?,?,0,8)", [&chunk, &episode])?;
                tx.put_vector(&VectorWrite {
                    seq,
                    target: chunk,
                    kind: VectorKind::Episode,
                    version: 1,
                    current: true,
                    tier: Tier::Cold,
                    embedding: F32Blob::from_values(&axis(cos))?,
                })?;
            }
            Ok(())
        })
        .unwrap();
}
fn archive(n: i64) -> (tempfile::TempDir, Arc<Store>, Arc<Projection>) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data")).unwrap();
    let index = Projection::open(store.clone(), ModelSignature::pinned()).unwrap();
    messages(&store, (1..=n).map(|seq| (seq, 1. - seq as f32 / 1000.)));
    for tier in [Tier::Hot, Tier::Cold] {
        index.rebuild(tier, &AtomicBool::new(false)).unwrap();
    }
    (dir, store, index)
}
fn targets(hits: &[SearchHit]) -> Vec<(String, f32)> {
    hits.iter().map(|h| (h.target.clone(), h.cosine)).collect()
}
fn deadline<T: std::fmt::Debug>(result: &Result<T>) -> bool {
    use memento_core::store::READ_DEADLINE;
    matches!(result, Err(Error::Unavailable(DEADLINE | READ_DEADLINE)))
}

#[test]
fn an_archive_search_answers_like_one_full_search() {
    let (_dir, store, index) = archive(120);
    let query = axis(1.);
    let full = |limit| {
        index
            .snapshot_until(false, true, Instant::now() + 10 * SECOND, |_, view| {
                view.search(Tier::Cold, &query, limit, "episode", Pool::Ordinary, None, None)
            })
            .unwrap()
    };
    for limit in [1, 8, 40, 200] {
        let search = index.search_archive(&query, limit, Pool::Ordinary, Instant::now() + 10 * SECOND);
        let (hits, searched) = search.finish();
        searched.unwrap();
        assert_eq!(hits.len(), limit.min(120));
        assert_eq!(targets(&hits), targets(&full(limit)));
    }
    // A message archived after the last save is found as well.
    messages(&store, [(500, 0.9999)]);
    let search = index.search_archive(&query, 1, Pool::Ordinary, Instant::now() + 10 * SECOND);
    assert_eq!(targets(&search.finish().0)[0].0, "chunk-500");
}

#[test]
fn an_archive_search_looks_quickly_first_and_every_look_improves_on_the_last() {
    let (_dir, _store, index) = archive(120);
    let (found, steps) = mpsc::channel();
    let until = Instant::now() + 10 * SECOND;
    index.archive_steps(&axis(1.), 100, Pool::Ordinary, until, false, &found).unwrap();
    drop(found);
    let steps: Vec<_> = steps.iter().map(|step| step.unwrap()).collect();
    let sizes: Vec<_> = steps.iter().map(|(hits, last)| (hits.len(), *last)).collect();
    assert_eq!(sizes, [(0, false), (16, false), (64, false), (100, true)]);
    for step in steps.windows(2) {
        assert!(targets(&step[1].0).starts_with(&targets(&step[0].0)));
    }
}

#[test]
fn an_archive_search_stops_at_its_limit_and_when_its_caller_has_gone() {
    let (_dir, _store, index) = archive(4);
    let query = axis(1.);
    // Another search is running.
    let turn = index.archive_search.lock().unwrap();
    let started = Instant::now();
    let (hits, searched) = index
        .search_archive(&query, 2, Pool::Ordinary, started + Duration::from_millis(200))
        .finish();
    assert!(hits.is_empty() && deadline(&searched), "{searched:?}");
    assert!(started.elapsed() < 5 * SECOND, "waited for the other search");
    // Its thread ends too, although the other search still runs.
    while Arc::strong_count(&index) > 1 {
        assert!(started.elapsed() < 5 * SECOND, "a waiting search outlived its limit");
        std::thread::sleep(Duration::from_millis(5));
    }
    drop(turn);
    let (hits, searched) = index
        .search_archive(&query, 2, Pool::Ordinary, Instant::now() + 10 * SECOND)
        .finish();
    searched.unwrap();
    assert_eq!(hits.len(), 2);
    // Neither touches the index, which nobody could read now.
    let building = index.cold.state.write().unwrap();
    let (found, caller) = mpsc::channel();
    drop(caller);
    index.archive_steps(&query, 2, Pool::Ordinary, started + 60 * SECOND, false, &found).unwrap();
    drop(building);
    // No time for even one look.
    let (found, steps) = mpsc::channel();
    let late = index.archive_steps(&query, 2, Pool::Ordinary, Instant::now(), false, &found);
    drop(found);
    assert!(deadline(&late), "{late:?}");
    assert!(steps.iter().all(|step| step.unwrap().0.is_empty()));
}

#[test]
fn an_archive_search_reports_a_missing_or_stuck_archive_without_blocking_hot() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data")).unwrap();
    let index = Projection::open(store.clone(), ModelSignature::pinned()).unwrap();
    index.rebuild(Tier::Hot, &AtomicBool::new(false)).unwrap();
    let query = axis(1.);
    let (hits, searched) = index
        .search_archive(&query, 2, Pool::Ordinary, Instant::now() + 10 * SECOND)
        .finish();
    assert!(hits.is_empty());
    assert!(matches!(searched, Err(Error::Unavailable("Semantic search is not ready"))), "{searched:?}");
    index.rebuild(Tier::Cold, &AtomicBool::new(false)).unwrap();
    // A change the archive index cannot take in while another reader holds it.
    let reader = index.cold.state.read().unwrap();
    messages(&store, [(1, 0.9)]);
    let search = index.search_archive(&query, 2, Pool::Ordinary, Instant::now() + Duration::from_millis(300));
    index
        .snapshot_hot_until(Instant::now() + 10 * SECOND, |_, _| Ok(()), |_, ()| Ok(()))
        .unwrap();
    let (hits, searched) = search.finish();
    assert!(hits.is_empty() && deadline(&searched), "{searched:?}");
    drop(reader);
    let (hits, searched) = index
        .search_archive(&query, 2, Pool::Ordinary, Instant::now() + 10 * SECOND)
        .finish();
    searched.unwrap();
    assert_eq!(hits[0].target, "chunk-1");
}
