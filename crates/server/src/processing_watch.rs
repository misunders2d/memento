//! Notices that memory processing has stopped finishing work. The processing runner lives
//! outside this service and can only fail into its own journal, so recall replies carry
//! the state to the owner's agents. It counts finished units, never model errors: any
//! model, agent or runner that stops finishing due work is noticed the same way.
//! In memory only: a service restart starts the wait again.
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
    /// Last poll of any runner; `None` until one is seen, so an unprocessed server is silent.
    polled: Option<Instant>,
}
#[derive(Default)]
pub(crate) struct Watch(Mutex<State>);
fn count(value: &Value) -> i64 {
    value.as_i64().unwrap_or(0)
}
impl Watch {
    /// A runner start asked what is due.
    pub(crate) fn polled(&self, pool: &Value, now: Instant) {
        let ready = |kind: &str| {
            pool["ready_jobs"]
                .as_array()
                .is_some_and(|jobs| jobs.iter().any(|job| job["kind"] == kind && count(&job["count"]) > 0))
        };
        let due = [
            count(&pool["eligible_extract_conversations"]) > 0 || ready("extract"),
            count(&pool["ready_candidates"]) > 0
                || count(&pool["pending_maintenance_groups"]) > 0
                || ready("consolidate"),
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
    pub(crate) fn finished(&self, kind: &str) {
        if let (Some(index), Ok(mut state)) =
            (KINDS.iter().position(|(name, _)| *name == kind), self.0.lock())
        {
            state.waiting[index] = None;
        }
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
    fn only_unfinished_due_work_or_a_silent_runner_counts_as_stalled() {
        let start = Instant::now();
        let at = |minutes: u64| start + Duration::from_secs(minutes * 60);
        let extract = json!({"eligible_extract_conversations":2,"ready_jobs":[]});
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
        watch.finished("consolidate");
        assert_eq!(watch.stalled_hours(at(1_200)), Some(10), "another kind's unit proves nothing");
        watch.finished("extract");
        assert_eq!(watch.stalled_hours(at(1_200)), None);
        assert_eq!(watch.stalled_hours(at(1_200 + 240)), Some(4), "the runner stopped polling");
        let nightly = Watch::default();
        poll(&nightly, &consolidate, 0..=2_400, 1_800);
        nightly.finished("consolidate");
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
        watch.finished("extract");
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
        // A finished unit clears its own kind.
        state
            .store
            .write(|tx| {
                tx.sql().execute(
                    "INSERT INTO jobs(id,job_key,kind,payload,state,available_at,attempts) \
                        VALUES('unit','unit','extract','{}','done',0,1)",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        state.processing_watch.finished("consolidate");
        state.unit_finished("missing");
        assert_eq!(send(recall()).await["processing_stalled_hours"], 6);
        state.processing_watch.polled(&due, Instant::now());
        state.unit_finished("unit");
        assert!(send(recall()).await.get("processing_stalled_hours").is_none());
        state.processing_watch.polled(&due, earlier);
        // Nothing is due in this empty store, so a real poll clears the stall.
        let poll = Request::post("/work/pool")
            .header("host", "memento")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"kind":"extract"}"#))
            .unwrap();
        assert_eq!(send(poll).await["eligible_extract_conversations"], 0);
        assert!(send(recall()).await.get("processing_stalled_hours").is_none());
    }
}
