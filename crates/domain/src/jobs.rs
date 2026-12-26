//! Durable leased work and one-at-a-time background unit completion.
use crate::util::*;
use crate::{Graph, TxGraph, context};
use memento_core::{Error, Result, WriteTxn};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

pub fn timestamp() -> f64 {
    chrono::Utc::now().timestamp_micros() as f64 / 1e6
}
#[derive(Clone)]
pub struct Job {
    pub queue: Queue,
    pub id: String,
    pub kind: String,
    pub payload: Value,
    pub owner: String,
    pub attempts: i64,
}
impl Job {
    /// Checked only between indexing units; current unit retains its lease and
    /// may commit before the handler releases the unfinished job for restart.
    pub fn stopping(&self) -> bool {
        self.queue.shutdown.load(Ordering::Acquire)
    }
    pub fn check(&self) -> Result<()> {
        self.queue.graph.store.read(|tx| self.check_in(tx.sql()))
    }
    pub fn check_in(&self, db: &Connection) -> Result<()> {
        let row = one(
            db,
            "SELECT state,owner,lease_until FROM jobs WHERE id=?",
            [&self.id],
        )?;
        if row.as_ref().is_none_or(|row| {
            row["state"] != "leased"
                || row["owner"] != self.owner
                || row["lease_until"]
                    .as_f64()
                    .is_none_or(|until| until <= timestamp())
        }) {
            return Err(Error::Conflict("Work lease expired or was reassigned"));
        }
        Ok(())
    }
}
#[derive(Clone)]
pub struct Queue {
    pub graph: Graph,
    pub lease_seconds: u64,
    shutdown: Arc<AtomicBool>,
    /// Extraction claims so far, shared by all clones: decides whose turn it is.
    extractions: Arc<AtomicUsize>,
}
/// Every this many extraction claims, the job that has waited longest gets its turn; the
/// others go to the chat with the most recent words.
const LONGEST_WAIT_EVERY: usize = 4;
impl Queue {
    pub fn new(graph: Graph) -> Self {
        Self {
            graph,
            lease_seconds: 180,
            shutdown: Arc::new(AtomicBool::new(false)),
            extractions: Arc::new(AtomicUsize::new(0)),
        }
    }
    /// Signal between-unit cancellation before a lifecycle owner joins other workers.
    /// The current leased unit may still commit, exactly as Worker::close permits.
    pub fn request_stop(&self) {
        self.shutdown.store(true, Ordering::Release);
    }
    pub fn with_lease(graph: Graph, lease_seconds: u64) -> Result<Self> {
        if lease_seconds == 0 {
            return Err(Error::Validation("Lease duration must be positive"));
        }
        Ok(Self {
            graph,
            lease_seconds,
            shutdown: Arc::new(AtomicBool::new(false)),
            extractions: Arc::new(AtomicUsize::new(0)),
        })
    }
    pub fn insert(tx: &WriteTxn, key: &str, kind: &str, payload: &Value) -> Result<String> {
        let serialized = encode_json(payload)?;
        if let Some(prior) = one(
            tx.sql(),
            "SELECT id,kind,payload FROM jobs WHERE job_key=?",
            [key],
        )? {
            if prior["kind"] != kind || prior["payload"] != serialized {
                return Err(Error::Conflict(
                    "Job identifier already has different input",
                ));
            }
            return Ok(get_str(&prior, "id")?.into());
        }
        let job = id();
        tx.sql().execute(
            "INSERT INTO jobs(id,job_key,kind,payload,state,available_at,attempts) VALUES \
                (?,?,?,?,'pending',?,0)",
            params![job, key, kind, serialized, timestamp()],
        )?;
        Ok(job)
    }
    pub fn submit_media(&self, command: &Value) -> Result<Value> {
        let ctx = context(
            get_str(command, "command_id")?.into(),
            get_str(command, "actor")?.into(),
            get_str(command, "why")?.into(),
        );
        let request = json!({"op":"queue_media","input":command});
        self.graph.store.command(&ctx, &request, |tx, _commit| {
            let mut resolved = TxGraph::resolve_evidence(tx, command)?;
            let labels = resolved["scope"]
                .as_array()
                .ok_or(Error::Validation("Invalid scope"))?
                .iter()
                .map(|value| {
                    value
                        .as_str()
                        .map(str::to_owned)
                        .ok_or(Error::Validation("Invalid scope"))
                })
                .collect::<Result<Vec<_>>>()?;
            resolved["scope"] = json!(scope(tx.sql(), "media", &labels)?);
            resolved.as_object_mut().unwrap().remove("source");
            resolved.as_object_mut().unwrap().remove("conversation_id");
            let job = Self::insert(tx, &format!("media/{}", ctx.command_id), "media", &resolved)?;
            TxGraph::evidence(tx, &job, 1, &resolved["evidence"])?;
            Ok(json!({"job_id":job,"status":"accepted","status_url":format!("/jobs/{job}")}))
        })
    }
    pub fn get(&self, job: &str) -> Result<Option<Value>> {
        self.graph.store.read(|tx| {
            let mut row = one(
                tx.sql(),
                "SELECT id,kind,state,attempts,error,result FROM jobs WHERE id=?",
                [job],
            )?;
            if let Some(row) = &mut row {
                if let Some(result) = row["result"].as_str() {
                    row["result"] = decode_json(result)?;
                }
            }
            Ok(row)
        })
    }
    #[cfg(test)]
    pub(crate) fn next_turn(&self, turn: usize) {
        self.extractions.store(turn, Ordering::Relaxed);
    }
    /// The next due job. Extraction jobs pile up when chats arrive faster than one lane reads
    /// them, and automatic recall knows a chat only once it was read: so most turns go to the
    /// words said last, not to the job added first. A job that was already tried waits for the
    /// other turns, in which the longest waiting job is next, so nothing is left behind.
    pub fn claim(&self, kinds: &[String], exclude: &[String]) -> Result<Option<Job>> {
        self.claim_ordered(kinds, exclude, None)
    }
    pub(crate) fn claim_ordered(&self, kinds: &[String], exclude: &[String], older: Option<&[i64]>) -> Result<Option<Job>> {
        if kinds.is_empty() {
            return Ok(None);
        }
        // The position in the job's own class identifies its conversation.
        // A queued prefix gets current priority as soon as that chat does.
        let older = older.filter(|_| kinds == ["extract"]);
        let priority = if older.is_some() {
            "CASE WHEN json_extract(payload,'$.admission_positions[' || json_extract(payload,'$.admission_class') || ']') \
                IN (SELECT value FROM json_each(?4)) THEN json_extract(payload,'$.admission_class') ELSE 0 END,"
        } else { "" };
        let latest = kinds == ["extract"]
            && self.extractions.fetch_add(1, Ordering::Relaxed) % LONGEST_WAIT_EVERY
                != LONGEST_WAIT_EVERY - 1;
        let order = if latest {
            "attempts>0,(SELECT julianday(coalesce(e.occurred_at,e.captured_at)) FROM episodes e WHERE \
                e.id=json_extract(jobs.payload,'$.windows[#-1].episode_id')) DESC,"
        } else {
            ""
        };
        let now = timestamp();
        let owner = id();
        let args = params![encode_json(&json!(kinds))?, now, encode_json(&json!(exclude))?, older.map(serde_json::to_string).transpose()?];
        let row = self.graph.store.write(|tx| {
            let row = one(
                tx.sql(),
                &format!("SELECT * FROM jobs WHERE kind IN (SELECT value FROM json_each(?1)) AND ((state='pending' \
                    AND available_at<=?2) OR (state='leased' AND lease_until<=?2)) AND id NOT IN (SELECT value \
                    FROM json_each(?3)) AND NOT (kind='consolidate' AND EXISTS (SELECT 1 FROM jobs live WHERE \
                    live.kind='consolidate' AND live.state='leased' AND live.lease_until>?2)) ORDER BY \
                    {priority}{order}available_at,id LIMIT 1"),
                if older.is_some() { args } else { &args[..3] },
            )?;
            if let Some(row) = &row {
                tx.sql().execute(
                    "UPDATE jobs SET state='leased',owner=?,lease_until=?,attempts=attempts+1 WHERE id=?",
                    params![owner, now + self.lease_seconds as f64, row["id"].as_str()],
                )?;
            }
            Ok(row)
        })?;
        row.map(|row| {
            Ok(Job {
                queue: self.clone(),
                id: get_str(&row, "id")?.into(),
                kind: get_str(&row, "kind")?.into(),
                payload: decode_json(get_str(&row, "payload")?)?,
                owner,
                attempts: get_i64(&row, "attempts")? + 1,
            })
        })
        .transpose()
    }
    pub fn renew(&self, job: &Job) -> Result<bool> {
        let now = timestamp();
        self.graph.store.write(|tx| {
            Ok(tx.sql().execute(
                "UPDATE jobs SET lease_until=? WHERE id=? AND state='leased' AND owner=? AND lease_until>?",
                params![now + self.lease_seconds as f64, job.id, job.owner, now],
            )? == 1)
        })
    }
    /// Completes the job inside the caller's authority transaction, so its receipt and
    /// completion commit or roll back together. A lost or reassigned lease aborts both.
    pub fn complete_in(tx: &WriteTxn, job: &Job, result: &Value) -> Result<()> {
        let changed = tx.sql().execute(
            "UPDATE jobs SET state='done',result=?,error=NULL,owner=NULL,lease_until=NULL,context=NULL \
                WHERE id=? AND owner=? AND state='leased' AND lease_until>?",
            params![encode_json(result)?, job.id, job.owner, timestamp()],
        )?;
        if changed != 1 {
            return Err(Error::Conflict("Work lease expired or was reassigned"));
        }
        Ok(())
    }
    /// Completes a job whose receipt committed earlier without its completion (older
    /// releases completed separately); a job that is no longer leased is left as it is.
    pub fn complete_receipt(&self, job: &Job, result: &Value) -> Result<()> {
        self.graph.store.write(|tx| {
            tx.sql().execute(
                "UPDATE jobs SET state='done',result=?,error=NULL,owner=NULL,lease_until=NULL,context=NULL \
                    WHERE id=? AND owner=? AND state='leased'",
                params![encode_json(result)?, job.id, job.owner],
            )?;
            Ok(())
        })
    }
    pub fn complete(&self, job: &Job, result: &Value) -> Result<()> {
        self.graph.store.write(|tx| {
            job.check_in(tx.sql())?;
            tx.sql().execute(
                "UPDATE jobs SET state='done',result=?,error=NULL,owner=NULL,lease_until=NULL,context=NULL \
                    WHERE id=? AND owner=?",
                params![encode_json(result)?, job.id, job.owner],
            )?;
            Ok(())
        })
    }
    /// Returns a lease its client never received: no failure, backoff or attempt.
    pub fn unclaim(&self, job: &Job) -> Result<()> {
        self.graph.store.write(|tx| {
            tx.sql().execute("UPDATE jobs SET state='pending',owner=NULL,lease_until=NULL,attempts=max(attempts-1,0) \
                WHERE id=? AND state='leased' AND owner=?", params![job.id, job.owner])?;
            Ok(())
        })
    }
    /// An undelivered lease whose preparation failed: back to pending with its attempt
    /// refunded, the error class kept visible, and its next try persisted `retry_after`
    /// ahead so later passes skip it until then instead of preparing it again. When the
    /// same deterministic class (one a retry cannot fix, see [`deterministic`]) already
    /// failed its previous preparation, the job is held for repair instead: `failed`, the
    /// class kept on it, attempt refunded, payload kept; nothing retries it. Returns `true`
    /// when the job was held.
    pub fn set_aside(&self, job: &Job, category: &str, retry_after: Duration) -> Result<bool> {
        self.graph.store.write(|tx| {
            // SET expressions read the row before the update: `error` is the previous class.
            tx.sql().execute(
                "UPDATE jobs SET state=CASE WHEN ?5 AND error=?1 THEN 'failed' ELSE 'pending' END,owner=NULL,\
                    lease_until=NULL,attempts=max(attempts-1,0),error=?1,available_at=max(available_at,?2) \
                    WHERE id=?3 AND state='leased' AND owner=?4",
                params![
                    category,
                    timestamp() + retry_after.as_secs_f64(),
                    job.id,
                    job.owner,
                    deterministic(category)
                ],
            )?;
            Ok(one(tx.sql(), "SELECT 1 FROM jobs WHERE id=? AND state='failed'", [&job.id])?.is_some())
        })
    }
    pub fn fail(&self, job: &Job, failure: JobFailure) -> Result<()> {
        let delay = failure.retry_after.unwrap_or_else(|| {
            Duration::from_secs(
                (5u64.saturating_mul(1 << ((job.attempts - 1).clamp(0, 10) as u32))).min(3600),
            )
        });
        self.graph.store.write(|tx| {
            let retryable = if failure.category == "CapturedSourceUnavailable"
                && job.kind == "media"
                && job.payload["captured"] == true
            {
                active_captured_source(tx.sql(), get_str(&job.payload, "sha256")?)?
            } else {
                failure.retryable
            };
            tx.sql().execute(
                "UPDATE jobs SET state=?,available_at=?,error=?,owner=NULL,lease_until=NULL WHERE id=? AND \
                    state='leased' AND owner=?",
                params![
                    if retryable { "pending" } else { "failed" },
                    timestamp() + delay.as_secs_f64(),
                    failure.category,
                    job.id,
                    job.owner
                ],
            )?;
            Ok(())
        })
    }
}
/// One bounded batch from `from`: drop leased inputs that completed jobs kept
/// before completion cleared them. Nothing reads a done job's context; results stay.
/// Returns the scanned count and the next rowid cursor, `None` once the pass is done.
pub fn clear_done_contexts(store: &memento_core::Store, from: i64) -> Result<(i64, Option<i64>)> {
    const BATCH: i64 = 256;
    let (scanned, last, stale) = store.read(|tx| {
        Ok(tx.sql().query_row(
            "SELECT count(*),max(rowid),coalesce(sum(state='done' AND context IS NOT NULL),0) FROM \
            (SELECT rowid,state,context FROM jobs WHERE rowid>=?1 ORDER BY rowid LIMIT ?2)",
            params![from, BATCH],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<i64>>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            },
        )?)
    })?;
    let Some(last) = last else {
        return Ok((0, None));
    };
    if stale > 0 {
        store.write(|tx| {
            tx.sql().execute("UPDATE jobs SET context=NULL WHERE rowid BETWEEN ?1 AND ?2 AND state='done' AND context IS \
                NOT NULL", params![from, last])?;
            Ok(())
        })?;
    }
    let next = if scanned < BATCH {
        None
    } else {
        last.checked_add(1)
    };
    Ok((scanned, next))
}
pub fn active_captured_source(db: &Connection, sha: &str) -> Result<bool> {
    Ok(one(db, "SELECT 1 FROM captured_media_refs r JOIN episodes e ON e.id=r.episode_id WHERE r.sha256=? \
        AND NOT EXISTS (SELECT 1 FROM forgotten_sources f WHERE f.source=e.source AND \
        f.event_id=e.event_id) AND NOT EXISTS (SELECT 1 FROM media_files m JOIN forgotten_targets f \
        ON f.target=m.node_id WHERE m.sha256=r.sha256) LIMIT 1", [sha])?.is_some())
}

pub fn error_category(error: &Error) -> &'static str {
    match error {
        Error::Validation(_) => "ValueError",
        Error::Conflict(_) => "ConflictError",
        Error::Io(error) if error.kind() == std::io::ErrorKind::NotFound => "FileNotFoundError",
        Error::Io(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            "PermissionError"
        }
        Error::Io(_) => "OSError",
        _ => "RuntimeError",
    }
}

#[derive(Clone, Debug)]
pub struct JobFailure {
    pub category: &'static str,
    pub retryable: bool,
    pub retry_after: Option<Duration>,
}
/// Error classes a retry of the same input cannot fix (validation, conflict): the job
/// handler failure is terminal and a repeated preparation failure is held for repair.
/// Every other class (I/O, runtime) is transient and keeps its timed retry.
pub fn deterministic(category: &str) -> bool {
    matches!(category, "ValueError" | "ConflictError")
}
impl From<Error> for JobFailure {
    fn from(error: Error) -> Self {
        let category = error_category(&error);
        Self {
            category,
            retryable: !deterministic(category),
            retry_after: None,
        }
    }
}
pub type Handler = Arc<dyn Fn(&Job) -> std::result::Result<Value, JobFailure> + Send + Sync>;
pub type Maintenance = Arc<dyn Fn() -> Result<bool> + Send + Sync>;
pub struct Worker {
    queue: Queue,
    handlers: HashMap<String, Handler>,
    maintenance: Option<Maintenance>,
    stop: Arc<AtomicBool>,
    wake: Arc<(Mutex<()>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}
impl Worker {
    pub fn new(
        queue: Queue,
        handlers: HashMap<String, Handler>,
        maintenance: Option<Maintenance>,
    ) -> Self {
        let stop = Arc::clone(&queue.shutdown);
        Self {
            queue,
            handlers,
            maintenance,
            stop,
            wake: Arc::new((Mutex::new(()), Condvar::new())),
            thread: None,
        }
    }
    pub fn run_once(&self) -> Result<bool> {
        run_once(&self.queue, &self.handlers, self.maintenance.as_ref())
    }
    pub fn start(&mut self) -> Result<()> {
        if self.thread.is_some() {
            return Err(Error::Conflict("Job worker already started"));
        }
        let queue = self.queue.clone();
        let handlers = self.handlers.clone();
        let maintenance = self.maintenance.clone();
        let stop = Arc::clone(&self.stop);
        let wake = Arc::clone(&self.wake);
        self.thread = Some(thread::Builder::new().name("memento-jobs".into()).spawn(
            move || {
                // Background work (indexing, media, compression) yields to
                // interactive work. Per-thread niceness on Linux.
                // SAFETY: changes only this thread's niceness.
                unsafe {
                    libc::setpriority(libc::PRIO_PROCESS, 0, 10);
                }
                while !stop.load(Ordering::Acquire) {
                    let worked = match run_once(&queue, &handlers, maintenance.as_ref()) {
                        Ok(worked) => worked,
                        Err(error) => {
                            eprintln!("Job dispatch failed ({})", error_category(&error));
                            false
                        }
                    };
                    if !worked {
                        let (lock, cond) = &*wake;
                        if let Ok(guard) = lock.lock() {
                            let _ = cond.wait_timeout_while(guard, Duration::from_secs(1), |_| {
                                !stop.load(Ordering::Acquire)
                            });
                        }
                    }
                }
            },
        )?);
        Ok(())
    }
    /// The dispatch thread ended without close(): a panic escaped a callback outside job containment.
    pub fn stopped(&self) -> bool {
        !self.stop.load(Ordering::Acquire)
            && self.thread.as_ref().is_some_and(JoinHandle::is_finished)
    }
    pub fn close(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.wake.1.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.close();
    }
}
fn run_once(
    queue: &Queue,
    handlers: &HashMap<String, Handler>,
    maintenance: Option<&Maintenance>,
) -> Result<bool> {
    let maintained = if let Some(callback) = maintenance {
        match callback() {
            Ok(maintained) => maintained,
            Err(error) => {
                eprintln!(
                    "Background maintenance failed ({}); data retained",
                    error_category(&error)
                );
                false
            }
        }
    } else {
        false
    };
    let kinds = handlers.keys().cloned().collect::<Vec<_>>();
    let Some(job) = queue.claim(&kinds, &[])? else {
        return Ok(maintained);
    };
    let finished = Arc::new((Mutex::new(false), Condvar::new()));
    let pulse_finished = Arc::clone(&finished);
    let pulse_queue = queue.clone();
    let pulse_job = job.clone();
    let pulse = thread::Builder::new()
        .name("memento-lease".into())
        .spawn(move || {
            let (lock, cond) = &*pulse_finished;
            loop {
                let Ok(guard) = lock.lock() else {
                    break;
                };
                let Ok((done, _)) = cond.wait_timeout_while(
                    guard,
                    Duration::from_secs_f64(pulse_queue.lease_seconds as f64 / 3.0),
                    |done| !*done,
                ) else {
                    break;
                };
                if *done {
                    break;
                }
                drop(done);
                match pulse_queue.renew(&pulse_job) {
                    Ok(true) => (),
                    Ok(false) => break,
                    Err(error) => {
                        eprintln!("Lease renewal failed ({})", error_category(&error));
                        break;
                    }
                }
            }
        })?;
    let result =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handlers[&job.kind](&job)))
            .unwrap_or_else(|_| {
                Err(JobFailure {
                    category: "RuntimeError",
                    retryable: true,
                    retry_after: None,
                })
            });
    let completed = match result {
        Ok(result) => match queue.complete(&job, &result) {
            Err(Error::Conflict(_)) => Ok(()),
            other => other,
        },
        Err(error) => queue.fail(&job, error),
    };
    if let Ok(mut done) = finished.0.lock() {
        *done = true;
    }
    finished.1.notify_all();
    let _ = pulse.join();
    completed?;
    Ok(true)
}

#[cfg(test)]
mod context_tests {
    use super::*;
    #[test]
    fn cleanup_drops_only_done_job_contexts_and_keeps_results() {
        let dir = tempfile::tempdir().unwrap();
        let store = memento_core::Store::open(dir.path().join("data")).unwrap();
        store
            .write(|tx| {
                for (id, state) in [
                    ("done", "done"),
                    ("failed", "failed"),
                    ("pending", "pending"),
                    ("leased", "leased"),
                ] {
                    tx.sql().execute("INSERT INTO jobs(id,job_key,kind,payload,state,available_at,attempts,result,context) \
                        VALUES(?1,?1,'consolidate','{}',?2,0,0,'{\"kept\":true}','{\"input\":true}')", params![id, state])?;
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(clear_done_contexts(&store, i64::MIN).unwrap(), (4, None));
        store
            .read(|tx| {
                let mut query = tx
                    .sql()
                    .prepare("SELECT id FROM jobs WHERE context IS NOT NULL ORDER BY id")?;
                let kept = query
                    .query_map([], |r| r.get::<_, String>(0))?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                // Retries still need their previous rejection; live leases their packet.
                assert_eq!(kept, ["failed", "leased", "pending"]);
                assert_eq!(
                    tx.sql()
                        .query_row("SELECT result FROM jobs WHERE id='done'", [], |r| r
                            .get::<_, String>(0))?,
                    "{\"kept\":true}"
                );
                Ok(())
            })
            .unwrap();
        assert_eq!(clear_done_contexts(&store, i64::MAX).unwrap(), (0, None));
    }
}
