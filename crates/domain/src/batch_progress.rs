//! In-memory observations only. A poll or lease is never proof of progress.
use crate::{jobs::Job, processing::night_window};
use chrono::{DateTime, TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use serde_json::{Value, json};
use std::{io::Write, sync::Mutex, time::Instant};

#[derive(Default)]
pub struct Progress(Mutex<State>);

#[derive(Default)]
struct State {
    window: Option<(Tz, u32, u32)>,
    since: Option<Instant>,
    retry: Option<f64>,
    ready: u64,
    // The queue grants at most one live consolidation lease.
    claim: Option<(String, Instant)>,
}

impl State {
    fn waiting(&self, now: Instant, at: DateTime<Utc>) -> Option<u64> {
        if self
            .retry
            .is_some_and(|retry| retry > at.timestamp_micros() as f64 / 1e6)
        {
            return None;
        }
        let elapsed = self
            .since
            .map_or(0, |start| now.saturating_duration_since(start).as_secs());
        let Some((zone, start, end)) = self.window else {
            return Some(elapsed / 3600);
        };
        // Never charge the preceding closed hours when a window reopens,
        // even if no poll arrived while it was closed.
        let local = at.with_timezone(&zone);
        let minute = local.hour() * 60 + local.minute();
        let since_open = (minute + 1440 - start) % 1440;
        if since_open >= (end + 1440 - start) % 1440 {
            return None;
        }
        let date = local.date_naive() - chrono::Duration::days(i64::from(minute < start));
        let opening = date.and_hms_opt(start / 60, start % 60, 0)?;
        let open_secs = zone
            .from_local_datetime(&opening)
            .earliest()
            .map_or(u64::from(since_open) * 60, |start| {
                (at - start.to_utc()).num_seconds().max(0) as u64
            });
        Some(elapsed.min(open_secs) / 3600)
    }

    fn observe(&mut self, ready: u64, retry: Option<f64>, now: Instant) {
        self.ready = ready;
        self.retry = retry;
        self.since = (ready > 0 || retry.is_some()).then(|| self.since.unwrap_or(now));
    }

    fn batch(&mut self, owner: &str, result: &Value, now: Instant) -> Value {
        let taken = result["candidate_count"].as_u64().unwrap_or_default();
        let mut decided = 0;
        let mut review = 0;
        for item in result["results"]
            .as_object()
            .into_iter()
            .flat_map(|m| m.values())
        {
            match item["decision"].as_str() {
                Some("promote" | "reject") => decided += 1,
                Some("review") => review += 1,
                _ => (),
            }
        }
        let duration = self
            .claim
            .as_ref()
            .filter(|(lease, _)| lease == owner)
            .map(|(_, start)| now.saturating_duration_since(*start).as_millis() as u64);
        if duration.is_some() {
            self.claim = None;
        }
        self.ready = self.ready.saturating_sub(taken);
        self.since = (self.ready > 0 || self.claim.is_some()).then_some(now);
        self.retry = None;
        json!({"event":"consolidation_batch","taken":taken,"decided":decided,
            "deferred":taken.saturating_sub(decided+review),"review":review,"duration_ms":duration})
    }
}

impl Progress {
    pub fn schedule(&self, header: &str) {
        let mut fields = header.split_whitespace();
        if let (Some(zone), Some(start), Some(end), None) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        {
            if let (Ok(zone), Ok((start, end)), Ok(mut state)) = (
                zone.parse(),
                night_window(Some(start), Some(end)),
                self.0.lock(),
            ) {
                state.window = Some((zone, start, end));
            }
        }
    }

    pub(crate) fn poll(&self, ready: u64, retry: Option<f64>) {
        if let Ok(mut state) = self.0.lock() {
            state.observe(ready, retry, Instant::now());
        }
    }

    pub(crate) fn claimed(&self, work: &[Value], available: bool) {
        let lease = work
            .iter()
            .find(|w| w["kind"] == "consolidate")
            .and_then(|w| w["owner"].as_str());
        if !available && lease.is_none() {
            return;
        }
        if let Ok(mut state) = self.0.lock() {
            let now = Instant::now();
            state.since.get_or_insert(now);
            state.retry = None;
            if let Some(owner) = lease {
                state.claim = Some((owner.to_owned(), now));
            }
        }
    }

    pub(crate) fn released(&self, owner: &str, retry: f64) {
        if let Ok(mut state) = self.0.lock() {
            if state
                .claim
                .as_ref()
                .is_some_and(|(lease, _)| lease == owner)
            {
                state.claim = None;
                state.retry = Some(retry);
            }
        }
    }

    pub(crate) fn finished(&self, job: &Job, result: &Value) {
        if let Ok(mut state) = self.0.lock() {
            let line = state.batch(&job.owner, result, Instant::now());
            drop(state);
            let _ = writeln!(std::io::stderr(), "{}", line);
        }
    }

    // None suppresses notices for a closed window or a delayed retry.
    pub fn waiting_hours(&self, now: Instant) -> Option<u64> {
        self.0.lock().ok()?.waiting(now, Utc::now())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn only_commits_restart_wait_and_logs_have_no_contents() {
        let start = Instant::now();
        let hour = Duration::from_secs(3600);
        let progress = Progress::default();
        progress.0.lock().unwrap().observe(5, None, start);
        progress.poll(5, None);
        progress.claimed(&[json!({"kind":"consolidate","owner":"lease"})], false);
        assert_eq!(
            progress.waiting_hours(start + hour - Duration::from_secs(1)),
            Some(0)
        );
        assert_eq!(progress.waiting_hours(start + hour), Some(1));
        assert_eq!(progress.waiting_hours(start + 3 * hour), Some(3));
        let result = json!({"candidate_count":4, "results":{
            "a":{"decision":"promote","text":"private"},"b":{"decision":"reject"},
            "c":{"decision":"defer"},"d":{"decision":"review"}}});
        let mut state = progress.0.lock().unwrap();
        let at = state.claim.as_ref().unwrap().1 + Duration::from_millis(7123);
        let line = state.batch("lease", &result, at);
        assert_eq!(
            line,
            json!({"event":"consolidation_batch","taken":4,"decided":2,
            "deferred":1,"review":1,"duration_ms":7123})
        );
        assert_eq!(state.since, Some(at));
        assert!(state.batch("unknown", &result, at)["duration_ms"].is_null());
        assert!(state.since.is_none());
    }

    #[test]
    fn window_and_retry_suppress_only_until_due() {
        let progress = Progress::default();
        let at = |s: &str| s.parse::<DateTime<Utc>>().unwrap();
        let day = at("2026-01-01T12:00:00Z");
        let now = Instant::now();
        let later = now + Duration::from_secs(4 * 3600);
        progress.0.lock().unwrap().observe(2, None, now);
        assert_eq!(progress.0.lock().unwrap().waiting(later, day), Some(4));
        progress.schedule("Asia/Tokyo 23:00 02:00");
        progress.schedule("invalid");
        let mut state = progress.0.lock().unwrap();
        assert_eq!(state.waiting(later, day), None);
        assert_eq!(state.waiting(later, at("2026-01-01T14:00:00Z")), Some(0));
        assert_eq!(state.waiting(later, at("2026-01-01T16:59:59Z")), Some(2));
        assert_eq!(state.waiting(later, at("2026-01-01T17:00:00Z")), None);
        state.window = None;
        state.observe(0, Some(day.timestamp() as f64), Instant::now());
        assert_eq!(
            state.waiting(later, day - chrono::Duration::seconds(1)),
            None
        );
        assert_eq!(state.waiting(later, day), Some(4));
        state.observe(0, None, Instant::now());
        assert!(state.since.is_none());
    }
}
