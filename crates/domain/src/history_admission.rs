//! Opt-in admission of older extraction work. Only observations live here.
//! The queue, input checks and conversation cursors remain authoritative.
use super::{EXTRACTION_INPUT, PROGRESS, admissible_through};
use crate::{consolidation, util::*};
use chrono::{DateTime, Utc};
use memento_core::{Error, Result, Store};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::Write,
    sync::Mutex,
    time::{Duration, Instant},
};

const DAY: i64 = 86_400_000;
const PAGE: usize = 128;
const REFRESH: Duration = Duration::from_secs(120);
const MISSED_POLLS: i64 = 30 * 60;

pub(super) struct Gate {
    high: i64,
    low: i64,
    state: Mutex<State>,
    report: Mutex<Value>,
}

#[derive(Default)]
struct State {
    count: Option<(Instant, Option<i64>)>,
    held: bool,
    failures: u32,
    warned: Option<Instant>,
    forgotten: i64,
    chats: HashMap<i64, Chat>,
    turn: u64,
}

#[derive(Default)]
struct Chat {
    scanned: i64,
    observed: i64,
    probed: i64,
    turn: u64,
    // One fixed-size stamp per unfinished input, no text. A hard cutoff could
    // hide a current message behind a long import. Reclassify in memory as
    // time passes and drop each stamp as soon as the cursor advances.
    inputs: VecDeque<Stamp>,
    tail: Option<Stamp>,
}

struct Stamp {
    seq: i64,
    written: Option<i64>,
    captured: Option<i64>,
}

impl Stamp {
    fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Option<Self>> {
        if !row.get::<_, bool>(1)? {
            return Ok(None);
        }
        let stamp = |col: usize| -> rusqlite::Result<_> {
            Ok(row
                .get::<_, Option<f64>>(col)?
                .map(|v| (v * 1000.).round() as i64))
        };
        Ok(Some(Self {
            seq: row.get(0)?,
            written: stamp(2)?,
            captured: stamp(3)?,
        }))
    }

    fn class(&self, now: i64) -> usize {
        match (self.written, self.captured) {
            (Some(w), Some(c)) if w < now - 2 * DAY && c <= now => {
                if c - w <= 2 * DAY {
                    1
                } else {
                    2
                }
            }
            _ => 0,
        }
    }
}

#[derive(Default)]
struct Totals {
    count: usize,
    oldest: i64,
    chats: usize,
}

impl Totals {
    fn json(&self) -> Value {
        json!({"messages":self.count,"conversations":self.chats,"oldest_wait_seconds":self.oldest/1000,
            "waiting_over_24h":self.oldest>=DAY})
    }
}

#[derive(Default)]
pub(super) struct Admission {
    // A cursor or compaction change between the read and the writer waits one turn.
    allowed: HashMap<i64, (i64, i64, usize, i64)>,
}

impl Admission {
    pub(super) fn eligible(&self) -> usize {
        self.allowed.len()
    }

    pub(super) fn order(
        &self,
        groups: &mut Vec<Value>,
        instant: DateTime<Utc>,
        previous: &[i64; 3],
    ) {
        groups.retain_mut(|group| {
            let Some(position) = group["position"].as_i64() else {
                return false;
            };
            let Some(&(cursor, through, class, limit)) = self.allowed.get(&position) else {
                return false;
            };
            if group["cursor"] != cursor || admissible_through(group, instant).ok() != Some(through)
            {
                return false;
            }
            group["admission_class"] = json!(class);
            group["admit_until"] = json!(limit);
            true
        });
        // The input is in rowid order. Rotate within each class after the last
        // admitted chat, even across a restart or a multi-batch import.
        groups.sort_by_key(|g| {
            (
                g["admission_class"].as_u64(),
                g["position"].as_i64().unwrap()
                    <= previous[g["admission_class"].as_u64().unwrap() as usize],
            )
        });
    }
}

impl Gate {
    pub(super) fn new(high: i64, low: i64) -> Result<Self> {
        if low <= 0 || low >= high {
            return Err(Error::Validation(
                "history admission requires 0 < resume < pause",
            ));
        }
        Ok(Self {
            high,
            low,
            state: Mutex::new(State {
                held: true,
                ..State::default()
            }),
            report: Mutex::new(json!({"paused":true,"reason":"unobserved"})),
        })
    }

    pub(super) fn status(&self) -> Value {
        let mut value = self.report.lock().unwrap().clone();
        value["pause_at"] = json!(self.high);
        value["resume_at"] = json!(self.low);
        let age = value["sampled_at"]
            .as_i64()
            .map(|at| Utc::now().timestamp().saturating_sub(at).max(0));
        let stale = value["pending"].is_null() || age.is_none_or(|secs| secs >= MISSED_POLLS);
        value["stale"] = json!(stale);
        if stale {
            value["paused"] = json!(true);
            if value["pending"].is_i64() {
                value["reason"] = json!("stale");
            }
        }
        value
    }

    pub(super) fn observe(&self, store: &Store, at: DateTime<Utc>) -> Result<Admission> {
        let lock = || {
            self.state
                .lock()
                .map_err(|_| Error::Unavailable("history admission unavailable"))
        };
        let mut state = lock()?;
        let mut warning = None;
        let now = Instant::now();
        if state.due(now) {
            // A concurrent poll can still admit current work during the count.
            // Keep the last settled decision for hysteresis in the middle band.
            let prior = state.held;
            state.count = Some((now, None));
            state.held = true;
            drop(state);
            // Count once per interval outside the writer, stopping as soon as
            // the pause threshold is proved. Include deferred and leased work,
            // but not owner-only reviews or parked candidates.
            let count = store.read_until(now + Duration::from_secs(15), |tx| {
                Ok(tx.sql().query_row(&format!("SELECT count(*) FROM (SELECT 1 FROM candidates c
                    WHERE {ACTIVE_CANDIDATE} AND {} AND {} AND NOT EXISTS
                    (SELECT 1 FROM candidate_decisions d WHERE d.candidate_id=c.id AND
                    d.rowid=(SELECT max(x.rowid) FROM candidate_decisions x WHERE x.candidate_id=c.id)
                    AND d.decision='review' AND {}) ORDER BY c.rowid DESC LIMIT ?1)",
                    consolidation::ELIGIBLE,consolidation::UNPARKED,consolidation::AWAITING),
                    params![self.high,rusqlite::types::Null,at.timestamp() as f64], |r| r.get::<_,i64>(0))?)
            });
            state = lock()?;
            state.held = prior;
            if state.record(now, count.ok(), self.high, self.low) {
                warning = Some(state.failures);
            }
        }
        let deadline = Instant::now() + Duration::from_secs(1);
        let result =
            match store.read_until(deadline, |tx| state.scan(tx.sql(), at, self.high, deadline)) {
                Ok((allowed, report)) => {
                    *self.report.lock().unwrap() = report;
                    Ok(allowed)
                }
                Err(Error::Unavailable(memento_core::store::READ_DEADLINE)) => {
                    // Never block an existing job on an incomplete observation.
                    self.report.lock().unwrap()["scan_timed_out"] = json!(true);
                    Ok(Admission::default())
                }
                Err(error) => Err(error),
            };
        drop(state);
        if let Some(failures) = warning {
            let _ = writeln!(
                std::io::stderr(),
                "{}",
                json!({"event":"history_count_unavailable","consecutive_failures":failures})
            );
        }
        result
    }
}

impl State {
    fn due(&self, now: Instant) -> bool {
        let interval =
            (REFRESH * (1 << self.failures.saturating_sub(1).min(3))).min(Duration::from_secs(900));
        self.count
            .is_none_or(|(checked, _)| now.saturating_duration_since(checked) >= interval)
    }
    fn record(&mut self, at: Instant, count: Option<i64>, high: i64, low: i64) -> bool {
        self.held = count.is_none_or(|n| n >= high || (self.held && n > low));
        // Back off on a timeout, too. Current work can keep running.
        self.count = Some((at, count));
        if count.is_some() {
            self.failures = 0;
            self.warned = None;
        } else {
            self.failures = self.failures.saturating_add(1);
            // Leave room for the next 15-minute poll within the hour.
            if self
                .warned
                .is_none_or(|t| at.saturating_duration_since(t) >= Duration::from_secs(1800))
            {
                self.warned = Some(at);
                return true;
            }
        }
        false
    }

    fn scan(
        &mut self,
        db: &Connection,
        at: DateTime<Utc>,
        high: i64,
        deadline: Instant,
    ) -> Result<(Admission, Value)> {
        let forgotten = db.query_row(
            "SELECT coalesce(max(rowid),0) FROM forgotten_sources",
            [],
            |r| r.get(0),
        )?;
        if self.forgotten != forgotten {
            self.chats.clear();
            self.forgotten = forgotten;
        }
        let mut groups = rows(db,&format!("SELECT p.rowid position,p.source,p.conversation_id,
            coalesce(h.live_seq,p.seq) cursor,p.latest_seq,p.latest_at,p.compact_through {PROGRESS}
            WHERE p.latest_seq>p.seq AND p.latest_seq>coalesce(h.live_seq,p.seq) ORDER BY p.latest_seq DESC"),[])?;
        // Fresh chats first, then rotate partially read chats. Never scan a long
        // transcript in one claim. Retain only dates and sequence numbers.
        groups.sort_by_key(|g| {
            let chat = self.chats.get(&g["position"].as_i64().unwrap());
            // A newly appended turn in a known chat gets the same priority as
            // a new chat. Do not let ongoing scans of imports hide it.
            let unchanged = chat.is_some_and(|c| g["latest_seq"] == c.observed);
            (unchanged, if unchanged { chat.unwrap().turn } else { 0 })
        });
        // Update in place. An interrupted SELECT must not discard earlier
        // rows of this page or previously scanned conversations.
        let active: HashSet<_> = groups
            .iter()
            .filter_map(|g| g["position"].as_i64())
            .collect();
        self.chats.retain(|pos, _| active.contains(pos));
        let select = format!(
            "SELECT e.seq,({EXTRACTION_INPUT}),
            unixepoch(e.occurred_at,'subsec'),unixepoch(e.captured_at,'subsec') FROM episodes e
            INDEXED BY episodes_conversation WHERE e.source=? AND e.conversation_id=?
            AND e.seq>? AND e.seq<=? ORDER BY e.seq"
        );
        let mut stmt = db.prepare(&format!("{select} LIMIT {PAGE}"))?;
        let mut tail = db.prepare(&format!("{select} DESC LIMIT 16"))?;
        let mut totals = [Totals::default(), Totals::default(), Totals::default()];
        let mut admission = Admission::default();
        let (mut held, mut mixed, mut incomplete) = (0, 0, 0);
        let now = at.timestamp_millis();
        let mut budget: usize = 1024;
        for group in groups {
            let position = get_i64(&group, "position")?;
            let cursor = get_i64(&group, "cursor")?;
            let latest = get_i64(&group, "latest_seq")?;
            let through = admissible_through(&group, at)?;
            let chat = self.chats.entry(position).or_default();
            chat.scanned = chat.scanned.max(cursor);
            while chat.inputs.front().is_some_and(|stamp| stamp.seq <= cursor) {
                chat.inputs.pop_front();
            }
            if chat.scanned < latest && budget > 0 && Instant::now() < deadline {
                self.turn += 1;
                chat.turn = self.turn;
                chat.observed = latest;
                let source = get_str(&group, "source")?;
                let conversation = get_str(&group, "conversation_id")?;
                let mut rows = stmt.query(params![source, conversation, chat.scanned, latest])?;
                while budget > 0 && Instant::now() < deadline {
                    let Some(row) = rows.next()? else { break };
                    budget -= 1;
                    if let Some(stamp) = Stamp::read(row)? {
                        chat.inputs.push_back(stamp);
                    }
                    chat.scanned = row.get(0)?;
                }
                // The newest eligible message may be followed by hooks. Only
                // look at a bounded suffix. The forward scan covers the gap.
                if through > chat.scanned && chat.probed != through {
                    let mut rows =
                        tail.query(params![source, conversation, chat.scanned, through])?;
                    while budget > 0 && Instant::now() < deadline {
                        let Some(row) = rows.next()? else {
                            chat.probed = through;
                            break;
                        };
                        budget -= 1;
                        if let Some(stamp) = Stamp::read(row)? {
                            if stamp.class(now) == 0 {
                                chat.tail = Some(stamp);
                                chat.probed = through;
                                break;
                            }
                        }
                    }
                }
            }
            let mut seen = [false; 3];
            let mut first = None;
            if chat.tail.as_ref().is_some_and(|t| t.seq <= chat.scanned) {
                chat.tail = None;
            }
            let mut current = None;
            let mut blocked = false;
            for stamp in chat.inputs.iter().chain(&chat.tail) {
                let class = stamp.class(now);
                let total = &mut totals[class];
                total.count += 1;
                total.oldest = total.oldest.max(now - stamp.captured.unwrap_or(now));
                if !seen[class] {
                    total.chats += 1;
                    seen[class] = true;
                }
                if stamp.seq <= through {
                    first.get_or_insert(class);
                    if class == 0 {
                        current = Some(stamp.seq);
                        blocked |= seen[1] || seen[2];
                    }
                }
            }
            if chat.scanned < latest {
                incomplete += 1;
            }
            if through > cursor {
                let class = if current.is_some() {
                    0
                } else {
                    first.unwrap_or(0)
                };
                if blocked {
                    mixed += 1;
                }
                if current.is_some() || chat.scanned >= through || (!self.held && first.is_some()) {
                    if class == 0 || !self.held {
                        // A mixed prefix can pass. An old suffix must wait.
                        let limit = if self.held {
                            current.unwrap_or(through)
                        } else {
                            through
                        };
                        admission
                            .allowed
                            .insert(position, (cursor, through, class, limit));
                    } else {
                        held += 1;
                    }
                }
            }
        }
        let count = self.count.and_then(|(_, n)| n);
        let report = json!({"scan_timed_out":false,"sampled_at":self.count.map(|(t,_)| Utc::now().timestamp()-t.elapsed().as_secs() as i64),
            "paused":self.held,"consecutive_failures":self.failures,
            "reason":if self.failures>0 {"count_failed"} else if count.is_none() {"waiting_for_count"} else if self.held {"backlog"} else {"open"},
            "pending":count,"count_capped":count==Some(high),"current":totals[0].json(),
            "late":totals[1].json(),"history":totals[2].json(),"held_conversations":held,
            "mixed_exempt_conversations":mixed,"incomplete_conversations":incomplete});
        Ok((admission, report))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_by_age_now_then_by_delay_at_capture() {
        let now = 20 * DAY;
        let class = |written, captured| {
            Stamp {
                seq: 1,
                written,
                captured,
            }
            .class(now)
        };
        assert_eq!(class(Some(now - 2 * DAY), Some(now)), 0);
        assert_eq!(class(Some(now - 2 * DAY - 1), Some(now - 1)), 1);
        assert_eq!(class(Some(now - 2 * DAY - 1), Some(now)), 2);
        assert_eq!(class(None, Some(now - 10 * DAY)), 0);
        assert_eq!(class(Some(0), None), 0);
        assert_eq!(class(Some(now + 1), Some(now)), 0);
        assert_eq!(class(Some(0), Some(now + 1)), 0);
    }

    #[test]
    fn hold_on_stale_counts_and_keep_the_last_decision_between_limits() {
        assert!(Gate::new(3, 0).is_err());
        assert!(Gate::new(3, 3).is_err());
        let gate = Gate::new(4, 2).unwrap();
        assert_eq!(gate.status()["stale"], true);
        let mut state = gate.state.lock().unwrap();
        for (count, held) in [
            (Some(3), true),
            (Some(2), false),
            (Some(3), false),
            (Some(4), true),
            (Some(3), true),
            (Some(1), false),
            (None, true),
            (Some(3), true),
        ] {
            state.record(Instant::now(), count, gate.high, gate.low);
            assert_eq!(state.held, held);
        }
    }

    #[test]
    fn failed_counts_back_off_warn_again_and_recover() {
        let mut state = State::default();
        let start = Instant::now();
        assert!(state.record(start, None, 10, 5));
        assert!(!state.due(start + Duration::from_secs(119)));
        assert!(state.due(start + REFRESH));
        assert!(!state.record(start + REFRESH, None, 10, 5));
        assert!(!state.due(start + 2 * REFRESH));
        assert!(state.due(start + 3 * REFRESH));
        assert!(state.record(start + Duration::from_secs(1800), None, 10, 5));
        assert!(state.held);
        assert!(!state.record(start + Duration::from_secs(2100), Some(5), 10, 5));
        assert!(!state.held);
        assert!(state.record(start + Duration::from_secs(2220), None, 10, 5));
        assert_eq!(state.failures, 1);
    }
    #[test]
    fn interrupted_page_resumes_without_skipping_or_double_counting() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data"))?;
        store.write(|tx| {
            tx.sql().execute_batch("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<120)
                INSERT INTO episodes(id,source,event_id,conversation_id,kind,text,occurred_at,metadata,captured_at)
                SELECT 'm'||i,'fixture','m'||i,'chat','user','text','2001-01-01T00:00:00Z','{}','2001-02-01T00:00:00Z' FROM n;
                INSERT INTO processing_progress(source,conversation_id,latest_seq,latest_at,compact_through)
                VALUES('fixture','chat',120,'2001-02-01T00:00:00Z',120);")?;
            Ok(())
        })?;
        let mut state = State::default();
        let deadline = Instant::now() + Duration::from_secs(5);
        let at = Utc::now();
        let first = store.read_until(deadline, |tx| {
            tx.sql().progress_handler(1000, Some(|| true));
            state.scan(tx.sql(), at, 10, deadline)
        });
        assert!(matches!(
            first,
            Err(Error::Unavailable(memento_core::store::READ_DEADLINE))
        ));
        let scanned = state.chats.values().next().unwrap().scanned;
        assert!((1..120).contains(&scanned));
        let (_, report) =
            store.read_until(deadline, |tx| state.scan(tx.sql(), at, 10, deadline))?;
        assert_eq!(report["history"]["messages"], 120);
        assert_eq!(report["incomplete_conversations"], 0);
        Ok(())
    }
    #[test]
    fn ordinary_poll_interval_is_not_a_failure() {
        let gate = Gate::new(10, 5).unwrap();
        assert_eq!(gate.status()["reason"], "unobserved");
        let now = Utc::now().timestamp();
        *gate.report.lock().unwrap() =
            json!({"sampled_at":now-900,"pending":1,"paused":false,"reason":"open"});
        assert_eq!(gate.status()["stale"], false);
        gate.report.lock().unwrap()["sampled_at"] = json!(now - 1900);
        assert_eq!(gate.status()["reason"], "stale");
        *gate.report.lock().unwrap() =
            json!({"sampled_at":now,"pending":null,"paused":true,"reason":"count_failed"});
        assert_eq!(gate.status()["reason"], "count_failed");
    }
}
