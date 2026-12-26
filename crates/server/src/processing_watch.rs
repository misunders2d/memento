//! Notices that memory processing has stopped finishing work. The processing runner lives
//! outside this service and can only fail into its own journal, so recall replies carry
//! the state to the owner's agents. It counts finished units, never model errors: any
//! model, agent or runner that stops finishing due work is noticed the same way.
//! In memory only: a service restart starts the waits again.
use serde_json::Value;
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};
/// The timer polls every fifteen minutes and a unit takes minutes, so three hours without
/// a finished extraction is a fault, never a slow model. Consolidation runs in one nightly
/// window: thirty hours always contain a whole one.
const KINDS: [(&str, Duration); 2] = [
    ("extract", Duration::from_secs(3 * 3600)),
    ("consolidate", Duration::from_secs(30 * 3600)),
];
/// A runner that polled before and then stays silent.
const SILENT: Duration = Duration::from_secs(3 * 3600);
#[derive(Default)]
struct State {
    /// Per kind: when due work was first seen since that kind last finished a unit.
    waiting: [Option<Instant>; 2],
    /// Last poll or finished unit of any runner, or service start where processing has worked before;
    /// `None` keeps a server that never had a runner silent.
    polled: Option<Instant>,
}
#[derive(Default)]
pub(crate) struct Watch(Mutex<State>);
fn count(value: &Value) -> i64 {
    value.as_i64().unwrap_or(0)
}
impl Watch {
    pub(crate) fn new(store: &memento_core::store::Store) -> memento_core::Result<Self> {
        let processed = store.read(|tx| {
            Ok(tx.sql().query_row("SELECT EXISTS(SELECT 1 FROM extraction_runs)", [], |row| row.get(0))?)
        })?;
        let polled = if processed { Some(Instant::now()) } else { None };
        Ok(Self(Mutex::new(State { polled, ..State::default() })))
    }
    /// A runner start asked what is due.
    pub(crate) fn polled(&self, pool: &Value, now: Instant) {
        // `jobs` also lists work that is leased or backing off after a failure: a failed
        // attempt is not progress, so it must not look like an empty queue.
        let queued = |kind: &str| {
            pool["jobs"]
                .as_array()
                .is_some_and(|jobs| jobs.iter().any(|job| job["kind"] == kind && count(&job["count"]) > 0))
        };
        let due = [
            count(&pool["eligible_extract_conversations"]) > 0 || queued("extract"),
            count(&pool["ready_candidates"]) > 0
                || count(&pool["pending_maintenance_groups"]) > 0
                || queued("consolidate"),
        ];
        if let Ok(mut state) = self.0.lock() {
            state.polled = Some(now);
            for (waiting, due) in state.waiting.iter_mut().zip(due) {
                *waiting = due.then(|| waiting.unwrap_or(now));
            }
        }
    }
    /// A runner without the pool step claims directly: offered work is due until finished.
    /// An empty answer proves nothing (closed window, excluded retries), so it clears nothing.
    pub(crate) fn claimed(&self, claim: &Value, now: Instant) {
        if let Ok(mut state) = self.0.lock() {
            state.polled = Some(now);
            for item in claim["work"].as_array().into_iter().flatten() {
                if let Some(index) = KINDS.iter().position(|(kind, _)| item["kind"] == *kind) {
                    state.waiting[index].get_or_insert(now);
                }
            }
        }
    }
    /// Also a sign of life: one catch-up run polls once and then works for many hours.
    pub(crate) fn finished(&self, kind: &str, now: Instant) {
        if let (Some(index), Ok(mut state)) =
            (KINDS.iter().position(|(name, _)| *name == kind), self.0.lock())
        {
            state.waiting[index] = None;
            state.polled = Some(now);
        }
    }
    pub(crate) fn notice(&self, now: Instant, progress: Option<&memento_domain::batch_progress::Progress>) -> Option<u64> {
        let Some(progress) = progress else { return self.stalled_hours(now) };
        let waiting = progress.waiting_hours(now);
        let open = progress.window_open();
        let state = self.0.lock().ok()?;
        let hours = |since: Instant| now.saturating_duration_since(since).as_secs() / 3600;
        // A retry delays the batch notice, but cannot hide a stopped runner.
        state.waiting[0].map(hours)
            .max(waiting)
            .max(state.polled.filter(|_| open).map(hours))
            .filter(|hours| *hours >= 3)
    }
    /// Whole hours since processing last worked, once that is long enough to be a fault.
    pub(crate) fn stalled_hours(&self, now: Instant) -> Option<u64> {
        let state = self.0.lock().ok()?;
        KINDS
            .iter()
            .zip(state.waiting)
            .map(|((_, limit), since)| (since, *limit))
            .chain([(state.polled, SILENT)])
            .filter_map(|(since, limit)| Some((now.saturating_duration_since(since?), limit)))
            .filter(|(age, limit)| age >= limit)
            .map(|(age, _)| age.as_secs() / 3600)
            .max()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn opt_in_notice_respects_schedule_and_independent_extraction() {
        let watch = Watch::default();
        let progress = memento_domain::batch_progress::Progress::default();
        let start = Instant::now();
        let later = start + SILENT;
        watch.polled(&json!({"ready_candidates":3}), start);
        assert_eq!(watch.notice(later, Some(&progress)), Some(3));
        let hour = chrono::Timelike::hour(&chrono::Utc::now());
        progress.schedule(&format!("UTC {:02}:00 {:02}:00", (hour+2)%24, (hour+4)%24));
        assert_eq!(watch.notice(later, Some(&progress)), None);
        watch.polled(&json!({"eligible_extract_conversations":1}), start);
        assert_eq!(watch.notice(later, Some(&progress)), Some(3));
    }
    #[test]
    fn stopped_runner_is_visible_while_only_a_future_repair_waits() {
        let dir = tempfile::tempdir().unwrap();
        let store = memento_core::store::Store::open(dir.path().join("data")).unwrap();
        store.write(|tx| {
            tx.sql().execute("INSERT INTO repair_groups(id,seed_ids,frontier,reviewed_ids,state,available_at,created_at,updated_at)
                VALUES('r','[]','[]','[]','pending',unixepoch()+86400,'','')", [])?;
            Ok(())
        }).unwrap();
        let mut state = crate::AppState::new(store).unwrap();
        let progress = std::sync::Arc::new(memento_domain::batch_progress::Progress::default());
        state.processing.consolidator.progress = Some(progress.clone());
        let pool = state.processing.pool(serde_json::from_value(json!({"kind":"extract"})).unwrap()).unwrap();
        let start = Instant::now();
        state.processing_watch.polled(&pool, start);
        assert_eq!(progress.waiting_hours(start + SILENT), None);
        assert_eq!(state.processing_watch.notice(start + SILENT, Some(&progress)), Some(3));
    }
    #[test]
    fn only_unfinished_due_work_or_a_silent_runner_counts_as_stalled() {
        let start = Instant::now();
        let at = |minutes: u64| start + Duration::from_secs(minutes * 60);
        let extract = json!({"eligible_extract_conversations":2,"jobs":[]});
        let consolidate = json!({"eligible_extract_conversations":0,"ready_candidates":9});
        let idle = json!({"eligible_extract_conversations":0,"ready_candidates":0});
        let poll = |watch: &Watch, pool: &Value, minutes: std::ops::RangeInclusive<u64>, limit: u64| {
            let first = *minutes.start();
            for minute in minutes.step_by(15) {
                watch.polled(pool, at(minute));
                assert_eq!(watch.stalled_hours(at(minute)).is_some(), minute >= first + limit, "{minute}");
            }
        };
        let watch = Watch::default();
        assert_eq!(watch.stalled_hours(at(9_000)), None, "no runner was ever seen");
        poll(&watch, &idle, 0..=600, u64::MAX / 2);
        poll(&watch, &extract, 600..=1_200, 180);
        assert_eq!(watch.stalled_hours(at(1_200)), Some(10));
        watch.finished("consolidate", at(1_200));
        assert_eq!(watch.stalled_hours(at(1_200)), Some(10), "another kind's unit proves nothing");
        watch.finished("extract", at(1_200));
        assert_eq!(watch.stalled_hours(at(1_200)), None);
        assert_eq!(watch.stalled_hours(at(1_200 + 240)), Some(4), "the runner stopped polling");
        // One catch-up run polls once, then finishes units for ten hours.
        let long = Watch::default();
        long.polled(&extract, at(0));
        for minute in (15..=600).step_by(15) {
            long.finished("extract", at(minute));
            assert_eq!(long.stalled_hours(at(minute)), None);
        }
        // Failing attempts keep the job leased or backing off: never due, never finished.
        let failing = Watch::default();
        let held = json!({"eligible_extract_conversations":0,"ready_jobs":[],
            "jobs":[{"kind":"extract","state":"pending","count":1}]});
        for minute in (0..=240).step_by(15) {
            failing.polled(if minute % 30 == 0 { &extract } else { &held }, at(minute));
        }
        assert_eq!(failing.stalled_hours(at(240)), Some(4));
        let nightly = Watch::default();
        poll(&nightly, &consolidate, 0..=2_400, 1_800);
        nightly.finished("consolidate", at(2_400));
        assert_eq!(nightly.stalled_hours(at(2_400)), None);
    }
    #[test]
    fn a_runner_that_only_claims_is_watched_too() {
        let start = Instant::now();
        let at = |minutes: u64| start + Duration::from_secs(minutes * 60);
        let watch = Watch::default();
        for minute in (0..=240).step_by(15) {
            watch.claimed(&json!({"work":[{"kind":"extract"}]}), at(minute));
            watch.claimed(&json!({"work":[]}), at(minute));
        }
        assert_eq!(watch.stalled_hours(at(240)), Some(4));
        watch.finished("extract", at(240));
        assert_eq!(watch.stalled_hours(at(240)), None);
    }
    // The runner's poll starts the watch, and recall replies carry the result.
    #[tokio::test]
    async fn a_stall_reaches_recall_replies_and_a_poll_reaches_the_watch() {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt;
        let dir = tempfile::tempdir().unwrap();
        let store = memento_core::store::Store::open(dir.path().join("data")).unwrap();
        let mut state = crate::AppState::new(store).unwrap();
        state.allowed_hosts = std::sync::Arc::new(vec!["memento".to_owned()]);
        let send = |request: Request<Body>| {
            let app = crate::router(state.clone());
            async move {
                let response = app.oneshot(request).await.unwrap();
                let bytes = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
                serde_json::from_slice::<Value>(&bytes).unwrap()
            }
        };
        let recall = || Request::get("/recall?query=synthetic").header("host", "memento").body(Body::empty()).unwrap();
        let healthy = send(recall()).await;
        assert!(healthy["memories"].is_array() && healthy.get("processing_stalled_hours").is_none());
        let due = json!({"eligible_extract_conversations":1});
        let earlier = Instant::now().checked_sub(SILENT * 2).unwrap();
        state.processing_watch.polled(&due, earlier);
        assert_eq!(send(recall()).await["processing_stalled_hours"], 6);
        state.processing_watch.finished("consolidate", earlier);
        assert_eq!(send(recall()).await["processing_stalled_hours"], 6);
        // Nothing is due in this empty store, so a real poll clears the stall.
        let poll = Request::post("/work/pool")
            .header("host", "memento")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"kind":"extract"}"#))
            .unwrap();
        assert_eq!(send(poll).await["eligible_extract_conversations"], 0);
        assert!(send(recall()).await.get("processing_stalled_hours").is_none());
    }
    // One real unit through each completion route: claim, finish, and the stall is gone.
    #[tokio::test]
    async fn a_real_finished_unit_clears_the_stall_on_both_completion_routes() {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt;
        for route in ["/work/complete", "/work"] {
            let dir = tempfile::tempdir().unwrap();
            let store = memento_core::store::Store::open(dir.path().join("data")).unwrap();
            let state = crate::AppState::new(store).unwrap();
            let post = |path: &str, body: Value| {
                let app = crate::router(state.clone());
                let request = Request::post(path)
                    .header("host", "127.0.0.1:8765")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap();
                async move {
                    let response = app.oneshot(request).await.unwrap();
                    let status = response.status();
                    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
                    assert!(status.is_success(), "{status} {}", String::from_utf8_lossy(&bytes));
                    serde_json::from_slice::<Value>(&bytes).unwrap()
                }
            };
            post(
                "/episodes",
                json!({"source":"native:synthetic:pi","event_id":"one","conversation_id":"thread","kind":"user",
                    "text":"A pending source fact","occurred_at":"2026-01-01T12:00:00+02:00","metadata":{}}),
            )
            .await;
            post("/work/compaction", json!({"source":"native:synthetic:pi","conversation_id":"thread"})).await;
            let claimed =
                post("/work/claim", json!({"agent":"synthetic","timezone":"UTC","kinds":["extract"]})).await;
            // The claim itself started the wait; a later poll still sees the leased job.
            let later = Instant::now() + SILENT;
            state.processing_watch.polled(&json!({"jobs":[{"kind":"extract","state":"leased","count":1}]}), later);
            assert_eq!(state.processing_watch.stalled_hours(later), Some(3));
            let unit = &claimed["work"][0];
            let windows: Vec<Value> = unit["input"]["windows"]
                .as_array()
                .unwrap()
                .iter()
                .map(|window| json!({"id":window["id"],"candidates":[]}))
                .collect();
            let done = json!({"id":unit["id"],"owner":unit["owner"],"agent":"synthetic","output":{"windows":windows}});
            if route == "/work" {
                post(route, json!({"action":"submit","command":{"complete":done}})).await;
            } else {
                post(route, done).await;
            }
            // More work is due, but its wait starts over because the unit above finished.
            state.processing_watch.polled(&json!({"eligible_extract_conversations":1}), later);
            assert_eq!(state.processing_watch.stalled_hours(later), None, "{route}");
        }
    }
}
