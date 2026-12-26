use crate::{
    CommandContext, DirtyEvent, Error, EventFence, FORMAT_VERSION, Result, SourceCut, Tier,
    VectorWrite, canonical_json, now_utc, raw,
};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Params, Transaction, TransactionBehavior, params,
};
use serde_json::{Value, json};
use std::{
    cell::Cell,
    collections::BTreeSet,
    fs::{File, OpenOptions},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use uuid::Uuid;
/// A deadline-bounded read was interrupted inside SQLite.
pub const READ_DEADLINE: &str = "Read deadline expired";
thread_local! {
    // Where this thread's read lock waits stop (`None`: only the 2 s cap), and when the
    // current wait began. Reads run synchronously on their caller's thread.
    static WAIT_DEADLINE: Cell<Option<std::time::Instant>> = const { Cell::new(None) };
    static WAIT_STARTED: Cell<Option<std::time::Instant>> = const { Cell::new(None) };
}
/// Sets the deadline this thread's read lock waits stop at; returns the previous one so a
/// narrower phase (e.g. recall's additive phase) can restore it.
pub fn wait_deadline(deadline: Option<std::time::Instant>) -> Option<std::time::Instant> {
    WAIT_DEADLINE.with(|d| d.replace(deadline))
}
/// SQLite busy handler: each wait lasts at most 2 s and ends at the time left on the
/// thread's wait deadline at that moment; short sleeps in between.
fn busy_wait(count: i32) -> bool {
    let now = std::time::Instant::now();
    if count == 0 {
        WAIT_STARTED.with(|s| s.set(Some(now)));
    }
    let started = WAIT_STARTED.with(Cell::get).unwrap_or(now);
    let mut end = started + std::time::Duration::from_secs(2);
    if let Some(deadline) = WAIT_DEADLINE.with(Cell::get) {
        end = end.min(deadline);
    }
    if now >= end {
        return false;
    }
    let step = std::time::Duration::from_millis(1 << count.clamp(0, 4));
    std::thread::sleep(step.min(end - now));
    true
}
fn nonce() -> String {
    Uuid::new_v4().simple().to_string()
}
fn header(db: &Connection) -> Result<i64> {
    Ok(db.query_row("PRAGMA user_version", [], |r| r.get(0))?)
}
fn acceptable(db: &Connection) -> Result<bool> {
    let version = header(db)?;
    if version == FORMAT_VERSION {
        return Ok(false);
    }
    if version != 0 {
        return Err(Error::UnsupportedHeader(version));
    }
    if db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%')",
        [],
        |r| r.get::<_, bool>(0),
    )? {
        return Err(Error::Validation(
            "Refusing to initialize an unversioned, nonempty database",
        ));
    }
    Ok(true)
}
/// Whether `recall_population.sql`'s table and trigger exist and the trigger has counted
/// exactly the node versions present.
fn recall_population_ready(db: &Connection) -> Result<bool> {
    let present: bool = db.query_row(
        "SELECT (SELECT count(*) FROM sqlite_schema WHERE type='table' AND name='recall_population_v1')=1 \
         AND (SELECT count(*) FROM sqlite_schema WHERE type='trigger' AND name='recall_population_v1' \
         AND tbl_name='node_versions')=1",
        [],
        |r| r.get(0),
    )?;
    if !present {
        return Ok(false);
    }
    Ok(db.query_row(
        "SELECT coalesce((SELECT active FROM recall_population_v1 WHERE kind=2 AND scope=''),-1)=\
         (SELECT count(*) FROM node_versions) AND EXISTS(SELECT 1 FROM recall_population_v1 WHERE kind=0 AND scope='')",
        [],
        |r| r.get(0),
    )?)
}
const READER_POOL_MAX: usize = 8;

fn reader_cache_kb() -> i64 {
    std::env::var("MEMENTO_SQLITE_CACHE_KB")
        .ok()
        .and_then(|s| s.parse::<i64>().ok())
        .map(|kb| kb.clamp(2_048, 524_288))
        .unwrap_or(32_768)
}

fn reader_mmap_bytes() -> i64 {
    std::env::var("MEMENTO_SQLITE_MMAP_MB")
        .ok()
        .and_then(|s| s.parse::<i64>().ok())
        .map(|mb| mb.clamp(0, 4_096) * 1024 * 1024)
        .unwrap_or(256 * 1024 * 1024)
}

// Upper bound on captures with a node but no reference to an existing episode.
// Count once under the exclusive store lease. Episode IDs are immutable.
// The connection-local triggers only widen the bound, including on rollback.
// Forgetting is checked separately on each pinned reader snapshot.
fn media_exceptions(db: &Connection) -> Result<Arc<std::sync::atomic::AtomicI64>> {
    use std::sync::atomic::{AtomicI64, Ordering};
    let missing_ref = |row: &str| format!(
        "{row}.node_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM captured_media_refs r \
         WHERE r.sha256={row}.sha256 AND EXISTS (SELECT 1 FROM episodes e WHERE e.id=r.episode_id))"
    );
    let missing = db.query_row(
        &format!("SELECT count(*) FROM captured_media cm WHERE {}", missing_ref("cm")),
        [],
        |row| row.get(0),
    )?;
    let bound = Arc::new(AtomicI64::new(missing));
    let changed = bound.clone();
    db.create_scalar_function(
        "widen_media_bound",
        0,
        rusqlite::functions::FunctionFlags::SQLITE_UTF8,
        move |_| {
            changed.fetch_add(1, Ordering::SeqCst);
            Ok(0)
        },
    )?;
    // Normal ingestion adds references before publishing a node. Neither
    // step increases the bound when the published node has a live episode.
    for (id, operation) in [
        "INSERT ON captured_media",
        "UPDATE OF sha256,node_id ON captured_media",
    ].iter().enumerate() {
        db.execute_batch(&format!(
            "CREATE TEMP TRIGGER widen_media_{id} AFTER {operation} WHEN {} \
             BEGIN SELECT widen_media_bound(); END", missing_ref("NEW")
        ))?;
    }
    // Replacing the same (sha256, episode_id) preserves that reference.
    // An explicit rowid collision can displace another reference. UPDATE
    // can lose both its old reference and a displaced one.
    db.execute_batch(
        "CREATE TEMP TRIGGER widen_media_insert BEFORE INSERT ON captured_media_refs
         WHEN EXISTS(SELECT 1 FROM captured_media_refs WHERE rowid=NEW.rowid)
         BEGIN SELECT widen_media_bound(); END;
         CREATE TEMP TRIGGER widen_media_delete AFTER DELETE ON captured_media_refs
         BEGIN SELECT widen_media_bound(); END;
         CREATE TEMP TRIGGER widen_media_update AFTER UPDATE ON captured_media_refs
         BEGIN SELECT widen_media_bound(); SELECT widen_media_bound(); END;"
    )?;
    Ok(bound)
}

pub struct Store {
    directory: PathBuf,
    writer: Mutex<Connection>,
    readers: Mutex<Vec<Connection>>,
    media_exceptions: Arc<std::sync::atomic::AtomicI64>,
    pub(crate) raw_cursor: Mutex<i64>,
    _lease: File,
    permits: raw::FramePermits,
    blobs: Arc<crate::blobs::BlobStore>,
}
pub struct ReadTxn<'a> {
    sql: &'a Connection,
    directory: &'a Path,
    source: SourceCut,
}
pub struct WriteTxn<'tx, 'conn> {
    sql: &'tx Transaction<'conn>,
    directory: &'tx Path,
    generation: Cell<Option<i64>>,
    permits: &'tx raw::FramePermits,
}
struct ClearPermits(raw::FramePermits);
impl Drop for ClearPermits {
    fn drop(&mut self) {
        if let Ok(mut p) = self.0.lock() {
            p.clear()
        }
    }
}
impl Store {
    pub fn open(directory: impl AsRef<Path>) -> Result<Arc<Self>> {
        let input = directory.as_ref();
        let database = input.join("memory.sqlite");
        if database.exists() {
            let read = Connection::open_with_flags(&database, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            acceptable(&read)?;
        }
        let uid = unsafe { libc::getuid() };
        if std::env::var("MEMENTO_AGENT_UID")
            .ok()
            .and_then(|s| s.parse::<u32>().ok())
            == Some(uid)
        {
            return Err(Error::Validation(
                "Memory service and agent must use distinct operating-system UIDs",
            ));
        }
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(input)?;
        let info = std::fs::symlink_metadata(input)?;
        if !info.is_dir()
            || info.file_type().is_symlink()
            || info.uid() != uid
            || info.mode() & 0o077 != 0
        {
            return Err(Error::Validation(
                "Data directory must be owned by the service UID and private (0700)",
            ));
        }
        let directory = input.canonicalize()?;
        let database = directory.join("memory.sqlite");
        let lease = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(directory.join("writer.lock"))?;
        lease
            .try_lock()
            .map_err(|_| Error::Conflict("Another memento writer owns this data directory"))?;
        let mut db = Connection::open(&database)?;
        let fresh = acceptable(&db)?; // Recheck after exclusive lease, before DB mutations.
        std::fs::set_permissions(&database, std::fs::Permissions::from_mode(0o600))?;
        let permits = Arc::new(Mutex::new(Default::default()));
        raw::register(&db, Arc::clone(&permits))?;
        let mode: String = db.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
        if mode != "wal" {
            return Err(Error::Unavailable(
                "Evidence storage requires SQLite WAL mode",
            ));
        }
        db.execute_batch("PRAGMA synchronous=FULL; PRAGMA busy_timeout=3000;")?;
        if fresh {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute_batch(include_str!("schema.sql"))?;
            tx.execute_batch(include_str!("media_stage.sql"))?;
            tx.execute("INSERT INTO runtime_state VALUES(1,?,0)", [nonce()])?;
            for tier in [Tier::Hot, Tier::Cold] {
                tx.execute(
                    "INSERT INTO projection_ack VALUES(?,0,?,0)",
                    params![tier.as_str(), nonce()],
                )?;
            }
            tx.pragma_update(None, "user_version", FORMAT_VERSION)?;
            tx.commit()?;
        }
        db.query_row(
            "SELECT db_uuid,generation FROM runtime_state WHERE singleton=1",
            [],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        )?;
        // Add only this disposable progress table to earlier private header5 checkouts.
        // A healthy reopen performs no DDL and never rewrites authority/history.
        if !db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='media_stage_units')", [], |r| r.get::<_, bool>(0))? {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute_batch(include_str!("media_stage.sql"))?;
            tx.commit()?;
        }
        // Append-only revision metadata for same-identity content versions.
        if !db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='node_revisions')", [], |r| r.get::<_, bool>(0))? {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute_batch(include_str!("node_revisions.sql"))?;
            tx.commit()?;
        }
        let stage_indexes: i64 = db.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE type='index' AND name IN \
            ('media_stage_artifact','media_stage_source')",
            [],
            |r| r.get(0),
        )?;
        if stage_indexes != 2 {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute_batch(include_str!("media_stage_indexes.sql"))?;
            tx.commit()?;
        }
        // Ordinary derived indexes also serve earlier private header5 archives.
        // The unknown-header check and exclusive writer lease precede all DDL;
        // a healthy reopen leaves schema_version and authority untouched.
        let status_indexes_ready: bool = db.query_row(
            "SELECT count(*) FILTER (WHERE name IN ('vector_blobs_status_current_v1', \
             'episodes_status_indexable_v2','episodes_status_raw_v1','node_versions_recall_population_v2', \
             'jobs_status_v1'))=5 \
             AND count(*) FILTER (WHERE name='node_versions_recall_population_v1')=0 \
             FROM sqlite_schema WHERE type='index'",
            [],
            |r| r.get(0),
        )?;
        if !status_indexes_ready {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute_batch(include_str!("status_indexes.sql"))?;
            tx.commit()?;
        }
        // Admits deletion of excluded episodes' vectorless, uncited chunk rows only;
        // DDL-only, after the message index it uses. Older header5 images never delete chunks.
        if !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='trigger' AND \
            name='episode_chunks_no_DELETE_v2')",
            [],
            |r| r.get::<_, bool>(0),
        )? {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute_batch(include_str!("chunk_retirement.sql"))?;
            tx.commit()?;
        }
        let relation_indexes: i64 = db.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE type='index' AND name IN \
            ('search_candidate_relation_src_v1','search_candidate_relation_dst_v1')",
            [],
            |r| r.get(0),
        )?;
        if relation_indexes != 2 {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute_batch(include_str!("candidate_relation_indexes.sql"))?;
            tx.commit()?;
        }
        let loop_indexes: i64 = db.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE type='index' AND name IN \
            ('node_versions_superseded_by','candidate_decisions_promoted_target')",
            [],
            |r| r.get(0),
        )?;
        if loop_indexes != 2 {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute_batch(include_str!("loop_responsibility_indexes.sql"))?;
            tx.commit()?;
        }
        let viewer_index: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='index' AND \
            name='graph_commits_viewer_recorded_v1')",
            [],
            |r| r.get(0),
        )?;
        if !viewer_index {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute_batch(include_str!("viewer_indexes.sql"))?;
            tx.commit()?;
        }
        let candidate_fts_triggers: i64 = db.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE type='trigger' AND name IN \
            ('candidate_fts_prune_v1','candidate_fts_forget_v1')",
            [],
            |r| r.get(0),
        )?;
        if candidate_fts_triggers != 2 {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute_batch(include_str!("candidate_fts_prune.sql"))?;
            tx.commit()?;
        }
        // Recall's exact eligible-population counter (disposable derived state). Present and
        // in step means its trigger has counted every node version; anything else (missing,
        // or rows copied while triggers were dropped, as a legacy import does) rebuilds it in
        // one transaction. A healthy reopen only reads.
        if !recall_population_ready(&db)? {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute_batch(include_str!("recall_population.sql"))?;
            tx.commit()?;
        }
        // Date-range recall's stored source dates (disposable derived state): created empty, then
        // filled by the service while it runs. A healthy reopen only reads.
        if !crate::memory_dates::ready(&db)? {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            crate::memory_dates::create(&tx)?;
            tx.commit()?;
        }
        let blobs = crate::blobs::BlobStore::new(directory.join("blobs"))?;
        Ok(Arc::new(Self {
            blobs,
            directory,
            media_exceptions: media_exceptions(&db)?,
            writer: Mutex::new(db),
            readers: Mutex::new(Vec::new()),
            raw_cursor: Mutex::new(0),
            _lease: lease,
            permits,
        }))
    }
    pub(crate) fn with_writer_exclusive<T>(&self, apply: impl FnOnce() -> Result<T>) -> Result<T> {
        let _writer = self
            .writer
            .lock()
            .map_err(|_| Error::Unavailable("Evidence writer requires recovery"))?;
        apply()
    }
    /// A panic while writing poisons the writer; every later write fails closed until restart.
    pub(crate) fn writer_poisoned(&self) -> bool {
        self.writer.is_poisoned()
    }
    pub fn blobs(&self) -> &Arc<crate::blobs::BlobStore> {
        &self.blobs
    }
    pub fn data_dir(&self) -> &Path {
        &self.directory
    }
    pub fn read<T>(&self, apply: impl FnOnce(&ReadTxn<'_>) -> Result<T>) -> Result<T> {
        self.read_with(None, apply)
    }
    /// `read` whose SQL is interrupted once `deadline` passes (SQLite progress handler).
    /// The connection is per call, so an interrupt never reaches the next read.
    pub fn read_until<T>(
        &self,
        deadline: std::time::Instant,
        apply: impl FnOnce(&ReadTxn<'_>) -> Result<T>,
    ) -> Result<T> {
        self.read_with(Some(deadline), apply)
    }
    pub(crate) fn clear_readers(&self) {
        if let Ok(mut pool) = self.readers.lock() {
            pool.clear();
        }
    }
    fn open_reader(&self) -> Result<Connection> {
        if let Ok(mut pool) = self.readers.lock() {
            if let Some(db) = pool.pop() {
                return Ok(db);
            }
        }
        let db = Connection::open_with_flags(
            self.directory.join("memory.sqlite"),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        raw::register(&db, Arc::new(Mutex::new(Default::default())))?;
        let bound = self.media_exceptions.clone();
        db.create_scalar_function(
            "media_exception_bound",
            0,
            rusqlite::functions::FunctionFlags::SQLITE_UTF8,
            move |_| Ok(bound.load(std::sync::atomic::Ordering::SeqCst)),
        )?;
        // Each lock wait lasts at most 2 s and never past the time left on this thread's
        // wait deadline, read at that wait (recheck2-B 7f), not once per connection.
        db.busy_handler(Some(busy_wait))?;
        let cache_kb = reader_cache_kb();
        let mmap_bytes = reader_mmap_bytes();
        db.execute_batch(&format!(
            "PRAGMA query_only=ON; PRAGMA temp_store=MEMORY; PRAGMA cache_size=-{cache_kb}; PRAGMA mmap_size={mmap_bytes};"
        ))?;
        Ok(db)
    }
    fn return_reader(&self, db: Connection) {
        if !db.is_autocommit() {
            return;
        }
        if let Ok(mut pool) = self.readers.lock() {
            if pool.len() < READER_POOL_MAX {
                pool.push(db);
            }
        }
    }
    fn read_with<T>(
        &self,
        deadline: Option<std::time::Instant>,
        apply: impl FnOnce(&ReadTxn<'_>) -> Result<T>,
    ) -> Result<T> {
        if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
            return Err(Error::Unavailable(READ_DEADLINE));
        }
        struct RestoreDeadline(Option<std::time::Instant>);
        impl Drop for RestoreDeadline {
            fn drop(&mut self) {
                wait_deadline(self.0);
            }
        }
        let _restore = RestoreDeadline(wait_deadline(deadline));
        let map_busy = |error: Error| match &error {
            Error::Storage(e)
                if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy)
                    && deadline.is_some_and(|d| std::time::Instant::now() >= d) =>
            {
                Error::Unavailable(READ_DEADLINE)
            }
            _ => error,
        };
        let db = self.open_reader().map_err(map_busy)?;
        let result = Self::read_txn(&self.directory, &db, deadline, apply);
        self.return_reader(db);
        result
    }
    fn read_txn<T>(
        directory: &Path,
        db: &Connection,
        deadline: Option<std::time::Instant>,
        apply: impl FnOnce(&ReadTxn<'_>) -> Result<T>,
    ) -> Result<T> {
        db.execute_batch("BEGIN;")?;
        if let Some(deadline) = deadline {
            db.progress_handler(1000, Some(move || std::time::Instant::now() >= deadline));
        }
        let interrupted = |error: Error| match &error {
            Error::Storage(e)
                if e.sqlite_error_code() == Some(rusqlite::ErrorCode::OperationInterrupted) =>
            {
                Error::Unavailable(READ_DEADLINE)
            }
            // A lock still held when its wait ends is the deadline only once that deadline
            // has actually passed; an earlier BUSY stays a lock failure.
            Error::Storage(e)
                if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy)
                    && deadline.is_some_and(|d| std::time::Instant::now() >= d) =>
            {
                Error::Unavailable(READ_DEADLINE)
            }
            _ => error,
        };
        // The first actual SELECT pins this request's WAL cut.
        let source = match db
            .query_row(
                "SELECT db_uuid,generation FROM runtime_state WHERE singleton=1",
                [],
                |r| {
                    Ok(SourceCut {
                        db_uuid: r.get(0)?,
                        generation: r.get(1)?,
                    })
                },
            )
            .map_err(|e| interrupted(e.into()))
        {
            Ok(source) => source,
            Err(error) => {
                db.progress_handler(0, None::<fn() -> bool>);
                let _ = db.execute_batch("ROLLBACK");
                return Err(error);
            }
        };
        let result = apply(&ReadTxn {
            sql: db,
            directory,
            source,
        })
        .map_err(interrupted);
        db.progress_handler(0, None::<fn() -> bool>);
        db.execute_batch("ROLLBACK")?;
        result
    }
    #[track_caller]
    pub fn write<T>(&self, apply: impl FnOnce(&WriteTxn<'_, '_>) -> Result<T>) -> Result<T> {
        use std::{io::Write, time::Instant};
        let start = Instant::now();
        let mut db = self
            .writer
            .lock()
            .map_err(|_| Error::Unavailable("Evidence writer requires recovery"))?;
        let acquired = Instant::now();
        let mut commit = None;
        let result = (|| {
            let _clear = ClearPermits(Arc::clone(&self.permits));
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let result = apply(&WriteTxn {
                sql: &tx,
                directory: &self.directory,
                generation: Cell::new(None),
                permits: &self.permits,
            })?;
            commit = Some(Instant::now());
            tx.commit()?;
            Ok(result)
        })();
        drop(db);
        // The serving probe waits 250 ms. Distinguish work holding the writer
        // from a caller queued behind it. Log only code locations and timings.
        let end = Instant::now();
        if (end - start).as_millis() >= 250 {
            let site = std::panic::Location::caller();
            let _ = writeln!(std::io::stderr(), "{}", json!({
                "event":"write_timing",
                "file":site.file().rsplit('/').next(), "line":site.line(),
                "wait_us":(acquired - start).as_micros(),
                "apply_us":(commit.unwrap_or(end) - acquired).as_micros(),
                "commit_us":commit.map(|at| (end - at).as_micros()),
                "ok":result.is_ok()
            }));
        }
        result
    }
    #[track_caller]
    pub fn command(
        &self,
        context: &CommandContext,
        request: &Value,
        apply: impl FnOnce(&WriteTxn<'_, '_>, &str) -> Result<Value>,
    ) -> Result<Value> {
        if context.command_id.is_empty()
            || context.actor.is_empty()
            || context.why.trim().is_empty()
        {
            return Err(Error::Validation("command_id, actor and why are required"));
        }
        let serialized =
            canonical_json(&json!({"actor":context.actor,"why":context.why,"command":request}))?;
        self.write(|tx| {
            let prior = tx
                .sql
                .query_row(
                    "SELECT request,result FROM graph_commits WHERE command_id=?",
                    [&context.command_id],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                )
                .optional()?;
            if let Some((old, result)) = prior {
                if old != serialized {
                    return Err(Error::Conflict(
                        "Command identifier already contains a different command",
                    ));
                }
                return Ok(serde_json::from_str(&result)?);
            }
            let id = nonce();
            let result = apply(tx, &id)?;
            tx.sql.execute(
                "INSERT INTO graph_commits VALUES(?,?,?,?,?,?,?)",
                params![
                    id,
                    context.command_id,
                    serialized,
                    serde_json::to_string(&result)?,
                    context.actor,
                    context.why,
                    now_utc()
                ],
            )?;
            Ok(result)
        })
    }
}
impl ReadTxn<'_> {
    pub fn sql(&self) -> &Connection {
        self.sql
    }
    pub fn data_dir(&self) -> &Path {
        self.directory
    }
    pub fn source_cut(&self) -> &SourceCut {
        &self.source
    }
    pub fn original_text(&self, id: &str) -> Result<Option<String>> {
        raw::read_original(self.sql, self.directory, id)
    }
    pub fn fence(&self, tier: Tier) -> Result<EventFence> {
        Ok(self
            .sql
            .query_row("SELECT id,nonce,generation FROM projection_events WHERE tier=? ORDER BY id DESC LIMIT 1", [tier.as_str()], |r| {
                Ok(EventFence {
                    id: r.get(0)?,
                    nonce: r.get(1)?,
                    generation: r.get(2)?,
                })
            })
            .optional()?
            .unwrap_or(self.sql.query_row("SELECT id,nonce,generation FROM projection_ack WHERE tier=?", [tier.as_str()], |r| {
                Ok(EventFence {
                    id: r.get(0)?,
                    nonce: r.get(1)?,
                    generation: r.get(2)?,
                })
            })?))
    }
    pub fn dirty(&self, tier: Tier, through: i64) -> Result<Vec<DirtyEvent>> {
        let mut s = self.sql.prepare("SELECT id,nonce,generation,vector_seq FROM projection_events WHERE tier=? AND id<=? ORDER BY id")?;
        Ok(s.query_map(params![tier.as_str(), through], |r| {
            Ok(DirtyEvent {
                fence: EventFence {
                    id: r.get(0)?,
                    nonce: r.get(1)?,
                    generation: r.get(2)?,
                },
                vector_seq: r.get(3)?,
                tier,
            })
        })?
        .collect::<std::result::Result<_, _>>()?)
    }
}
impl<'tx, 'conn> WriteTxn<'tx, 'conn> {
    /// Use read-side checks against the writer's own snapshot.
    pub fn read_view(&self) -> Result<ReadTxn<'_>> {
        let source = self.sql.query_row("SELECT db_uuid,generation FROM runtime_state WHERE singleton=1",
            [], |r| Ok(SourceCut { db_uuid: r.get(0)?, generation: r.get(1)? }))?;
        Ok(ReadTxn { sql: self.sql, directory: self.directory, source })
    }
    pub fn sql(&self) -> &Transaction<'conn> {
        self.sql
    }
    pub fn data_dir(&self) -> &Path {
        self.directory
    }
    pub fn original_text(&self, id: &str) -> Result<Option<String>> {
        raw::read_original(self.sql, self.directory, id)
    }
    pub fn generation(&self) -> Result<i64> {
        if let Some(value) = self.generation.get() {
            return Ok(value);
        }
        let value = self.sql.query_row("UPDATE runtime_state SET generation=generation+1 WHERE singleton=1 RETURNING generation", [], |r| r.get(0))?;
        self.generation.set(Some(value));
        Ok(value)
    }
    pub fn authorize_frame(&self, seq: i64, refs: &str, sha: &str) -> Result<()> {
        self.permits
            .lock()
            .map_err(|_| Error::Unavailable("Frame writer requires recovery"))?
            .insert(seq, (refs.into(), sha.into()));
        Ok(())
    }
    pub fn touch_vector(&self, seq: i64, tier: Tier) -> Result<EventFence> {
        let generation = self.generation()?;
        let nonce = nonce();
        self.sql.execute(
            "UPDATE vector_blobs SET generation=? WHERE seq=?",
            params![generation, seq],
        )?;
        self.sql.execute(
            "INSERT INTO projection_events(vector_seq,tier,generation,nonce) VALUES(?,?,?,?)",
            params![seq, tier.as_str(), generation, nonce],
        )?;
        Ok(EventFence {
            id: self.sql.last_insert_rowid(),
            nonce,
            generation,
        })
    }
    pub(crate) fn touch_selected<P: Params>(
        &self,
        select: &str,
        parameters: P,
    ) -> Result<Vec<EventFence>> {
        let ids = {
            let mut query = self.sql.prepare(select)?;
            query
                .query_map(parameters, |r| r.get::<_, i64>(0))?
                .collect::<std::result::Result<BTreeSet<_>, _>>()?
        };
        let mut result = Vec::new();
        for seq in ids {
            for tier in [Tier::Hot, Tier::Cold] {
                result.push(self.touch_vector(seq, tier)?);
            }
        }
        Ok(result)
    }
    pub fn put_vector(&self, value: &VectorWrite) -> Result<EventFence> {
        let previous = self
            .sql
            .query_row(
                "SELECT tier FROM vector_blobs WHERE seq=?",
                [value.seq],
                |r| r.get::<_, String>(0),
            )
            .optional()?;
        self.sql.execute(
            "INSERT INTO vector_items VALUES(?,?,?,?) ON CONFLICT(seq) DO UPDATE SET \
                target=excluded.target,kind=excluded.kind,version=excluded.version",
            params![value.seq, value.target, value.kind.as_str(), value.version],
        )?;
        self.sql.execute(
            "INSERT INTO vector_blobs VALUES(?,?,?,?,?) ON CONFLICT(seq) DO UPDATE SET \
                embedding=excluded.embedding,current=excluded.current,generation=excluded.generation,tier=excluded.tier",
            params![
                value.seq,
                value.embedding.as_bytes(),
                value.current,
                self.generation()?,
                value.tier.as_str()
            ],
        )?;
        if previous.is_some_and(|p| p != value.tier.as_str()) {
            self.touch_vector(
                value.seq,
                if value.tier == Tier::Hot {
                    Tier::Cold
                } else {
                    Tier::Hot
                },
            )?;
        }
        self.touch_vector(value.seq, value.tier)
    }
    /// Coordinator precondition: Edge flush and external checkpoint are durable first.
    pub fn acknowledge(&self, tier: Tier, fence: &EventFence) -> Result<()> {
        let known: bool = self.sql.query_row(
            "SELECT EXISTS(SELECT 1 FROM projection_events WHERE tier=?1 AND id=?2 AND nonce=?3 AND \
                generation=?4) OR EXISTS(SELECT 1 FROM projection_ack WHERE tier=?1 AND id=?2 AND nonce=?3 \
                AND generation=?4)",
            params![tier.as_str(), fence.id, fence.nonce, fence.generation],
            |r| r.get(0),
        )?;
        if !known {
            return Err(Error::Conflict(
                "Projection fence differs from the source timeline",
            ));
        }
        self.sql.execute(
            "UPDATE projection_ack SET id=?,nonce=?,generation=? WHERE tier=? AND id<=?",
            params![
                fence.id,
                fence.nonce,
                fence.generation,
                tier.as_str(),
                fence.id
            ],
        )?;
        self.sql.execute(
            "DELETE FROM projection_events WHERE tier=? AND id<=?",
            params![tier.as_str(), fence.id],
        )?;
        Ok(())
    }
}
#[cfg(test)]
mod wait_tests {
    use super::*;
    use std::time::{Duration, Instant};
    // recheck2-B 7f: every lock wait reads the time left on the thread's wait deadline at
    // that wait, so a narrower deadline set later (recall's additive phase) bounds it.
    #[test]
    fn each_lock_wait_stops_at_the_wait_deadline_current_at_that_wait() {
        let wait = |count_from: i32| {
            let started = Instant::now();
            let mut count = count_from;
            while busy_wait(count) {
                count += 1;
            }
            started.elapsed()
        };
        let outer = wait_deadline(Some(Instant::now() + Duration::from_secs(5)));
        // Narrowed mid-read: the next wait ends at the new deadline, not after 2 s.
        wait_deadline(Some(Instant::now() + Duration::from_millis(30)));
        let narrowed = wait(0);
        assert!(narrowed >= Duration::from_millis(25) && narrowed < Duration::from_millis(500), "{narrowed:?}");
        // Restored: a new wait (count 0) gets the time left on the restored deadline.
        wait_deadline(Some(Instant::now() + Duration::from_millis(120)));
        let restored = wait(0);
        assert!(restored >= Duration::from_millis(100) && restored < Duration::from_millis(700), "{restored:?}");
        wait_deadline(outer);
        // No deadline: only the 2 s cap.
        wait_deadline(None);
        assert!(busy_wait(0));
    }
}
