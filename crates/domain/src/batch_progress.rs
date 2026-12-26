//! In-memory observations only. A poll or lease is never proof of progress.
use crate::{jobs::Job, processing::night_window};
use chrono::{DateTime, Timelike, Utc};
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
    fn open(&self, at: DateTime<Utc>) -> bool {
        let Some((zone, start, end)) = self.window else {
            return true;
        };
        let local = at.with_timezone(&zone);
        let minute = local.hour() * 60 + local.minute();
        (minute + 1440 - start) % 1440 < (end + 1440 - start) % 1440
    }

    fn waiting(&self, now: Instant, at: DateTime<Utc>) -> Option<u64> {
        if !self.open(at)
            || self
                .retry
                .is_some_and(|retry| retry > at.timestamp_micros() as f64 / 1e6)
        {
            return None;
        }
        let elapsed = now.saturating_duration_since(self.since?).as_secs();
        let Some((zone, start, end)) = self.window else {
            return Some(elapsed / 3600);
        };
        // Window endpoints have minute precision. Count real elapsed time,
        // including both repeated wall-clock minutes on a fall-back day.
        let mut cursor = at - chrono::Duration::seconds(elapsed as i64);
        let mut seconds = 0;
        let day = chrono::Duration::days(1);
        while cursor < at {
            if at - cursor >= day
                && cursor.with_timezone(&zone).offset()
                    == (cursor + day).with_timezone(&zone).offset()
            {
                seconds += i64::from((end + 1440 - start) % 1440) * 60;
                cursor += day;
            } else {
                let next =
                    at.min(cursor + chrono::Duration::seconds(60 - i64::from(cursor.second())));
                if self.open(cursor) {
                    seconds += (next - cursor).num_seconds();
                }
                cursor = next;
            }
        }
        Some(seconds as u64 / 3600)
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

    pub(crate) fn claimed(&self, work: &[Value], available: bool, window: Option<(Tz, u32, u32)>) {
        let lease = work
            .iter()
            .find(|w| w["kind"] == "consolidate")
            .and_then(|w| w["owner"].as_str());
        if let Ok(mut state) = self.0.lock() {
            // Legacy runners claim directly without a pool request.
            if window.is_some() {
                state.window = window;
            }
            if !available && lease.is_none() {
                return;
            }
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

    pub fn window_open(&self) -> bool {
        self.0.lock().is_ok_and(|state| state.open(Utc::now()))
    }

    // No due work, closed window and pending job backoff all suppress the batch notice.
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
        progress.claimed(
            &[json!({"kind":"consolidate","owner":"lease"})],
            false,
            None,
        );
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
        // A queued job remains unfinished across its short retry delay.
        state.observe(
            0,
            Some(day.timestamp() as f64),
            later - Duration::from_secs(30),
        );
        assert_eq!(
            state.waiting(later, day - chrono::Duration::seconds(1)),
            None
        );
        assert_eq!(state.waiting(later, day), Some(4));
        // A deferred candidate without a queued job starts no clock.
        state.observe(0, None, later);
        assert_eq!(
            state.waiting(later + Duration::from_secs(8 * 3600), day),
            None
        );
        let due = later + Duration::from_secs(8 * 3600);
        state.observe(1, None, due);
        assert_eq!(state.waiting(due, day), Some(0));
    }

    #[test]
    fn open_time_accumulates_across_midnight_and_clock_changes() {
        let now = Instant::now();
        let mut state = State::default();
        state.observe(1, None, now);
        let waited = |state: &State, hours: u64, at: &str| {
            state.waiting(now + Duration::from_secs(hours * 3600), at.parse().unwrap())
        };
        state.window = Some((chrono_tz::UTC, 0, 1439));
        // Three closed minutes in 62 elapsed hours.
        assert_eq!(waited(&state, 62, "2026-01-04T02:00:00Z"), Some(61));
        state.window = Some((chrono_tz::UTC, 22 * 60, 6 * 60));
        assert_eq!(waited(&state, 27, "2026-01-04T04:00:00Z"), Some(11));
        state.window = Some((chrono_tz::America::New_York, 0, 4 * 60));
        assert_eq!(waited(&state, 6, "2026-03-08T07:30:00Z"), Some(2));
        assert_eq!(waited(&state, 6, "2026-11-01T08:30:00Z"), Some(4));
    }
}
