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
fn explicit_lag_waiters_release_the_cut_and_share_one_catch_up() {
    let (_dir, store, index) = archive(1);
    store.write(|tx| {
        for _ in 0..=FOREGROUND_EVENTS {
            tx.touch_vector(1, Tier::Hot)?;
            tx.touch_vector(1, Tier::Cold)?;
        }
        Ok(())
    }).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let until = Instant::now() + 6 * SECOND;
    let waits: Vec<_> = (0..8).map(|_| LagWait::new(stop.clone())).collect();
    std::thread::scope(|scope| {
        let requests: Vec<_> = waits.iter().map(|lag| scope.spawn(|| {
            let mut timing = SnapshotTiming::default();
            index.recall_hot(until, false, Some(lag), &mut timing, |_, _| Ok(()), |_, ()| Ok(())).unwrap();
            assert!(!timing.behind);
            timing.caught_up
        })).collect();
        let cold = Arc::new(LagWait::new(stop));
        let search = index.search_archive_with_wait(&axis(1.), 1, Pool::Ordinary, until, until, SECOND, Some(cold.clone()));
        while waits.iter().chain([cold.as_ref()]).any(|lag| lag.refusals.load(Ordering::Relaxed) == 0) {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(index.hot.saved.try_lock().is_ok());
        assert!(index.hot.state.try_write().is_ok());
        assert!(index.archive_search.try_lock().is_ok());
        std::thread::sleep(Duration::from_millis(120));
        for wait in waits.iter().chain([cold.as_ref()]) {
            assert_eq!(wait.refusals.load(Ordering::Relaxed), 1);
        }
        // One background page per tier leaves the tail small enough for one caller.
        assert!(!index.follow(Tier::Hot).unwrap());
        assert!(!index.follow(Tier::Cold).unwrap());
        let advanced = requests.into_iter().map(|r| r.join().unwrap()).filter(|v| *v).count();
        assert_eq!(advanced, 1);
        let (hits, searched) = search.finish();
        searched.unwrap();
        assert_eq!(hits.len(), 1);
    });
}

#[test]
fn explicit_lag_wait_stops_and_reserves_time_for_the_answer() {
    let (_dir, store, index) = archive(1);
    store.write(|tx| {
        for _ in 0..=FOREGROUND_EVENTS { tx.touch_vector(1, Tier::Hot)?; }
        Ok(())
    }).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let ask = |until, lag: &LagWait| {
        let mut timing = SnapshotTiming::default();
        index.recall_hot(until, false, Some(lag), &mut timing, |_, _| Ok(()), |_, ()| Ok(()))?;
        Ok(timing.behind)
    };
    let start = Instant::now();
    let until = start + Duration::from_millis(500);
    let budget = LagWait::new(stop.clone());
    assert!(ask(until, &budget).unwrap());
    assert!(Instant::now() < until);
    // A short first cut did not use the entire request's allowance. A later
    // cut still waits, even after the first cut's wait deadline has passed.
    let later = Instant::now();
    assert!(ask(later + Duration::from_millis(500), &budget).unwrap());
    assert!(later.elapsed() >= Duration::from_millis(200));
    assert!(deadline(&ask(start, &LagWait::new(stop.clone()))));
    let lag = LagWait::new(stop.clone());
    let start = Instant::now();
    std::thread::scope(|scope| {
        let request = scope.spawn(|| ask(start + 10 * SECOND, &lag));
        while lag.refusals.load(Ordering::Relaxed) == 0 {
            assert!(start.elapsed() < SECOND);
            std::thread::sleep(Duration::from_millis(5));
        }
        stop.store(true, Ordering::Release);
        assert!(request.join().unwrap().is_err());
        assert!(start.elapsed() < SECOND);
    });
}

#[test]
fn glance_effort_changes_one_look_without_rebuilding_v8() {
    const SETTING: &str = "MEMENTO_ARCHIVE_GLANCE_EFFORT";
    const FIXTURE: &str = "MEMENTO_TEST_GLANCE_DIR";
    let Some(path) = std::env::var_os(FIXTURE) else {
        // Each process opens the same archive with fresh startup settings.
        let dir = tempfile::tempdir().unwrap();
        for setting in [None, Some("128"), Some(""), Some("8"), Some("900")] {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child.args(["--exact", "archive_search_tests::glance_effort_changes_one_look_without_rebuilding_v8"])
                .env(FIXTURE, dir.path().join("data"))
                .env("MEMENTO_SPEECH_ONLY", "1")
                .env_remove(SETTING);
            if let Some(value) = setting {
                child.env(SETTING, value);
            }
            assert!(child.status().unwrap().success(), "setting {setting:?}");
        }
        assert!(dir.path().join("data/search/cold-speech-v8-000/edge").is_dir());
        return;
    };
    let store = Store::open(path).unwrap();
    let index = Projection::open(store.clone(), ModelSignature::pinned()).unwrap();
    let expected = match std::env::var(SETTING).as_deref() {
        Err(_) => {
            messages(&store, (1..=160).map(|seq| (seq, 1. - seq as f32 / 1000.)));
            index.rebuild(Tier::Cold, &AtomicBool::new(false)).unwrap();
            16
        }
        Ok("128") => 128,
        Ok("900") => 512,
        _ => 16,
    };
    assert_eq!(index.glance_effort, expected);
    assert!(index.cold.state.read().unwrap().shard.is_some());
    assert!(index.synchronize(Tier::Cold).unwrap());
    for limit in [10, 150] {
        let (found, steps) = mpsc::channel();
        let until = Instant::now() + 10 * SECOND;
        index.archive_steps(&axis(1.), limit, Pool::Ordinary, until, until, SECOND, true, &found).unwrap();
        drop(found);
        let sizes: Vec<_> = steps.iter().map(|step| {
            let (hits, last) = step.unwrap();
            (hits.len(), last)
        }).collect();
        assert_eq!(sizes, [(0, false), (limit.min(expected), true)]);
    }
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
        let search = index.search_archive(&query, limit, Pool::Ordinary, Instant::now() + 10 * SECOND, Instant::now() + 10 * SECOND, 10 * SECOND);
        let (hits, searched) = search.finish();
        searched.unwrap();
        assert_eq!(hits.len(), limit.min(120));
        assert_eq!(targets(&hits), targets(&full(limit)));
    }
    // A message archived after the last save is found as well.
    messages(&store, [(500, 0.9999)]);
    let search = index.search_archive(&query, 1, Pool::Ordinary, Instant::now() + 10 * SECOND, Instant::now() + 10 * SECOND, 10 * SECOND);
    assert_eq!(targets(&search.finish().0)[0].0, "chunk-500");
}

#[test]
fn an_archive_search_looks_quickly_first_and_every_look_improves_on_the_last() {
    let (_dir, _store, index) = archive(120);
    let (found, steps) = mpsc::channel();
    let until = Instant::now() + 10 * SECOND;
    index.archive_steps(&axis(1.), 100, Pool::Ordinary, until, until, 10 * SECOND, false, &found).unwrap();
    drop(found);
    let steps: Vec<_> = steps.iter().map(|step| step.unwrap()).collect();
    // Before each look the caller hears the last result once more: it shows whether it still listens.
    let mut sizes: Vec<_> = steps.iter().map(|(hits, last)| (hits.len(), *last)).collect();
    sizes.dedup();
    let looks: Vec<_> = [0, 16, 24, 32, 48, 64, 96].into_iter().map(|n| (n, false)).chain([(100, true)]).collect();
    assert_eq!(sizes, looks);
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
        .search_archive(&query, 2, Pool::Ordinary, started + Duration::from_millis(200), started + Duration::from_millis(200), 10 * SECOND)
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
        .search_archive(&query, 2, Pool::Ordinary, Instant::now() + 10 * SECOND, Instant::now() + 10 * SECOND, 10 * SECOND)
        .finish();
    searched.unwrap();
    assert_eq!(hits.len(), 2);
    // Neither touches the index, which nobody could read now.
    let building = index.cold.state.write().unwrap();
    let (found, caller) = mpsc::channel();
    drop(caller);
    index.archive_steps(&query, 2, Pool::Ordinary, started + 60 * SECOND, started + 60 * SECOND, 60 * SECOND, false, &found).unwrap();
    drop(building);
    // No time for even one look.
    let (found, steps) = mpsc::channel();
    let late = index.archive_steps(&query, 2, Pool::Ordinary, Instant::now(), Instant::now(), SECOND, false, &found);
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
        .search_archive(&query, 2, Pool::Ordinary, Instant::now() + 10 * SECOND, Instant::now() + 10 * SECOND, 10 * SECOND)
        .finish();
    assert!(hits.is_empty());
    assert!(matches!(searched, Err(Error::Unavailable("Semantic search is not ready"))), "{searched:?}");
    index.rebuild(Tier::Cold, &AtomicBool::new(false)).unwrap();
    // A change the archive index cannot take in while another reader holds it.
    let reader = index.cold.state.read().unwrap();
    messages(&store, [(1, 0.9)]);
    let search = index.search_archive(&query, 2, Pool::Ordinary, Instant::now() + Duration::from_millis(300), Instant::now() + Duration::from_millis(300), 10 * SECOND);
    index
        .snapshot_hot_until(Instant::now() + 10 * SECOND, |_, _| Ok(()), |_, ()| Ok(()))
        .unwrap();
    let (hits, searched) = search.finish();
    assert!(hits.is_empty() && deadline(&searched), "{searched:?}");
    drop(reader);
    let (hits, searched) = index
        .search_archive(&query, 2, Pool::Ordinary, Instant::now() + 10 * SECOND, Instant::now() + 10 * SECOND, 10 * SECOND)
        .finish();
    searched.unwrap();
    assert_eq!(hits[0].target, "chunk-1");
}

#[test]
fn a_first_look_passes_every_deeper_look_that_waits() {
    let (_dir, _store, index) = archive(120);
    let running = index.archive_search.lock().unwrap();
    let order = Mutex::new(Vec::new());
    let turn = |first: bool| {
        let turn = index.archive_turn(Instant::now() + 10 * SECOND, first).unwrap();
        order.lock().unwrap().push(first);
        drop(turn);
    };
    std::thread::scope(|scope| {
        let turn = &turn;
        // The deeper look waits longest and still goes last.
        scope.spawn(move || turn(false));
        std::thread::sleep(Duration::from_millis(50));
        for _ in 0..3 {
            scope.spawn(move || turn(true));
        }
        while index.archive_looks.load(Ordering::Acquire) < 3 {
            std::thread::sleep(Duration::from_millis(1));
        }
        drop(running);
    });
    assert_eq!(*order.lock().unwrap(), [true, true, true, false]);
    assert_eq!(index.archive_looks.load(Ordering::Acquire), 0);
    // A deeper look that gives up says so.
    let _looking = index.archive_looks.fetch_add(1, Ordering::AcqRel);
    assert!(deadline(&index.archive_turn(Instant::now() + Duration::from_millis(50), false).map(drop)));
}

#[test]
fn an_archive_search_makes_way_after_its_share_unless_it_is_alone() {
    let (_dir, _store, index) = archive(120);
    let looks = |share| {
        let (found, steps) = mpsc::channel();
        index.archive_steps(&axis(1.), 100, Pool::Ordinary, Instant::now() + 60 * SECOND, Instant::now() + 60 * SECOND, share, false, &found).unwrap();
        drop(found);
        steps.iter().map(|step| step.unwrap().1).collect::<Vec<_>>()
    };
    let alone = looks(Duration::ZERO);
    // Seven looks, each with a word to the caller before it.
    assert_eq!((alone.len(), alone.last()), (14, Some(&true)));
    // Another search waits for its turn: the first look is the answer, and it says it is partial.
    let other = Counted::one(&index.archive_searches);
    assert_eq!(looks(Duration::ZERO), [false, false]);
    let search = index.search_archive(&axis(1.), 100, Pool::Ordinary, Instant::now() + 60 * SECOND, Instant::now() + 60 * SECOND, Duration::ZERO);
    let (hits, searched) = search.finish();
    assert!(hits.len() == 16 && deadline(&searched), "{} {searched:?}", hits.len());
    // It has time left in its share.
    assert_eq!(looks(60 * SECOND).last(), Some(&true));
    drop(other);
    assert_eq!(index.archive_searches.load(Ordering::Acquire), 0);
}

#[test]
fn a_search_whose_caller_left_while_it_waited_looks_no_more() {
    let (_dir, _store, index) = archive(120);
    // Lets the first look pass and holds back the next one.
    index.archive_looks.fetch_add(1, Ordering::AcqRel);
    let (found, steps) = mpsc::channel();
    let search = {
        let index = index.clone();
        std::thread::spawn(move || {
            index.archive_steps(&axis(1.), 100, Pool::Ordinary, Instant::now() + 5 * SECOND, Instant::now() + 5 * SECOND, SECOND, false, &found)
        })
    };
    let first = (0..2).map(|_| steps.recv().unwrap().unwrap().0.len()).collect::<Vec<_>>();
    assert_eq!(first, [0, 16]);
    drop(steps);
    // Any further look would wait here until the time is up, and say so.
    let closed = index.cold.state.write().unwrap();
    index.archive_looks.fetch_sub(1, Ordering::AcqRel);
    assert!(search.join().unwrap().is_ok());
    drop(closed);
}

#[test]
fn an_archive_search_takes_no_closer_look_after_enough_time_if_it_found_something() {
    let (_dir, _store, index) = archive(120);
    let looks = |pool| {
        let (found, steps) = mpsc::channel();
        let begun = Instant::now();
        index.archive_steps(&axis(1.), 100, pool, begun + 60 * SECOND, begun, 60 * SECOND, false, &found).unwrap();
        drop(found);
        steps.iter().map(|step| step.unwrap()).map(|(hits, last)| (hits.len(), last)).collect::<Vec<_>>()
    };
    assert_eq!(looks(Pool::Ordinary), [(0, false), (16, false)]);
    let search = index.search_archive(&axis(1.), 100, Pool::Ordinary, Instant::now() + 60 * SECOND, Instant::now(), 60 * SECOND);
    let (hits, searched) = search.finish();
    assert!(hits.len() <= 16 && deadline(&searched), "{} {searched:?}", hits.len());
    // Nothing in this archive belongs to a memory: every look is taken.
    let nothing = looks(Pool::Historical);
    assert!(nothing.len() == 14 && nothing.iter().all(|(hits, _)| *hits == 0), "{nothing:?}");
}

#[test]
fn a_search_that_found_something_ends_early_and_one_that_did_not_goes_on() {
    let hit = || SearchHit { seq: 1, target: "chunk-1".into(), kind: "episode".into(), version: 0, cosine: 0.9, memory_type: None };
    let ask = |found: Vec<Vec<SearchHit>>| {
        let (steps, receiver) = mpsc::channel();
        for hits in found {
            steps.send(Ok((hits, false))).unwrap();
        }
        let begun = Instant::now();
        let search = ArchiveSearch { steps: receiver, until: begun + Duration::from_millis(600), enough: begun + Duration::from_millis(100) };
        let (hits, searched) = search.finish();
        assert!(matches!(searched, Err(Error::Unavailable(DEADLINE))));
        drop(steps);
        (hits.len(), begun.elapsed())
    };
    let (hits, took) = ask(vec![vec![], vec![hit()], vec![hit(), hit()]]);
    assert!(hits == 2 && took < Duration::from_millis(500), "{hits} {took:?}");
    let (hits, took) = ask(vec![vec![]]);
    assert!(hits == 0 && took >= Duration::from_millis(600), "{hits} {took:?}");
}
