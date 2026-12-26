//! Opt-in admission of older extraction work. Only observations live here.
//! The queue, input checks and conversation cursors remain authoritative.
use super::{EXTRACTION_INPUT, PROGRESS, admissible_through};
use crate::util::*;
use chrono::{DateTime, Utc};
use memento_core::{Error, Result, Store};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::Write,
    sync::Mutex,
    time::{Duration, Instant},
};

const DAY: i64 = 86_400_000;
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
}

#[derive(Default)]
struct Chat {
    interrupted: bool,
    cursor: i64,
    latest: i64,
    through: i64,
    first: Option<Edge>,
    last: Option<Edge>,
}

#[derive(Clone, Copy)]
struct Edge {
    seq: i64,
    written: Option<i64>,
    captured: Option<i64>,
}

impl Edge {
    fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            seq: row.get(0)?,
            written: row.get(1)?,
            captured: row.get(2)?,
        })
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
    oldest: i64,
    chats: usize,
}

impl Totals {
    fn json(&self) -> Value {
        json!({"conversations":self.chats,"oldest_wait_seconds":self.oldest/1000,
            "waiting_over_24h":self.oldest>=DAY})
    }
}

#[derive(Default)]
pub(super) struct Admission {
    // (progress row, cursor, compaction or idle boundary) -> (class, end).
    known: HashMap<(i64, i64, i64), (usize, i64)>,
    pub(super) older: Vec<i64>,
    paused: bool,
    totals: [Totals; 3],
    mixed: usize,
    unknown: usize,
}

impl Admission {
    pub(super) fn held(&self) -> usize {
        if self.paused { self.older.len() } else { 0 }
    }

    pub(super) fn order(
        &self,
        groups: &mut Vec<Value>,
        instant: DateTime<Utc>,
        previous: &[i64; 3],
    ) -> Result<()> {
        for g in groups.iter_mut() {
            let position = get_i64(g, "position")?;
            let through = admissible_through(g, instant)?;
            let cursor = get_i64(g, "cursor")?;
            if through <= cursor {
                continue;
            }
            // Missing, interrupted or changed observations get a turn after
            // verified current chats, even while history is paused.
            let known = self.known.get(&(position, cursor, through));
            let (class, limit) = known.copied().unwrap_or((0, through));
            if self.paused && class != 0 {
                continue;
            }
            g["admission_class"] = json!(class);
            g["admit_until"] = json!(limit);
            g["unknown"] = json!(known.is_none());
        }
        groups.retain(|g| !g["admit_until"].is_null());
        groups.sort_by_key(|g| {
            let class = g["admission_class"].as_u64().unwrap() as usize;
            (
                class,
                g["unknown"].as_bool(),
                g["position"].as_i64().unwrap() <= previous[class],
            )
        });
        Ok(())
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
            state.count = Some((now, None));
            drop(state);
            // Count once per interval outside the writer, stopping as soon as
            // the pause threshold is proved.
            let count = store.read_until(now + Duration::from_secs(15), |tx| {
                super::ready_candidates(tx.sql(), self.high)
            });
            state = lock()?;
            if state.record(now, count.ok(), self.high, self.low) {
                warning = Some(state.failures);
            }
        }
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut admission = Admission {
            paused: state.paused(),
            ..Default::default()
        };
        let scan = store.read_until(deadline, |tx| {
            state.lookup(tx.sql(), at, deadline, &mut admission)
        });
        *self.report.lock().unwrap() = state.report(scan, &admission, self.high)?;
        drop(state);
        if let Some(failures) = warning {
            let _ = writeln!(
                std::io::stderr(),
                "{}",
                json!({"event":"history_count_unavailable","consecutive_failures":failures})
            );
        }
        Ok(admission)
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
        // Back off on a timeout, too. Current work can keep running.
        self.count = Some((at, count));
        if let Some(n) = count {
            self.held = n >= high || (self.held && n > low);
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

    fn paused(&self) -> bool {
        self.held || self.count.and_then(|(_, n)| n).is_none()
    }

    fn lookup(
        &mut self,
        db: &Connection,
        at: DateTime<Utc>,
        deadline: Instant,
        admission: &mut Admission,
    ) -> Result<()> {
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
        // Reuse settled decisions before spending the budget on fresh reads.
        // Retry interrupted lookups last, preserving newest-first within each group.
        groups.sort_by_cached_key(|g| {
            let pos = g["position"].as_i64().unwrap();
            match self.chats.get(&pos) {
                Some(c)
                    if g["cursor"] == c.cursor
                        && g["latest_seq"] == c.latest
                        && admissible_through(g, at).ok() == Some(c.through) =>
                {
                    0
                }
                Some(c) if c.interrupted => 2,
                _ => 1,
            }
        });
        admission.unknown = groups.len();
        let mut active = std::collections::HashSet::new();
        let select = format!("SELECT e.seq,CAST(round(unixepoch(e.occurred_at,'subsec')*1000) AS INTEGER),
            CAST(round(unixepoch(e.captured_at,'subsec')*1000) AS INTEGER)
            FROM episodes e INDEXED BY episodes_conversation WHERE e.source=? AND e.conversation_id=?
            AND e.seq>? AND e.seq<=? AND {EXTRACTION_INPUT} ORDER BY e.seq");
        let mut first = db.prepare(&format!("{select} LIMIT 1"))?;
        let mut last = db.prepare(&format!("{select} DESC LIMIT 1"))?;
        let now = at.timestamp_millis();
        for g in groups {
            let pos = get_i64(&g, "position")?;
            let cursor = get_i64(&g, "cursor")?;
            let latest = get_i64(&g, "latest_seq")?;
            let through = admissible_through(&g, at)?;
            if through <= cursor {
                admission.unknown -= 1;
                continue;
            }
            active.insert(pos);
            let chat = self.chats.entry(pos).or_default();
            if Instant::now() >= deadline {
                return Err(Error::Unavailable(memento_core::store::READ_DEADLINE));
            }
            let args = params![
                g["source"].as_str(),
                g["conversation_id"].as_str(),
                cursor,
                through
            ];
            // Publish both ends together. A timeout on either lookup leaves
            // the old keys intact, so the next observation retries it.
            chat.interrupted = true;
            let tail = if (latest, through) != (chat.latest, chat.through) || cursor < chat.cursor {
                last.query_row(args, Edge::read).optional()?
            } else {
                chat.last.filter(|e| e.seq > cursor)
            };
            let head = match chat.first {
                Some(e) if chat.cursor == cursor && e.seq <= through => Some(e),
                _ if tail.is_none() => None,
                _ => first.query_row(args, Edge::read).optional()?,
            };
            *chat = Chat {
                interrupted: false,
                cursor,
                latest,
                through,
                first: head,
                last: tail,
            };
            admission.unknown -= 1;
            let (Some(head), Some(tail)) = (head, tail) else {
                continue;
            };
            let current_tail = tail.class(now) == 0;
            let class = if current_tail { 0 } else { head.class(now) };
            if class != 0 {
                admission.older.push(pos);
            } else if head.class(now) != 0 {
                admission.mixed += 1;
            }
            let total = &mut admission.totals[class];
            total.chats += 1;
            total.oldest = total.oldest.max(now - head.captured.unwrap_or(now));
            let limit = if admission.paused && current_tail {
                tail.seq
            } else {
                through
            };
            admission
                .known
                .insert((pos, cursor, through), (class, limit));
        }
        self.chats.retain(|pos, _| active.contains(pos));
        Ok(())
    }

    fn report(&self, scan: Result<()>, admission: &Admission, high: i64) -> Result<Value> {
        let timed_out = match scan {
            Ok(()) => false,
            Err(Error::Unavailable(memento_core::store::READ_DEADLINE)) => true,
            Err(error) => return Err(error),
        };
        let totals = &admission.totals;
        let count = self.count.and_then(|(_, n)| n);
        Ok(
            json!({"scan_timed_out":timed_out,"sampled_at":self.count.map(|(t,_)| Utc::now().timestamp()-t.elapsed().as_secs() as i64),
            "paused":admission.paused,"consecutive_failures":self.failures,
            "reason":if self.failures>0 {"count_failed"} else if count.is_none() {"waiting_for_count"} else if self.held {"backlog"} else {"open"},
            "pending":count,"count_capped":count==Some(high),"current":totals[0].json(),
            "late":totals[1].json(),"history":totals[2].json(),"held_conversations":admission.held(),
            "mixed_exempt_conversations":admission.mixed,"unknown_conversations":admission.unknown}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_by_age_now_then_by_delay_at_capture() {
        let now = 20 * DAY;
        let class = |written, captured| {
            Edge {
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
            (Some(3), false),
        ] {
            state.record(Instant::now(), count, gate.high, gate.low);
            assert_eq!(state.paused(), held);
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
        assert!(state.paused());
        assert!(!state.record(start + Duration::from_secs(2100), Some(5), 10, 5));
        assert!(!state.held);
        assert!(state.record(start + Duration::from_secs(2220), None, 10, 5));
        assert_eq!(state.failures, 1);
    }
    #[test]
    fn interrupted_lookups_preserve_current_and_admit_unknown() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data"))?;
        store.write(|tx| {
            tx.sql().execute_batch(r#"WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<2000)
                INSERT INTO episodes(id,source,event_id,conversation_id,kind,text,occurred_at,metadata,captured_at)
                SELECT 'm'||i,'fixture','m'||i,'chat','user','text','2001-01-01T00:00:00Z','{"extraction_mode":"skip"}','2001-02-01T00:00:00Z' FROM n;
                INSERT INTO episodes(id,source,event_id,conversation_id,kind,text,occurred_at,metadata,captured_at)
                VALUES('now','fixture','now','current','user','text',datetime('now'),'{}',datetime('now'));
                INSERT INTO processing_progress(source,conversation_id,latest_seq,latest_at,compact_through)
                SELECT source,conversation_id,max(seq),'2001-02-01T00:00:00Z',max(seq) FROM episodes GROUP BY source,conversation_id;"#)?;
            Ok(())
        })?;
        let mut state = State::default();
        let deadline = Instant::now() + Duration::from_secs(5);
        let at = Utc::now();
        let mut allowed = Admission {
            paused: true,
            ..Default::default()
        };
        let scan = store.read_until(deadline, |tx| {
            tx.sql().progress_handler(1000, Some(|| true));
            state.lookup(tx.sql(), at, deadline, &mut allowed)
        });
        let report = state.report(scan, &allowed, 10)?;
        assert_eq!(report["scan_timed_out"], true);
        assert_eq!(report["current"]["conversations"], 1);
        assert_eq!(report["unknown_conversations"], 1);
        let mut groups = store.read(|tx| rows(tx.sql(), "SELECT rowid position,conversation_id,seq cursor,latest_seq,latest_at,compact_through FROM processing_progress ORDER BY latest_seq", []))?;
        allowed.order(&mut groups, at, &[0; 3])?;
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0]["conversation_id"], "current");
        Ok(())
    }
    #[test]
    fn a_slow_skipped_tail_cannot_release_cached_history_or_starve_new_lookups() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data"))?;
        store.write(|tx| {
            tx.sql().execute_batch("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<41)
                INSERT INTO episodes(id,source,event_id,conversation_id,kind,text,occurred_at,metadata,captured_at)
                SELECT 'm'||i,'fixture','m'||i,'chat'||i,'user','old','2001-01-01T00:00:00Z','{}','2001-02-01T00:00:00Z' FROM n;
                INSERT INTO processing_progress(source,conversation_id,latest_seq,latest_at,compact_through)
                SELECT source,conversation_id,seq,captured_at,seq FROM episodes WHERE seq<=40;")?;
            Ok(())
        })?;
        let mut state = State::default();
        let at = Utc::now();
        let observe = |state: &mut State, interrupt: bool| -> Result<Admission> {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut admission = Admission {
                paused: true,
                ..Default::default()
            };
            let scan = store.read_until(deadline, |tx| {
                if interrupt {
                    // Interrupt the long suffix deterministically, independent of disk speed.
                    tx.sql().progress_handler(5000, Some(|| true));
                }
                state.lookup(tx.sql(), at, deadline, &mut admission)
            });
            assert_eq!(
                state.report(scan, &admission, 10)?["scan_timed_out"],
                interrupt
            );
            Ok(admission)
        };
        assert_eq!(observe(&mut state, false)?.held(), 40);
        store.write(|tx| {
            tx.sql().execute_batch(r#"WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<3000)
                INSERT INTO episodes(id,source,event_id,conversation_id,kind,text,occurred_at,metadata,captured_at)
                SELECT 's'||i,'fixture','s'||i,'slow','user','text','2001-01-01T00:00:00Z',
                    CASE WHEN i=1 THEN '{}' ELSE '{"extraction_mode":"skip"}' END,'2001-02-01T00:00:00Z' FROM n;
                INSERT INTO processing_progress(source,conversation_id,latest_seq,latest_at,compact_through)
                SELECT source,conversation_id,max(seq),max(captured_at),max(seq) FROM episodes WHERE conversation_id='slow';"#)?;
            Ok(())
        })?;
        for (held, unknown) in [(40, 1), (41, 2)] {
            if held == 41 {
                // A second slow read interrupts the next pass before it can
                // retry the first. Both must yield to the fresh conversation.
                store.write(|tx| {
                    tx.sql().execute_batch("INSERT INTO episodes(id,source,event_id,conversation_id,kind,text,occurred_at,metadata,captured_at)
                        SELECT 'b'||id,source,'b'||event_id,'second',kind,text,occurred_at,metadata,captured_at FROM episodes WHERE conversation_id='slow';
                        INSERT INTO processing_progress(source,conversation_id,latest_seq,latest_at,compact_through)
                        SELECT source,conversation_id,max(seq),max(captured_at),max(seq) FROM episodes WHERE conversation_id='second';")?;
                    Ok(())
                })?;
                assert_eq!(observe(&mut state, true)?.unknown, 2);
                store.write(|tx| {
                    tx.sql().execute_batch("INSERT INTO processing_progress(source,conversation_id,latest_seq,latest_at,compact_through)
                        SELECT source,conversation_id,seq,captured_at,seq FROM episodes WHERE seq=41;")?;
                    Ok(())
                })?;
            }
            let admission = observe(&mut state, true)?;
            assert_eq!(admission.held(), held);
            assert_eq!(admission.unknown, unknown);
            let mut groups = store.read(|tx| rows(tx.sql(), "SELECT rowid position,conversation_id,seq cursor,latest_seq,latest_at,compact_through FROM processing_progress", []))?;
            admission.order(&mut groups, at, &[0; 3])?;
            assert_eq!(groups.len(), unknown);
            assert_eq!(groups[0]["conversation_id"], "slow");
        }
        assert_eq!(observe(&mut state, false)?.held(), 43);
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
