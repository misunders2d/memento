//! Opt-in admission of older extraction work. Only observations live here.
//! The queue, input checks and conversation cursors remain authoritative.
use super::{EXTRACTION_INPUT, PROGRESS, admissible_through};
use crate::{consolidation, util::*};
use chrono::{DateTime, Utc};
use memento_core::{Error, Result, Store};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    sync::Mutex,
    time::{Duration, Instant},
};

const DAY: i64 = 86_400_000;
const PAGE: usize = 128;
const REFRESH: Duration = Duration::from_secs(120);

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
    forgotten: i64,
    chats: HashMap<i64, Chat>,
    turn: u64,
}

#[derive(Default)]
struct Chat {
    scanned: i64,
    turn: u64,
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

    pub(super) fn order(&self, groups: &mut Vec<Value>, instant: DateTime<Utc>, previous: i64) {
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
                g["position"].as_i64().unwrap() <= previous,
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
        let stale =
            value["pending"].is_null() || age.is_none_or(|secs| secs >= REFRESH.as_secs() as i64);
        value["stale"] = json!(stale);
        if stale {
            value["paused"] = json!(true);
            value["reason"] = json!("waiting_for_count");
        }
        value
    }

    pub(super) fn observe(&self, store: &Store, at: DateTime<Utc>) -> Result<Admission> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| Error::Unavailable("history admission unavailable"))?;
        let now = Instant::now();
        if state
            .count
            .is_none_or(|(checked, _)| checked.elapsed() >= REFRESH)
        {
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
            state.record(now, count.ok(), self.high, self.low);
        }
        let (allowed, report) = store.read(|tx| state.scan(tx.sql(), at, self.high))?;
        *self.report.lock().unwrap() = report;
        Ok(allowed)
    }
}

impl State {
    fn record(&mut self, at: Instant, count: Option<i64>, high: i64, low: i64) {
        self.held = count.is_none_or(|n| n >= high || (self.held && n > low));
        // Back off on a timeout, too. Current work can keep running.
        self.count = Some((at, count));
    }

    fn scan(
        &mut self,
        db: &Connection,
        at: DateTime<Utc>,
        high: i64,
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
            self.chats
                .get(&g["position"].as_i64().unwrap())
                .map_or(0, |c| c.turn)
        });
        let mut previous = std::mem::take(&mut self.chats);
        let mut stmt = db.prepare(&format!(
            "SELECT e.seq,({EXTRACTION_INPUT}),
            unixepoch(e.occurred_at,'subsec'),unixepoch(e.captured_at,'subsec') FROM episodes e
            INDEXED BY episodes_conversation WHERE e.source=? AND e.conversation_id=?
            AND e.seq>? AND e.seq<=? ORDER BY e.seq LIMIT {PAGE}"
        ))?;
        let mut totals = [Totals::default(), Totals::default(), Totals::default()];
        let mut admission = Admission::default();
        let (mut held, mut mixed, mut incomplete) = (0, 0, 0);
        let now = at.timestamp_millis();
        let mut budget: usize = 1024;
        let deadline = Instant::now() + Duration::from_secs(1);
        for group in groups {
            let position = get_i64(&group, "position")?;
            let cursor = get_i64(&group, "cursor")?;
            let latest = get_i64(&group, "latest_seq")?;
            let through = admissible_through(&group, at)?;
            let mut chat = previous.remove(&position).unwrap_or_default();
            chat.scanned = chat.scanned.max(cursor);
            while chat.inputs.front().is_some_and(|stamp| stamp.seq <= cursor) {
                chat.inputs.pop_front();
            }
            if chat.scanned < latest && budget > 0 && Instant::now() < deadline {
                self.turn += 1;
                chat.turn = self.turn;
                let mut rows = stmt.query(params![
                    get_str(&group, "source")?,
                    get_str(&group, "conversation_id")?,
                    chat.scanned,
                    latest
                ])?;
                let mut read = 0;
                while let Some(row) = rows.next()? {
                    read += 1;
                    chat.scanned = row.get(0)?;
                    if let Some(stamp) = Stamp::read(row)? {
                        chat.inputs.push_back(stamp);
                    }
                }
                drop(rows);
                if read < PAGE {
                    chat.scanned = latest;
                }
                // Notice a new message at the end of a large import immediately.
                // Never move the extraction cursor to it. The prefix must finish first.
                if through > chat.scanned && chat.tail.as_ref().is_none_or(|t| t.seq != through) {
                    let mut tail = stmt.query(params![
                        get_str(&group, "source")?,
                        get_str(&group, "conversation_id")?,
                        through - 1,
                        through
                    ])?;
                    chat.tail = tail.next()?.map(Stamp::read).transpose()?.flatten();
                    read += 1;
                }
                budget = budget.saturating_sub(read);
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
            self.chats.insert(position, chat);
        }
        let count = self.count.and_then(|(_, n)| n);
        let report = json!({"sampled_at":self.count.map(|(t,_)| Utc::now().timestamp()-t.elapsed().as_secs() as i64),
            "paused":self.held,"reason":if count.is_none() {"waiting_for_count"} else if self.held {"backlog"} else {"open"},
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
}
