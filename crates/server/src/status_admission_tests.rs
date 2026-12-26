use super::*;
use crate::{Recall, RecallRequest, router};
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use std::{
    sync::{Condvar, Mutex, atomic::AtomicUsize},
    time::{Duration, Instant},
};
use tower::ServiceExt;

#[derive(Clone)]
struct Gate(Arc<(Mutex<bool>, Condvar)>);
impl Gate {
    fn new() -> Self {
        Self(Arc::new((Mutex::new(false), Condvar::new())))
    }
    fn wait(&self) {
        let (lock, changed) = &*self.0;
        let _guard = changed
            .wait_while(lock.lock().unwrap(), |released| !*released)
            .unwrap();
    }
    fn release(&self) {
        let (lock, changed) = &*self.0;
        *lock.lock().unwrap() = true;
        changed.notify_all();
    }
}
struct ReleaseOnDrop(Gate);
impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.0.release();
    }
}
struct StubRecall;
impl Recall for StubRecall {
    fn recall(&self, _: &RecallRequest, _: Instant) -> Result<Vec<Value>> {
        Ok(vec![json!({"id":"status-admission-fixture"})])
    }
    fn ready(&self) -> bool {
        true
    }
}
async fn request(state: AppState, path: &'static str) -> (StatusCode, Value) {
    let response = router(state)
        .oneshot(
            Request::get(path)
                .header("host", "127.0.0.1:8765")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 2 * 1024 * 1024)
        .await
        .unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

#[test]
fn canceled_status_keeps_admission_without_starving_health_or_recall() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(2)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let store = memento_core::Store::open(dir.path().join("data")).unwrap();
        let mut state = AppState::new(store).unwrap();
        state.recall = Some(Arc::new(StubRecall));
        let gate = Gate::new();
        let _release_on_failure = ReleaseOnDrop(gate.clone());
        let began = Arc::new(AtomicUsize::new(0));
        let (entered, started) = tokio::sync::oneshot::channel();
        let held = gate.clone();
        let counter = began.clone();
        let first = tokio::spawn(admitted_blocking(
            state.status_admission.clone(),
            move || {
                counter.fetch_add(1, Ordering::SeqCst);
                let _ = entered.send(());
                held.wait();
                Ok(())
            },
        ));
        tokio::time::timeout(Duration::from_secs(2), started)
            .await
            .unwrap()
            .unwrap();
        first.abort();
        assert!(first.await.is_err());

        let mut waiting = Vec::new();
        for _ in 0..40 {
            let held = gate.clone();
            let counter = began.clone();
            waiting.push(tokio::spawn(admitted_blocking(
                state.status_admission.clone(),
                move || {
                    counter.fetch_add(1, Ordering::SeqCst);
                    held.wait();
                    Ok(())
                },
            )));
        }
        // The actual HTTP status route must use the same admission gate.
        let mut queued_http = tokio::spawn(request(state.clone(), "/status"));
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut queued_http)
                .await
                .is_err()
        );
        let (health, recall) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(
                request(state.clone(), "/health"),
                request(state.clone(), "/recall?q=fixture")
            )
        })
        .await
        .expect("status waiters must leave the second blocking worker free");
        assert_eq!(health.0, StatusCode::OK);
        assert_eq!(recall.0, StatusCode::OK);
        assert_eq!(recall.1["memories"][0]["id"], "status-admission-fixture");
        assert_eq!(began.load(Ordering::SeqCst), 1);

        queued_http.abort();
        assert!(queued_http.await.is_err());
        for task in &waiting {
            task.abort();
        }
        for task in waiting {
            assert!(task.await.is_err());
        }
        assert_eq!(began.load(Ordering::SeqCst), 1);
        gate.release();
        let permit = tokio::time::timeout(
            Duration::from_secs(2),
            state.status_admission.clone().acquire_owned(),
        )
        .await
        .unwrap()
        .unwrap();
        drop(permit);
        state
            .store
            .capture(
                serde_json::from_value(json!({
                    "source":"synthetic",
                    "event_id":"after-admission",
                    "conversation_id":"fixture",
                    "kind":"user",
                    "text":"Fresh count after admission",
                    "metadata":{}
                }))
                .unwrap(),
            )
            .unwrap();
        let fresh = tokio::time::timeout(Duration::from_secs(2), request(state.clone(), "/status"))
            .await
            .unwrap();
        assert_eq!(fresh.0, StatusCode::OK);
        assert_eq!(fresh.1["captured"]["episodes"], 1);
        assert_eq!(state.status_admission.available_permits(), 1);
    });
}

#[tokio::test]
async fn status_admission_returns_after_sql_error_or_worker_panic() {
    let admission = Arc::new(Semaphore::new(1));
    assert!(
        admitted_blocking::<()>(admission.clone(), || Err(Error::Unavailable(
            "Fixture SQL error"
        )))
        .await
        .is_err()
    );
    assert_eq!(admission.available_permits(), 1);
    assert!(
        admitted_blocking::<()>(admission.clone(), || panic!("Fixture worker panic"))
            .await
            .is_err()
    );
    assert_eq!(admission.available_permits(), 1);
    let result = admitted_blocking(admission.clone(), || Ok(42))
        .await
        .unwrap_or_else(|_| panic!("admission must remain usable"));
    assert_eq!(result, 42);
    assert_eq!(admission.available_permits(), 1);
}

#[test]
fn busy_viewer_reads_queue_without_starving_recall() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(3)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let store = memento_core::Store::open(dir.path().join("data")).unwrap();
        let mut state = AppState::new(store).unwrap();
        state.recall = Some(Arc::new(StubRecall));
        let gate = Gate::new();
        let _release_on_failure = ReleaseOnDrop(gate.clone());
        let mut held = Vec::new();
        for _ in 0..2 {
            let (entered, started) = tokio::sync::oneshot::channel();
            let wait = gate.clone();
            held.push(tokio::spawn(admitted_blocking(
                state.viewer_admission.clone(),
                move || {
                    let _ = entered.send(());
                    wait.wait();
                    Ok(())
                },
            )));
            tokio::time::timeout(Duration::from_secs(2), started)
                .await
                .unwrap()
                .unwrap();
        }
        // Two viewer reads hold both permits; further UI requests wait without a worker.
        let mut graphs = (0..8)
            .map(|_| tokio::spawn(request(state.clone(), "/ui/api/graph")))
            .collect::<Vec<_>>();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(graphs.iter().all(|task| !task.is_finished()));
        let (health, recall) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(
                request(state.clone(), "/health"),
                request(state.clone(), "/recall?q=fixture")
            )
        })
        .await
        .expect("queued viewer reads must leave the third blocking worker free");
        assert_eq!(health.0, StatusCode::OK);
        assert_eq!(recall.0, StatusCode::OK);
        // Stale client requests are dropped before they ever reach SQL.
        for task in graphs.drain(1..) {
            task.abort();
        }
        gate.release();
        for task in held {
            assert!(task.await.unwrap().is_ok());
        }
        let graph = tokio::time::timeout(Duration::from_secs(2), graphs.remove(0))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(graph.0, StatusCode::OK);
        assert!(graph.1["nodes"].is_array());
        assert_eq!(state.viewer_admission.available_permits(), 2);
    });
}

/// Only a status request counts; the viewer page shows that count with readiness as it is.
#[tokio::test(flavor = "multi_thread")]
async fn the_viewer_shows_the_index_count_of_the_latest_status_request() {
    let dir = tempfile::tempdir().unwrap();
    let store = memento_core::Store::open(dir.path().join("data")).unwrap();
    let mut state = AppState::new(store).unwrap();
    state.recall = Some(Arc::new(StubRecall));
    let services = Arc::new(crate::runtime::Services::idle());
    state.services = Some(services.clone());
    let capture = json!({"source":"synthetic","event_id":"one","conversation_id":"fixture","kind":"user",
        "text":"Counted once","metadata":{}});
    state.store.capture(serde_json::from_value(capture).unwrap()).unwrap();

    let before = request(state.clone(), "/ui/api/processing").await.1["indexing"].clone();
    let search = json!({"engine":"qdrant-edge","ready":false,"cold_ready":false,"error":"not_ready"});
    assert_eq!(
        before,
        json!({"not_counted":true,"scope":"global","available":true,"error":null,"search":search})
    );
    let status = request(state.clone(), "/status").await.1;
    assert!(status.get("counting").is_none() && status["indexing"].get("counting").is_none());
    assert_eq!(status["indexing"]["unprepared_episodes"], 1);
    assert_eq!(status["indexing"]["waiting_messages"]["waiting"], 1);
    assert_eq!(status["indexing"]["scope"], "global");
    assert!(status["extraction"]["counted_at"].is_number());
    services.index_error.store(true, Ordering::Release);
    let after = request(state.clone(), "/ui/api/processing").await.1["indexing"].clone();
    assert_eq!(after["counted_at"], status["indexing"]["counted_at"]);
    assert_eq!(after["unprepared_episodes"], 1);
    assert_eq!(after["error"], "NativeIndexingError");
    assert!(after.get("not_counted").is_none() && after.get("counting").is_none());
}

// B15: serving health stays up while Drive or indexing fails; /health keeps its semantics.
#[test]
fn serving_health_is_split_from_drive_and_keeps_existing_probe() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let store = memento_core::Store::open(dir.path().join("data")).unwrap();
        let mut state = AppState::new(store).unwrap();
        state.recall = Some(Arc::new(StubRecall));
        let services = Arc::new(crate::runtime::Services::idle());
        state.services = Some(services.clone());
        let (health, serving) = (request(state.clone(), "/health").await, request(state.clone(), "/health/serving").await);
        assert_eq!((health.0, serving.0), (StatusCode::OK, StatusCode::OK));
        assert_eq!(serving.1["drive"]["reauthorization_required"], false);
        // Simulated revoked Drive while recall serves.
        services.reauthorization.store(true, Ordering::Release);
        let health = request(state.clone(), "/health").await;
        assert_eq!(health.0, StatusCode::SERVICE_UNAVAILABLE);
        let serving = request(state.clone(), "/health/serving").await;
        assert_eq!(serving.0, StatusCode::OK, "{}", serving.1);
        assert_eq!(serving.1["drive"]["reauthorization_required"], true);
        assert_eq!(serving.1["search_ready"], true);
        let recall = request(state.clone(), "/recall?q=fixture").await;
        assert_eq!(recall.0, StatusCode::OK);
        // Indexing failure is reported, not hidden; startup failure stops serving too.
        services.index_error.store(true, Ordering::Release);
        let serving = request(state.clone(), "/health/serving").await;
        assert_eq!((serving.0, serving.1["indexing_failed"].as_bool()), (StatusCode::OK, Some(true)));
        *services.startup_error.lock().unwrap() = Some("Synthetic startup failure");
        assert_eq!(request(state.clone(), "/health/serving").await.0, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(request(state.clone(), "/health").await.0, StatusCode::SERVICE_UNAVAILABLE);
    });
}

// Review-B #10: a Drive stand-in whose upload panics ends the real Cold worker thread.
struct PanickingCold(memento_maintenance::binding::PublicBinding);
impl memento_maintenance::cold::ColdStore for PanickingCold {
    fn binding(&self) -> &memento_maintenance::binding::PublicBinding {
        &self.0
    }
    fn upload(
        &self,
        _: &std::path::Path,
        _: &str,
        _: &str,
        _: &Value,
        _: &mut dyn FnMut(Value) -> Result<()>,
    ) -> Result<memento_maintenance::cold::ColdObject> {
        panic!("synthetic cold upload panic")
    }
    fn download(&self, _: &str, _: &std::path::Path, _: &str, _: u64) -> Result<()> {
        Err(Error::Unavailable("synthetic cold store"))
    }
    fn list_backups(&self) -> Result<Vec<memento_maintenance::cold::RemoteBackup>> {
        Ok(vec![])
    }
}

// Review-B #10: a Cold-only fault (the real Cold worker thread ended by a panic) leaves
// serving health up and reports the fault under Drive; `/health` keeps failing as before.
#[test]
fn cold_worker_fault_alone_never_fails_serving_health() {
    use std::os::unix::fs::PermissionsExt;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir(&data).unwrap();
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700)).unwrap();
        let store = memento_core::Store::open(&data).unwrap();
        let mut content: &[u8] = b"synthetic cold-bound original";
        let info = store.blobs().put(&mut content, 64).unwrap();
        store.write(|tx| { tx.register_blob(&info, "image/png")?; Ok(()) }).unwrap();
        let backend = Arc::new(PanickingCold(memento_maintenance::binding::PublicBinding {
            client_id: "synthetic".into(),
            account: "owner@example.test".into(),
            folder_id: "synthetic_folder".into(),
        }));
        let manager = memento_maintenance::cold::ColdManager::new(store.clone(), backend).unwrap();
        let cold = memento_maintenance::cold_runtime::ColdRuntime::new(
            manager,
            memento_maintenance::cold_runtime::ColdPolicy { after_days: 1, min_bytes: 1, ..Default::default() },
        )
        .unwrap();
        let mut state = AppState::new(store).unwrap();
        state.recall = Some(Arc::new(StubRecall));
        let services = Arc::new(crate::runtime::Services::idle());
        services.install_cold_runtime_for_test(cold.clone());
        state.services = Some(services.clone());
        cold.start().unwrap();
        let began = Instant::now();
        while !cold.stopped() {
            assert!(began.elapsed() < Duration::from_secs(10), "cold worker did not stop");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(request(state.clone(), "/health").await.0, StatusCode::SERVICE_UNAVAILABLE);
        let serving = request(state.clone(), "/health/serving").await;
        assert_eq!(serving.0, StatusCode::OK, "{}", serving.1);
        assert_eq!(serving.1["drive"]["cold_worker_stopped"], true, "{}", serving.1);
        assert_eq!(request(state.clone(), "/recall?q=fixture").await.0, StatusCode::OK);
    });
}

#[tokio::test]
async fn viewer_deadline_bounds_the_admission_wait_and_keeps_permits() {
    let admission = Arc::new(Semaphore::new(1));
    let held = admission.clone().acquire_owned().await.unwrap();
    let started = Instant::now();
    let waited = viewer_blocking(
        admission.clone(),
        started + Duration::from_millis(100),
        |_| Ok(1),
    )
    .await;
    assert!(matches!(
        waited,
        Err(ApiError(Error::Unavailable(m))) if m == memento_core::store::READ_DEADLINE
    ));
    assert!(started.elapsed() < Duration::from_secs(2));
    drop(held);
    // The same deadline reaches the read, which refuses to start once it has passed.
    let deadline = Instant::now() + Duration::from_secs(5);
    let seen = viewer_blocking(admission.clone(), deadline, move |d| Ok(d == deadline))
        .await
        .unwrap_or_else(|_| panic!("admission must remain usable"));
    assert!(seen);
    assert_eq!(admission.available_permits(), 1);
}

#[tokio::test]
async fn explicit_recall_timeout_keeps_permit_until_native_work_exits() {
    let admission = Arc::new(Semaphore::new(1));
    let gate = Gate::new();
    let release = ReleaseOnDrop(gate.clone());
    let result = crate::recall_blocking(
        Some(admission.clone()),
        Instant::now() + Duration::from_millis(150),
        move || {
            gate.wait();
            Ok(())
        },
    ).await;
    assert!(matches!(result, Err(ApiError(Error::Unavailable("Semantic search deadline expired")))));
    assert_eq!(admission.available_permits(), 0);
    drop(release);
    let permit = tokio::time::timeout(Duration::from_secs(2), admission.acquire_owned()).await;
    assert!(matches!(permit, Ok(Ok(_))));
}

#[tokio::test]
async fn history_admission_status_uses_only_the_last_global_observation() {
    let dir = tempfile::tempdir().unwrap();
    let store = memento_core::Store::open(dir.path().join("data")).unwrap();
    let mut state = AppState::new(store).unwrap();
    state.processing = state.processing.with_history_limits(4, 2).unwrap();
    let (code, initial) = request(state.clone(), "/status").await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(initial["extraction"]["admission"]["stale"], true);
    state
        .processing
        .pool(serde_json::from_value(json!({"kind":"extract"})).unwrap())
        .unwrap();
    let (_, fresh) = request(state.clone(), "/status").await;
    let admission = &fresh["extraction"]["admission"];
    assert_eq!(admission["paused"], false);
    assert_eq!(admission["pending"], 0);
    assert_eq!(admission["stale"], false);
    let (code, local) = request(state, "/status?source=fixture").await;
    assert_eq!(code, StatusCode::OK);
    assert!(local["extraction"].get("admission").is_none());
}
