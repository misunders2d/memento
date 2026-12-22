//! Stored-row counts for `/status`, taken off the request path. On a large store
//! they read tens of gigabytes (8.5 minutes measured), so a request waits only
//! `WAIT` for them. A store that counts faster is always recounted; a slower one
//! serves its latest completed count with its age and recounts at most hourly.
use crate::operational_status::stored_counts;
use memento_core::{Error, Result, Store};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};
use tokio::sync::watch;

/// Longest wait of one request, inside the runner's 15-second client timeout.
pub const WAIT: Duration = Duration::from_secs(8);
/// Age at which a count that took longer than `WAIT` is replaced on demand.
pub const REFRESH_SECONDS: f64 = 3600.;
/// Sources remembered at once; the source is free text from the caller.
const SOURCES: usize = 64;

#[derive(Clone)]
struct Counted {
    at: f64,
    took: Duration,
    counts: Value,
}
#[derive(Default)]
struct Entry {
    latest: Option<Counted>,
    /// Closed by the counting thread when it ends, however it ends.
    running: Option<watch::Receiver<()>>,
}
impl Entry {
    fn running(&self) -> Option<watch::Receiver<()>> {
        self.running.clone().filter(|done| done.has_changed().is_ok())
    }
}
#[derive(Default)]
pub struct StatusCounts {
    entries: Mutex<HashMap<Option<String>, Entry>>,
    /// One count reads the store at a time.
    turn: Mutex<()>,
}
fn held<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|e| e.into_inner())
}
impl StatusCounts {
    /// Counts of `source` (`None` is the whole store), or `None` while the first
    /// count is still running.
    pub async fn get(
        self: &Arc<Self>,
        store: &Arc<Store>,
        source: Option<String>,
        wait: Duration,
    ) -> Result<Option<Value>> {
        let done = {
            let mut entries = held(&self.entries);
            if !entries.contains_key(&source) && entries.len() >= SOURCES {
                let oldest = entries
                    .iter()
                    .filter(|(key, entry)| key.is_some() && entry.running().is_none())
                    .min_by(|a, b| {
                        let at = |entry: &Entry| entry.latest.as_ref().map_or(0., |c| c.at);
                        at(a.1).total_cmp(&at(b.1))
                    })
                    .map(|(key, _)| key.clone())
                    .ok_or(Error::Unavailable("Too many status counts are running"))?;
                entries.remove(&oldest);
            }
            let entry = entries.entry(source.clone()).or_default();
            let slow = entry.latest.as_ref().filter(|c| c.took >= wait);
            let old = slow.is_some_and(|c| memento_domain::jobs::timestamp() - c.at >= REFRESH_SECONDS);
            let running = match entry.running() {
                None if slow.is_none() || old => {
                    let (ending, done) = watch::channel(());
                    entry.running = Some(done.clone());
                    let (counts, store, source) = (self.clone(), store.clone(), source.clone());
                    std::thread::spawn(move || {
                        let _ending = ending;
                        counts.count(&store, source);
                    });
                    Some(done)
                }
                running => running,
            };
            // A slow count will not finish within the wait; its predecessor answers now.
            running.filter(|_| slow.is_none())
        };
        let mut finished = true;
        if let Some(mut done) = done {
            // `changed` ends with an error once the counting thread is gone.
            finished = tokio::time::timeout(wait, done.changed()).await.is_ok();
        }
        let latest = held(&self.entries).get(&source).and_then(|entry| entry.latest.clone());
        match latest {
            Some(Counted { at, mut counts, .. }) => {
                let age = (memento_domain::jobs::timestamp() - at).max(0.).round();
                counts["counted_at"] = json!(at);
                counts["age_seconds"] = json!(age);
                Ok(Some(counts))
            }
            None if finished => Err(Error::Unavailable("Status counts failed")),
            None => Ok(None),
        }
    }
    fn count(&self, store: &Store, source: Option<String>) {
        let _turn = held(&self.turn);
        let started = Instant::now();
        let mut stages = Vec::new();
        let result = store.read(|tx| {
            stored_counts(
                tx.sql(),
                source.as_deref(),
                memento_domain::jobs::timestamp(),
                &mut stages,
            )
        });
        log("status_count_timing", result.is_ok(), source.is_some(), started, stages);
        if let Ok(counts) = result {
            held(&self.entries).entry(source).or_default().latest = Some(Counted {
                at: memento_domain::jobs::timestamp(),
                took: started.elapsed(),
                counts,
            });
        }
    }
}
/// One stderr line: section names and microseconds only.
pub fn log(
    event: &str,
    ok: bool,
    source_filtered: bool,
    started: Instant,
    stages: Vec<(&'static str, u128)>,
) {
    let stages_us: serde_json::Map<String, Value> =
        stages.into_iter().map(|(k, v)| (k.to_owned(), json!(v as u64))).collect();
    let _ = std::io::Write::write_all(
        &mut std::io::stderr(),
        format!(
            "{}\n",
            json!({
                "event":event,
                "ok":ok,
                "source_filtered":source_filtered,
                "total_us":started.elapsed().as_micros() as u64,
                "stages_us":stages_us
            })
        )
        .as_bytes(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capture(store: &Store, event: &str) {
        store
            .capture(
                serde_json::from_value(json!({
                    "source":"synthetic",
                    "event_id":event,
                    "conversation_id":"thread",
                    "kind":"user",
                    "text":"Status count fixture",
                    "metadata":{}
                }))
                .unwrap(),
            )
            .unwrap();
    }
    fn fixture() -> (tempfile::TempDir, Arc<Store>, Arc<StatusCounts>) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        capture(&store, "one");
        (dir, store, Arc::new(StatusCounts::default()))
    }

    #[tokio::test]
    async fn a_quick_store_is_recounted_for_every_request() {
        let (_dir, store, counts) = fixture();
        let first = counts.get(&store, None, WAIT).await.unwrap().unwrap();
        assert_eq!(first["captured"]["episodes"], 1);
        capture(&store, "two");
        let second = counts.get(&store, None, WAIT).await.unwrap().unwrap();
        assert_eq!(second["captured"]["episodes"], 2);
        let other = counts.get(&store, Some("other".into()), WAIT).await.unwrap().unwrap();
        assert_eq!(other["captured"]["episodes"], 0);
    }

    #[tokio::test]
    async fn a_slow_count_never_holds_the_request_and_serves_its_latest_result() {
        let (_dir, store, counts) = fixture();
        let wait = Duration::from_millis(50);
        let blocked = counts.turn.lock().unwrap();
        // First count still running: absent, not zero; a second request joins it.
        assert!(counts.get(&store, None, wait).await.unwrap().is_none());
        assert!(counts.get(&store, None, wait).await.unwrap().is_none());
        drop(blocked);
        assert_eq!(counts.get(&store, None, WAIT).await.unwrap().unwrap()["captured"]["episodes"], 1);

        // A store whose count takes longer than the wait answers from the last one.
        let set = |at: f64| {
            let mut entries = held(&counts.entries);
            let latest = entries.get_mut(&None).unwrap().latest.as_mut().unwrap();
            (latest.at, latest.took) = (at, WAIT);
        };
        capture(&store, "two");
        let now = memento_domain::jobs::timestamp();
        set(now - 60.);
        let recent = counts.get(&store, None, WAIT).await.unwrap().unwrap();
        assert_eq!(recent["captured"]["episodes"], 1);
        assert_eq!(recent["age_seconds"], 60.);
        assert!(held(&counts.entries)[&None].running().is_none());

        // Past the refresh age the old count still answers at once, and one recount starts.
        set(now - REFRESH_SECONDS);
        let blocked = counts.turn.lock().unwrap();
        let old = counts.get(&store, None, WAIT).await.unwrap().unwrap();
        assert_eq!(old["captured"]["episodes"], 1);
        let mut done = held(&counts.entries)[&None].running().unwrap();
        drop(blocked);
        let _ = done.changed().await;
        assert_eq!(counts.get(&store, None, WAIT).await.unwrap().unwrap()["captured"]["episodes"], 2);
    }

    #[tokio::test]
    async fn remembered_sources_are_bounded_and_keep_the_whole_store_count() {
        let (_dir, store, counts) = fixture();
        counts.get(&store, None, WAIT).await.unwrap();
        for n in 0..SOURCES + 5 {
            counts.get(&store, Some(format!("s{n}")), WAIT).await.unwrap().unwrap();
        }
        let entries = held(&counts.entries);
        assert_eq!(entries.len(), SOURCES);
        assert!(entries.contains_key(&None));
    }
}
