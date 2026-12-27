//! Disposable native hot/cold vector indexes. SQLite remains the sole authority.
pub mod discovery;
pub mod eligibility;
pub mod speech;
mod speech_archive;
pub mod unsaid;
use memento_core::{Error, EventFence, F32Blob, ModelSignature, ReadTxn, Result, Store, Tier};
use qdrant_edge::{
    AcornSearchParams, BoolIndexParams, CreateIndex, DEFAULT_VECTOR_NAME, Distance, EdgeConfig,
    EdgeConfigBuilder, EdgeOptimizersConfig, EdgeShard, EdgeVectorParamsBuilder,
    FieldIndexOperations, Filter, HnswIndexConfig, KeywordIndexParams, Memory, NamedQuery, Payload,
    PayloadFieldSchema, PayloadSchemaParams, PayloadSchemaType, PointId, PointInsertOperations,
    PointOperations, PointStructPersisted, QueryEnum, QueryRequestBuilder, Record, ResourceBudget,
    RetrieveRequestBuilder, ScoringQuery, SearchParams, UpdateOperation, VectorInternal,
    VectorStorageDatatype, VectorStructInternal, VectorStructPersisted, WalOptions, WithVector,
};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{BTreeSet, HashMap},
    fs::{File, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard, TryLockError,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
const BATCH: usize = 256;
const FOREGROUND_EVENTS: usize = 512;
/// Longest a few changes wait for their save (`Projection::due`).
const SAVE_EVERY: Duration = Duration::from_secs(60);
/// Efforts of the looks before a full archive search. On 80,000-vector segments read from disk
/// the first waits for under half as many reads as the full search and still found the ten
/// nearest; every later one reads only what the earlier ones did not. Small steps, because a
/// look that its caller stops waiting for gives nothing and still keeps the disk busy.
const QUICK_EFFORTS: [usize; 6] = [16, 24, 32, 48, 64, 96];
// Disposable profile fence: v4 enables HNSW (m=16, ACORN filtered search) and tier-aware memory placement.
const PROJECTION_FORMAT: u32 = 4;
fn unavailable() -> Error {
    Error::Unavailable("Semantic search is not ready")
}
/// Foreground catch-up refused: more than the bounded event admission is pending.
pub const LAGGING: &str = "Semantic search index lags its authority";
/// The caller's request deadline passed inside the projection.
pub const DEADLINE: &str = "Semantic search deadline expired";
fn edge<T, E>(value: std::result::Result<T, E>) -> Result<T> {
    value.map_err(|_| unavailable())
}
fn parse_memory(value: Option<String>, default: Memory) -> Memory {
    match value.as_deref() {
        Some("pinned") => Memory::Pinned,
        Some("cached") => Memory::Cached,
        Some("cold") => Memory::Cold,
        _ => default,
    }
}
fn memory_for(tier: Tier) -> Memory {
    match tier {
        Tier::Hot => parse_memory(std::env::var("MEMENTO_SEARCH_HOT_MEMORY").ok(), Memory::Cached),
        Tier::Cold => parse_memory(std::env::var("MEMENTO_SEARCH_COLD_MEMORY").ok(), Memory::Cold),
    }
}
fn cold_threads(tier: Tier) -> Option<usize> {
    if tier != Tier::Cold {
        return None;
    }
    std::env::var("MEMENTO_COLD_SEARCH_THREADS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .map(|n| n.clamp(1, 16))
}

// Only override the archive's segment pool. Keep stored vectors, filters,
// graph parameters, WAL and optimizer settings exactly as they were.
fn pool_override(threads: Option<usize>) -> Option<EdgeConfig> {
    threads.map(|n| EdgeConfig {
        max_search_threads: Some(n),
        ..Default::default()
    })
}
fn search_threads() -> usize {
    std::env::var("MEMENTO_SEARCH_THREADS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .map(|n| n.clamp(1, 8))
        .unwrap_or(1)
}
fn index_threads() -> usize {
    std::env::var("MEMENTO_INDEX_THREADS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .map(|n| n.clamp(1, 8))
        .unwrap_or(1)
}
fn hnsw_ef() -> usize {
    std::env::var("MEMENTO_HNSW_EF")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .map(|n| n.clamp(64, 2048))
        .unwrap_or(128)
}
fn glance_effort() -> usize {
    std::env::var("MEMENTO_ARCHIVE_GLANCE_EFFORT")
        .ok()
        .and_then(|s| s.parse::<i64>().ok())
        .map(|n| n.clamp(16, 512) as usize)
        .unwrap_or(QUICK_EFFORTS[0])
}
fn config_for(tier: Tier) -> EdgeConfig {
    let mem = memory_for(tier);
    let indexing_threshold = match tier {
        Tier::Hot => 4_000,
        Tier::Cold => 10_000,
    };
    EdgeConfigBuilder::new()
        .vector(
            DEFAULT_VECTOR_NAME,
            EdgeVectorParamsBuilder::new(768, Distance::Cosine)
                .memory(mem)
                .datatype(VectorStorageDatatype::Float32)
                .build(),
        )
        .payload_memory(mem)
        .id_tracker_memory(mem)
        .hnsw_config(HnswIndexConfig {
            m: 16,
            payload_m: Some(0),
            ef_construct: 128,
            full_scan_threshold: 4_000,
            max_indexing_threads: index_threads(),
            memory: Some(mem),
            ..Default::default()
        })
        .optimizers(EdgeOptimizersConfig {
            // Vendor units are KiB of vectors, not point counts.
            indexing_threshold: Some(indexing_threshold),
            max_segment_size: Some(256_000),
            default_segment_number: Some(2),
            prevent_unoptimized: Some(false),
            ..Default::default()
        })
        .max_search_threads(cold_threads(tier).unwrap_or_else(search_threads))
        .wal_enabled(true)
        .wal_options(WalOptions {
            segment_capacity: 1024 * 1024,
            ..Default::default()
        })
        .build()
}
#[cfg(test)]
fn config() -> EdgeConfig {
    config_for(Tier::Hot)
}
#[derive(Clone, Debug)]
pub struct ProjectionRow {
    pub seq: i64,
    pub target: String,
    pub kind: String,
    pub version: i64,
    pub embedding: F32Blob,
    pub current: bool,
    pub generation: i64,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Checkpoint {
    format: u32,
    db_uuid: String,
    signature: ModelSignature,
    tier: Tier,
    /// Every change up to here is in the index.
    cursor: EventFence,
    /// The index may also hold some of the changes after `cursor`, up to here.
    pending: Option<EventFence>,
    building: bool,
}
struct State {
    shard: Option<Arc<EdgeShard>>,
    /// What the index holds in memory; `Shard::saved` can be behind it.
    checkpoint: Option<Checkpoint>,
}
struct Shard {
    // Background-only ownership of the absolute Edge path through optimization
    // and rebuild publication. Foreground reads never acquire this permit.
    maintenance: Mutex<()>,
    /// The checkpoint on disk. Whoever changes, saves or replaces the index holds this, so no
    /// change ever meets a save: the library makes it wait until the save ends, and every new
    /// search behind it. Taken before the SQLite snapshot a change comes from and before
    /// `state`, the archive's before Hot's.
    saved: Mutex<Option<Checkpoint>>,
    state: RwLock<State>,
    wait: Mutex<()>,
    wake: Condvar,
    ready: AtomicBool,
    // Retry hint only. Cleared as soon as the cursor moves, before a slow save.
    lagging: AtomicBool,
    path: PathBuf,
}
impl Shard {
    fn new(path: PathBuf, shard: Option<Arc<EdgeShard>>, checkpoint: Option<Checkpoint>) -> Self {
        Self {
            maintenance: Mutex::new(()),
            saved: Mutex::new(checkpoint.clone()),
            state: RwLock::new(State { shard, checkpoint }),
            wait: Mutex::new(()),
            wake: Condvar::new(),
            ready: AtomicBool::new(false),
            lagging: AtomicBool::new(false),
            path,
        }
    }
    fn notify(&self) {
        if let Ok(_g) = self.wait.lock() {
            self.wake.notify_all();
        }
    }
    /// Repeats `attempt` until it gets its lock or `deadline` passes. With `check_ready`, a tier
    /// that is not ready is refused instead of waited for.
    fn wait_for<G>(
        &self,
        deadline: Instant,
        check_ready: bool,
        attempt: impl Fn() -> std::result::Result<G, TryLockError<G>>,
    ) -> Result<G> {
        loop {
            match attempt() {
                Ok(g) => return Ok(g),
                Err(TryLockError::Poisoned(_)) => return Err(unavailable()),
                Err(TryLockError::WouldBlock) => {
                    if check_ready && !self.ready.load(Ordering::Acquire) {
                        return Err(unavailable());
                    }
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Err(Error::Unavailable(DEADLINE));
                    }
                    let wait = self.wait.lock().map_err(|_| unavailable())?;
                    if let Ok(g) = attempt() {
                        return Ok(g);
                    }
                    if check_ready && !self.ready.load(Ordering::Acquire) {
                        return Err(unavailable());
                    }
                    let _ = self.wake.wait_timeout(wait, left.min(Duration::from_millis(20)));
                }
            }
        }
    }
    fn read_until(&self, deadline: Instant, check_ready: bool) -> Result<RwLockReadGuard<'_, State>> {
        self.wait_for(deadline, check_ready, || self.state.try_read())
    }
    fn saved_until(
        &self,
        deadline: Instant,
        check_ready: bool,
    ) -> Result<MutexGuard<'_, Option<Checkpoint>>> {
        self.wait_for(deadline, check_ready, || self.saved.try_lock())
    }
    /// Waits for the running searches. Only for a holder of `saved`.
    fn write(&self, deadline: Option<Instant>) -> Result<RwLockWriteGuard<'_, State>> {
        match deadline {
            Some(deadline) => self.wait_for(deadline, false, || self.state.try_write()),
            None => self.state.write().map_err(|_| unavailable()),
        }
    }
    /// The index and what it holds in memory. Never waits for a holder of `saved`, who alone
    /// writes `state`.
    fn current(&self) -> Result<(Arc<EdgeShard>, Checkpoint)> {
        let state = self.state.read().map_err(|_| unavailable())?;
        let checkpoint = state.checkpoint.clone().ok_or_else(unavailable)?;
        Ok((state.shard.clone().ok_or_else(unavailable)?, checkpoint))
    }
    /// Makes what the index holds in memory durable and returns its cursor: changes up to that
    /// need no replay after a crash. Every segment is forced to disk, however little changed,
    /// which takes seconds on a slow one. Searches go on; changes wait. `optimized`: segments
    /// were replaced since the last save.
    fn save(&self, optimized: bool) -> Result<EventFence> {
        self.save_with(optimized, |shard| edge(shard.flush()))
    }
    fn save_with(
        &self,
        optimized: bool,
        flush: impl FnOnce(&EdgeShard) -> Result<()>,
    ) -> Result<EventFence> {
        let mut saved = self.saved.lock().map_err(|_| unavailable())?;
        let (native, applied) = self.current()?;
        let advanced = saved.as_ref() != Some(&applied);
        if advanced || optimized {
            flush(&native)?; // Edge update acknowledgment alone is NOT durable.
        }
        if advanced {
            persist(&self.path, &applied)?;
            *saved = Some(applied.clone());
        }
        drop(saved);
        self.notify();
        Ok(applied.cursor)
    }
}
/// One budget shared by all cuts of an explicit recall, including the archive worker.
pub struct LagWait {
    stop: Arc<AtomicBool>,
    waited_us: AtomicU64,
    #[cfg(test)]
    refusals: AtomicUsize,
}
impl LagWait {
    pub fn new(stop: Arc<AtomicBool>) -> Self {
        Self {
            stop,
            waited_us: AtomicU64::new(0),
            #[cfg(test)]
            refusals: AtomicUsize::new(0),
        }
    }

    // Called only after dropping the cut and any archive turn. Poll one shared
    // bit, not 513 event rows per waiting request on every tick.
    fn retry(&self, shard: &Shard, deadline: Instant) -> Result<bool> {
        #[cfg(test)]
        self.refusals.fetch_add(1, Ordering::Relaxed);
        let now = Instant::now();
        // Encoding and scoring between cuts do not spend the wait allowance.
        let remaining = Duration::from_secs(3)
            .saturating_sub(Duration::from_micros(self.waited_us.load(Ordering::Relaxed)));
        let until = now + remaining.min(deadline.saturating_duration_since(now) / 2);
        loop {
            check(Some(deadline))?;
            if self.stop.load(Ordering::Acquire) {
                return Err(unavailable());
            }
            let started = Instant::now();
            let left = until.saturating_duration_since(started);
            if left.is_zero() {
                return Ok(false);
            }
            if !shard.lagging.load(Ordering::Acquire) {
                return Ok(true);
            }
            std::thread::sleep(left.min(Duration::from_millis(50)));
            self.waited_us.fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
        }
    }
}

pub struct Projection {
    store: Arc<Store>,
    signature: ModelSignature,
    hot: Shard,
    cold: Shard,
    speech_only: bool,
    glance_effort: usize,
    /// Held by the one archive search that runs (`search_archive`).
    archive_search: Mutex<()>,
    /// First quick looks waiting for `archive_search`; every other step lets them pass.
    archive_looks: AtomicUsize,
    /// Archive searches under way or waiting for their turn, without single looks.
    archive_searches: AtomicUsize,
}
#[derive(Clone, Copy, Debug)]
pub enum Pool {
    Ordinary,
    Automatic,
    Historical,
    RawFallback,
    ParkedCandidate,
    Entity,
}
impl Pool {
    fn field(self) -> &'static str {
        match self {
            Self::Ordinary => "ordinary",
            Self::Automatic => "automatic",
            Self::Historical => "historical",
            Self::RawFallback => "raw_fallback",
            Self::ParkedCandidate => "parked_candidate",
            Self::Entity => "entity",
        }
    }
}
#[derive(Clone, Debug)]
pub struct SearchHit {
    pub seq: i64,
    pub target: String,
    pub kind: String,
    pub version: i64,
    pub cosine: f32,
    /// The memory's type (of the file, for a file part) as indexed; `None` when unknown.
    pub memory_type: Option<String>,
}
/// What the active index holds of some vectors (`Projection::indexed`).
#[derive(Default)]
pub struct Indexed {
    /// The current ones, by seq.
    pub points: HashMap<i64, IndexedPoint>,
    /// The index stands exactly at the caller's snapshot. Otherwise it has moved on, and what it
    /// says of eligibility may be newer; the vectors are the same.
    pub exact: bool,
}
pub struct IndexedPoint {
    pub row: ProjectionRow,
    pub ordinary: bool,
    pub automatic: bool,
    /// As in `SearchHit`.
    pub memory_type: Option<String>,
}
impl IndexedPoint {
    /// `None` for a vector that is not current.
    fn read(record: Record) -> Option<Self> {
        let (PointId::NumId(seq), Some(VectorStructInternal::Single(vector))) = (record.id, record.vector) else {
            return None;
        };
        let value = serde_json::to_value(record.payload?).ok()?;
        (value["current"] == true).then_some(())?;
        Some(Self {
            row: ProjectionRow {
                seq: seq as i64,
                target: value["target"].as_str()?.into(),
                kind: value["kind"].as_str()?.into(),
                version: value["version"].as_i64()?,
                embedding: F32Blob::from_values(&vector).ok()?,
                current: true,
                generation: value["generation"].as_i64()?,
            },
            ordinary: value["ordinary"] == true,
            automatic: value["automatic"] == true,
            memory_type: value["type"].as_str().filter(|v| !v.is_empty()).map(str::to_owned),
        })
    }
}
pub struct SearchView<'a> {
    hot: Option<&'a EdgeShard>,
    cold: Option<&'a EdgeShard>,
    deadline: Instant,
}
/// Where a snapshot spent its time before the caller's first search. Diagnostics only.
#[derive(Clone, Copy, Debug, Default)]
pub struct SnapshotTiming {
    pub hot_lock: Duration,
    /// SQLite read-cut open.
    pub open: Duration,
    /// Checkpoint validation, and for an index that was behind its catch-up: the wait for a
    /// running save or catch-up, the new cut and the changes this request applied itself.
    pub hot_sync: Duration,
    /// A foreground catch-up advanced the index cursor.
    pub caught_up: bool,
    /// The snapshot failed in the index's lock or sync.
    pub index_failed: bool,
    /// The index was searched as last synchronized because its backlog exceeded the
    /// foreground admission (only when the caller allowed it; owner decision OD2).
    pub behind: bool,
}
/// One more of something, until this is dropped.
struct Counted<'a>(&'a AtomicUsize);
impl<'a> Counted<'a> {
    fn one(count: &'a AtomicUsize) -> Self {
        count.fetch_add(1, Ordering::AcqRel);
        Self(count)
    }
}
impl Drop for Counted<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}
/// An archive search on its own thread: its caller can stop waiting, the library cannot stop
/// searching.
pub struct ArchiveSearch {
    // Hits of every finished step, and whether it was the full search.
    steps: mpsc::Receiver<Result<(Vec<SearchHit>, bool)>>,
    until: Instant,
    enough: Instant,
}
impl ArchiveSearch {
    /// The best hits found within the time limit, and why the full search is missing if it is.
    pub fn finish(self) -> (Vec<SearchHit>, Result<()>) {
        let mut hits = Vec::new();
        loop {
            let until = if hits.is_empty() { self.until } else { self.enough };
            let left = until.saturating_duration_since(Instant::now());
            match self.steps.recv_timeout(left) {
                Ok(Ok((found, true))) => return (found, Ok(())),
                Ok(Ok((found, false))) => hits = found,
                Ok(Err(error)) => return (hits, Err(error)),
                // Out of time, or the search saw that its next step would be, or made way.
                Err(_) => return (hits, Err(Error::Unavailable(DEADLINE))),
            }
        }
    }
}
fn check(deadline: Option<Instant>) -> Result<()> {
    if deadline.is_some_and(|v| Instant::now() >= v) {
        Err(Error::Unavailable(DEADLINE))
    } else {
        Ok(())
    }
}
/// OD2: a foreground sync refused only for lag is accepted as "search as last synchronized"
/// when the caller allows it (nothing was mutated before the refusal).
fn behind(synced: Result<()>, allowed: bool, timing: &mut SnapshotTiming) -> Result<()> {
    match synced {
        Err(Error::Unavailable(message)) if allowed && message == LAGGING => {
            timing.behind = true;
            Ok(())
        }
        other => other,
    }
}
fn load_checkpoint(path: &Path) -> Result<Option<Checkpoint>> {
    match std::fs::read(path.join("checkpoint.json")) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes).ok()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}
fn persist(path: &Path, checkpoint: &Checkpoint) -> Result<()> {
    let temporary = path.join("checkpoint.tmp");
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&temporary)?;
    file.write_all(&serde_json::to_vec(checkpoint)?)?;
    file.sync_all()?;
    std::fs::rename(temporary, path.join("checkpoint.json"))?;
    File::open(path)?.sync_all()?;
    Ok(())
}
fn shard(path: PathBuf, tier: Tier) -> Result<Shard> {
    let checkpoint = load_checkpoint(&path)?;
    let loaded = if checkpoint
        .as_ref()
        .is_some_and(|c| c.format == PROJECTION_FORMAT)
    {
        EdgeShard::load(&path.join("edge"), pool_override(cold_threads(tier)))
            .ok()
            .map(Arc::new)
    } else {
        None
    };
    Ok(Shard::new(path, loaded, checkpoint))
}
fn known(tx: &ReadTxn<'_>, tier: Tier, fence: &EventFence) -> Result<bool> {
    Ok(tx.sql().query_row(
        "SELECT EXISTS(SELECT 1 FROM projection_events WHERE tier=?1 AND id=?2 AND nonce=?3 AND \
            generation=?4) OR EXISTS(SELECT 1 FROM projection_ack WHERE tier=?1 AND id=?2 AND nonce=?3 \
            AND generation=?4)",
        params![tier.as_str(), fence.id, fence.nonce, fence.generation],
        |r| r.get(0),
    )?)
}
fn rebuild_page(after: Option<i64>) -> (&'static str, i64) {
    match after {
        Some(seq) => (
            "SELECT i.seq,i.target,i.kind,i.version,b.embedding,b.current,b.generation FROM vector_items \
            i JOIN vector_blobs b ON b.seq=i.seq WHERE b.tier=?1 AND i.seq>?2 ORDER BY i.seq LIMIT ?3",
            seq,
        ),
        // An inclusive bound keeps the first page seekable and includes i64::MIN.
        // Later pages use the cursor directly, without overflowing i64::MAX.
        None => (
            "SELECT i.seq,i.target,i.kind,i.version,b.embedding,b.current,b.generation FROM vector_items \
            i JOIN vector_blobs b ON b.seq=i.seq WHERE b.tier=?1 AND i.seq>=?2 ORDER BY i.seq LIMIT ?3",
            i64::MIN,
        ),
    }
}
fn rows(
    tx: &ReadTxn<'_>,
    tier: Tier,
    ids: Option<&BTreeSet<i64>>,
    after: Option<i64>,
) -> Result<Vec<ProjectionRow>> {
    let mut result = Vec::new();
    if let Some(ids) = ids {
        // Point-keyed reads retain every i64 ID, including negative and zero.
        let mut one = tx.sql().prepare("SELECT i.seq,i.target,i.kind,i.version,b.embedding,b.current,b.generation FROM vector_items \
            i JOIN vector_blobs b ON b.seq=i.seq WHERE b.tier=? AND i.seq=?")?;
        for id in ids {
            if let Some(row) = one
                .query_row(params![tier.as_str(), id], decode_row)
                .optional()?
            {
                result.push(row?);
            }
        }
    } else {
        let (sql, lower) = rebuild_page(after);
        let mut query = tx.sql().prepare(sql)?;
        for row in query.query_map(params![tier.as_str(), lower, BATCH], decode_row)? {
            result.push(row??);
        }
    }
    Ok(result)
}
fn decode_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Result<ProjectionRow>> {
    let seq = r.get(0)?;
    let target = r.get(1)?;
    let kind = r.get(2)?;
    let version = r.get(3)?;
    let bytes = r.get(4)?;
    let current = r.get(5)?;
    let generation = r.get(6)?;
    Ok(F32Blob::from_bytes(bytes).map(|embedding| ProjectionRow {
        seq,
        target,
        kind,
        version,
        embedding,
        current,
        generation,
    }))
}

fn points(tx: &ReadTxn<'_>, rows: &[ProjectionRow]) -> Result<Vec<PointStructPersisted>> {
    let mut points = Vec::with_capacity(rows.len());
    let mut blank = tx.sql().prepare_cached("SELECT 1 FROM episode_chunks WHERE id=? AND start=end")?;
    for row in rows {
        // It only says that a message without words is done; thousands would be equally near.
        if row.kind == "episode" && blank.exists([&row.target])? {
            continue;
        }
        let vector = row.embedding.values();
        let norm: f64 = vector.iter().map(|v| f64::from(*v).powi(2)).sum();
        if !norm.is_finite() || norm <= 0.0 {
            return Err(Error::Unavailable("Stored vector cannot be searched"));
        }
        let payload = eligibility::payload(tx.sql(), row)?;
        points.push(PointStructPersisted {
            id: PointId::NumId(row.seq as u64),
            vector: VectorStructPersisted::Single(vector),
            payload: Some(Payload::from(payload.as_object().unwrap().clone())),
        });
    }
    Ok(points)
}
fn upsert(shard: &EdgeShard, points: Vec<PointStructPersisted>) -> Result<()> {
    if !points.is_empty() {
        edge(shard.update(UpdateOperation::PointOperation(
            PointOperations::UpsertPoints(PointInsertOperations::PointsList(points)),
        )))?;
    }
    Ok(())
}
fn remove(shard: &EdgeShard, ids: Vec<PointId>) -> Result<()> {
    if !ids.is_empty() {
        edge(shard.update(UpdateOperation::PointOperation(
            PointOperations::DeletePoints { ids },
        )))?;
    }
    Ok(())
}
fn indices(shard: &EdgeShard) -> Result<()> {
    for (name, kind) in [
        ("kind", PayloadSchemaType::Keyword),
        ("type", PayloadSchemaType::Keyword),
        ("current", PayloadSchemaType::Bool),
        ("ordinary", PayloadSchemaType::Bool),
        ("automatic", PayloadSchemaType::Bool),
        ("historical", PayloadSchemaType::Bool),
        ("raw_fallback", PayloadSchemaType::Bool),
        ("parked_candidate", PayloadSchemaType::Bool),
        ("entity", PayloadSchemaType::Bool),
        ("personal", PayloadSchemaType::Bool),
        ("professional", PayloadSchemaType::Bool),
    ] {
        let schema = match kind {
            PayloadSchemaType::Keyword => PayloadSchemaParams::Keyword(KeywordIndexParams {
                memory: Some(Memory::Cold),
                ..Default::default()
            }),
            // The pinned vendor accepts Cold but implements Bool as heap/Pinned
            // RoaringFlags<MmapFile>. The lifecycle test retains this limitation.
            PayloadSchemaType::Bool => PayloadSchemaParams::Bool(BoolIndexParams {
                memory: Some(Memory::Cold),
                ..Default::default()
            }),
            _ => unreachable!(),
        };
        edge(shard.update(UpdateOperation::FieldIndexOperation(
            FieldIndexOperations::CreateIndex(CreateIndex {
                field_name: name.parse().unwrap(),
                field_schema: Some(PayloadFieldSchema::FieldParams(schema)),
            }),
        )))?;
    }
    Ok(())
}
/// Whether segments were replaced, which only a flush makes durable.
fn optimize(shard: &EdgeShard) -> Result<bool> {
    edge(shard.optimize_with_budget(ResourceBudget::new(index_threads(), 1)))
}
fn finish_build(shard: &EdgeShard, path: &Path, checkpoint: &mut Checkpoint) -> Result<()> {
    optimize(shard)?;
    // An unpublished below-threshold batch need not have changed any optimizer.
    // Its vectors must still be flushed BEFORE the durable building=false fence.
    edge(shard.flush())?;
    checkpoint.building = false;
    persist(path, checkpoint)
}
fn reconcile_raw_tiers(store: &Store) -> Result<()> {
    let mut next = i64::MIN;
    loop {
        // A restored store can have millions of already-Cold episode vectors.
        // Keep the candidate scan outside the writer transaction.
        let ids = store.read(|tx| {
            let mut query = tx.sql().prepare("SELECT i.seq FROM vector_items i JOIN vector_blobs b ON b.seq=i.seq WHERE i.kind='episode' \
                AND i.seq>=?1 AND b.tier='hot' ORDER BY i.seq LIMIT ?2")?;
            Ok(query
                .query_map(params![next, BATCH], |r| r.get::<_, i64>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?)
        })?;
        let Some(last) = ids.last().copied() else {
            return Ok(());
        };
        store.write(|tx| {
            for id in &ids {
                let moved = tx.sql().execute(
                    "UPDATE vector_blobs SET tier='cold' WHERE seq=?1 AND tier='hot' AND EXISTS \
                     (SELECT 1 FROM vector_items WHERE seq=?1 AND kind='episode')",
                    [id],
                )?;
                if moved != 0 {
                    tx.touch_vector(*id, Tier::Hot)?;
                    tx.touch_vector(*id, Tier::Cold)?;
                }
            }
            Ok(())
        })?;
        match last.checked_add(1) {
            Some(after) => next = after,
            None => return Ok(()),
        }
    }
}
impl Projection {
    pub fn open(store: Arc<Store>, signature: ModelSignature) -> Result<Arc<Self>> {
        Self::open_with(store, signature, speech::enabled())
    }
    fn open_with(store: Arc<Store>, signature: ModelSignature, speech_only: bool) -> Result<Arc<Self>> {
        let root = store.data_dir().join("search");
        let cold = if speech_only { root.join(speech::directory()) } else { root.join("cold") };
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&root)?;
        for path in [&root, &root.join("hot"), &cold] {
            if path.exists() && std::fs::symlink_metadata(path)?.file_type().is_symlink() {
                return Err(Error::Validation(
                    "Search storage cannot be a symbolic link",
                ));
            }
        }
        store.write(|tx| {
            let stored = tx
                .sql()
                .query_row("SELECT model_id,revision,dimensions,text_encoding FROM vector_model WHERE singleton=1", [], |r| {
                    Ok(ModelSignature {
                        model_id: r.get(0)?,
                        revision: r.get(1)?,
                        dimensions: r.get(2)?,
                        text_encoding: r.get(3)?,
                    })
                })
                .optional()?;
            if let Some(stored) = stored {
                if stored != signature {
                    return Err(Error::Unavailable("Stored vectors use a different model signature"));
                }
            } else {
                let count: i64 = tx.sql().query_row("SELECT count(*) FROM vector_blobs", [], |r| r.get(0))?;
                if count != 0 {
                    return Err(Error::Unavailable("Stored vectors have no model signature"));
                }
                tx.sql().execute(
                    "INSERT INTO vector_model VALUES(1,?,?,?,?)",
                    params![
                        signature.model_id,
                        signature.revision,
                        signature.dimensions,
                        signature.text_encoding
                    ],
                )?;
            }
            Ok(())
        })?;
        if speech_only {
            speech_archive::report_leftovers(&root, std::io::stderr());
        }
        let start = Instant::now();
        let projection = Arc::new(Self {
            store,
            signature,
            hot: shard(root.join("hot"), Tier::Hot)?,
            cold: shard(cold, Tier::Cold)?,
            speech_only,
            glance_effort: glance_effort(),
            archive_search: Mutex::new(()),
            archive_looks: AtomicUsize::new(0),
            archive_searches: AtomicUsize::new(0),
        });
        let loaded = start.elapsed();
        let scan = projection.needs_raw_reconciliation()?;
        if scan {
            reconcile_raw_tiers(&projection.store)?;
        }
        // Never `eprintln!`: it panics on a closed stderr. A lost line is ignored.
        use std::io::Write as _;
        let _ = writeln!(
            std::io::stderr(),
            "projection_startup load_ms={} raw_scan={} raw_ms={}",
            loaded.as_millis(),
            scan,
            (start.elapsed() - loaded).as_millis()
        );
        Ok(projection)
    }

    // Every published v4 Hot index follows a completed raw migration.
    // Current indexers write episodes Cold. Check later Hot writes via the
    // source log, without reading the entire archive of 3 KiB vector blobs.
    // A restore or interrupted build without a trusted cut takes the full path.
    fn needs_raw_reconciliation(&self) -> Result<bool> {
        let state = self.hot.state.read().map_err(|_| unavailable())?;
        let Some(checkpoint) = &state.checkpoint else {
            return Ok(true);
        };
        self.store.read(|tx| {
            if state.shard.is_none() || !self.valid(tx, Tier::Hot, checkpoint)? {
                return Ok(true);
            }
            Ok(tx.sql().query_row(
                "SELECT EXISTS(SELECT 1 FROM projection_events e \
                 CROSS JOIN vector_items i ON i.seq=e.vector_seq \
                 CROSS JOIN vector_blobs b ON b.seq=i.seq \
                 WHERE e.tier='hot' AND e.id>?1 AND i.kind='episode' AND b.tier='hot')",
                [checkpoint.cursor.id],
                |r| r.get(0),
            )?)
        })
    }
    fn tier(&self, tier: Tier) -> &Shard {
        match tier {
            Tier::Hot => &self.hot,
            Tier::Cold => &self.cold,
        }
    }
    pub fn ready(&self, tier: Tier) -> bool {
        self.tier(tier).ready.load(Ordering::Acquire)
    }
    fn ours(&self, tx: &ReadTxn<'_>, tier: Tier, checkpoint: &Checkpoint) -> bool {
        checkpoint.format == PROJECTION_FORMAT
            && !checkpoint.building
            && checkpoint.db_uuid == tx.source_cut().db_uuid
            && checkpoint.signature == self.signature
            && checkpoint.tier == tier
    }
    fn valid(&self, tx: &ReadTxn<'_>, tier: Tier, checkpoint: &Checkpoint) -> Result<bool> {
        Ok(self.ours(tx, tier, checkpoint)
            && known(tx, tier, &checkpoint.cursor)?
            && match &checkpoint.pending {
                None => true,
                Some(pending) => {
                    known(tx, tier, pending)?
                        && pending.id >= checkpoint.cursor.id
                        && pending.id <= tx.fence(tier)?.id
                }
            })
    }
    fn caught_up(&self, tx: &ReadTxn<'_>, tier: Tier, state: &State) -> Result<bool> {
        if state.shard.is_none() {
            return Ok(false);
        }
        let Some(checkpoint) = state.checkpoint.as_ref() else {
            return Ok(false);
        };
        if !self.valid(tx, tier, checkpoint)? {
            return Ok(false);
        }
        let cut = tx.fence(tier)?;
        // A flushed checkpoint is searchable even before maintenance reclaims
        // its events. A pinned reader cannot see another reader's later ACK.
        Ok(checkpoint.cursor == cut && checkpoint.pending.is_none())
    }
    /// Applies what the snapshot has past the index's cursor, in memory: searches find it now,
    /// `Shard::save` makes it durable later. True when the index then stands at the snapshot.
    /// `saved` is that of `shard`, held since before the snapshot was opened: so the index is
    /// not ahead of the snapshot. A recall gives its `deadline`, a background step has none.
    fn sync(
        &self,
        tx: &ReadTxn<'_>,
        tier: Tier,
        shard: &Shard,
        saved: &mut Option<Checkpoint>,
        deadline: Option<Instant>,
    ) -> Result<bool> {
        check(deadline)?;
        let (native, mut checkpoint) = shard.current()?;
        if !self.valid(tx, tier, &checkpoint)? {
            return Err(unavailable());
        }
        let cut = tx.fence(tier)?;
        if checkpoint.cursor == cut && checkpoint.pending.is_none() {
            return Ok(true);
        }
        // Background pages yield to optimization every 256 points. Foreground
        // retains its existing bounded 512-event admission and never optimizes.
        let limit = if deadline.is_some() { FOREGROUND_EVENTS } else { BATCH };
        let mut query = tx.sql().prepare("SELECT id,nonce,generation,vector_seq FROM projection_events WHERE tier=? AND id>? AND \
            id<=? ORDER BY id LIMIT ?")?;
        let events = query
            .query_map(
                params![tier.as_str(), checkpoint.cursor.id, cut.id, limit + 1],
                |r| {
                    Ok((
                        EventFence {
                            id: r.get(0)?,
                            nonce: r.get(1)?,
                            generation: r.get(2)?,
                        },
                        r.get::<_, i64>(3)?,
                    ))
                },
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if events.is_empty() {
            return Err(unavailable());
        }
        if deadline.is_some() && events.len() > FOREGROUND_EVENTS {
            shard.lagging.store(true, Ordering::Release);
            return Err(Error::Unavailable(LAGGING));
        }
        let events = &events[..events.len().min(limit)];
        let through = events.last().unwrap().0.clone();
        // Durable intent BEFORE any point mutation: the library's files can hold a change long
        // before its save, and an older database put in place must not meet it unnoticed. The
        // cursor on disk stays the saved one, and an announcement is never taken back here.
        let mut intent = saved.clone().ok_or_else(unavailable)?;
        if intent.pending.as_ref().is_none_or(|p| p.id < through.id) {
            intent.pending = Some(through.clone());
            persist(&shard.path, &intent)?;
            *saved = Some(intent.clone());
        }
        let ids = events.iter().map(|v| v.1).collect::<BTreeSet<_>>();
        let ids = ids.into_iter().collect::<Vec<_>>();
        let mut chunks = ids.chunks(BATCH).peekable();
        let mut reader = speech_archive::Reader::default();
        while let Some(chunk) = chunks.next() {
            check(deadline)?;
            let batch = chunk.iter().copied().collect::<BTreeSet<_>>();
            let mut rows = rows(tx, tier, Some(&batch), None)?;
            if self.speech_only && tier == Tier::Cold {
                let mut kept = Vec::new();
                for row in rows {
                    if row.kind != "episode" || reader.keep(tx, &row.target)? {
                        kept.push(row);
                    }
                }
                rows = kept;
            }
            let present = rows.iter().map(|r| r.seq).collect::<BTreeSet<_>>();
            let gone = batch.difference(&present).map(|v| PointId::NumId(*v as u64)).collect();
            let points = points(tx, &rows)?;
            // All reading is done: searches wait only while memory changes.
            let mut state = shard.write(deadline)?;
            checkpoint.pending = intent.pending.clone();
            state.checkpoint = Some(checkpoint.clone());
            remove(&native, gone)?;
            upsert(&native, points)?;
            if chunks.peek().is_none() {
                checkpoint.cursor = through.clone();
                shard.lagging.store(false, Ordering::Release);
                checkpoint.pending = checkpoint.pending.filter(|p| p.id > through.id);
                state.checkpoint = Some(checkpoint.clone());
            }
            drop(state);
            shard.notify();
        }
        check(deadline)?;
        Ok(through == cut)
    }
    fn apply(&self, tier: Tier, shard: &Shard) -> Result<bool> {
        let mut saved = shard.saved.lock().map_err(|_| unavailable())?;
        let applied = self.store.read(|tx| self.sync(tx, tier, shard, &mut saved, None));
        drop(saved);
        shard.notify();
        applied
    }
    /// Whether a background step on `tier` is worth its save, `since` after its last one.
    /// Every save forces each segment of the shard to disk, however few points changed: with
    /// one new episode every couple of seconds the archive was saved without a break, and
    /// everything else waited for that disk; a recall that came with a change saved Hot itself.
    /// Changes therefore wait for a full batch or for `SAVE_EVERY`; unfinished or failed work
    /// continues at once. Answers do not change: a search applies what still waits before it
    /// reads. After a crash the changes since the last save are applied again.
    pub fn due(&self, tier: Tier, since: Duration) -> Result<bool> {
        if !self.ready(tier) {
            return Ok(true);
        }
        // The trial archive leaves the original archive's replay log intact.
        // Only events past this archive's last durable save need another save.
        let after = if self.speech_only && tier == Tier::Cold {
            self.cold.saved.lock().map_err(|_| unavailable())?.as_ref().ok_or_else(unavailable)?.cursor.id
        } else {
            i64::MIN
        };
        let waiting: usize = self.store.read(|tx| {
            Ok(tx.sql().query_row(
                "SELECT count(*) FROM (SELECT 1 FROM projection_events WHERE tier=? AND id>? LIMIT ?)",
                params![tier.as_str(), after, BATCH],
                |r| r.get(0),
            )?)
        })?;
        Ok(waiting >= BATCH || (waiting > 0 && since >= SAVE_EVERY))
    }
    /// Applies a batch of committed changes in memory, without the save `synchronize` ends with:
    /// the next recall finds them in place.
    pub fn follow(&self, tier: Tier) -> Result<bool> {
        let shard = self.tier(tier);
        let applied = self.apply(tier, shard);
        shard
            .ready
            .store(matches!(applied, Ok(true)), Ordering::Release);
        applied
    }
    /// One short background step. Large backlogs are never reported healthy-empty.
    pub fn synchronize(&self, tier: Tier) -> Result<bool> {
        self.synchronize_with(tier, optimize)
    }
    fn synchronize_with(
        &self,
        tier: Tier,
        maintenance: impl FnOnce(&EdgeShard) -> Result<bool>,
    ) -> Result<bool> {
        let shard = self.tier(tier);
        let _maintenance = shard.maintenance.lock().map_err(|_| unavailable())?;
        let result = self.apply(tier, shard).and_then(|ready| {
            let cursor = shard.save(false)?;
            // Only maintenance and rebuild acknowledge, serialized by the same
            // permit. A newer foreground cursor leaves its later events intact.
            // Never wait for the SQLite writer while holding a lock searches need.
            let dirty: bool = self.store.read(|tx| {
                Ok(tx.sql().query_row(
                    "SELECT EXISTS(SELECT 1 FROM projection_events WHERE tier=? AND id<=?)",
                    params![tier.as_str(), cursor.id],
                    |r| r.get(0),
                )?)
            })?;
            if dirty && !(self.speech_only && tier == Tier::Cold) {
                self.store.write(|writer| writer.acknowledge(tier, &cursor))?;
            }
            // Same-tier foreground reads/updates may use the native Arc during vendor
            // optimization. No SQL snapshot or lock of this shard survives this boundary.
            // The maintenance permit prevents rebuild from reusing its absolute path.
            let (native, _) = shard.current()?;
            if maintenance(&native)? {
                shard.save(true)?;
            }
            Ok(ready)
        });
        shard
            .ready
            .store(matches!(result, Ok(true)), Ordering::Release);
        result
    }
    /// Rebuild only this app-owned derived tier, in bounded source snapshots.
    /// No source writer or long WAL snapshot is held during Edge optimization.
    pub fn rebuild(&self, tier: Tier, stop: &AtomicBool) -> Result<()> {
        self.rebuild_with_rest(tier, stop, None, speech_archive::rest)
    }
    pub fn rebuild_with_recalls(&self, tier: Tier, stop: &AtomicBool, recalls: &AtomicUsize) -> Result<()> {
        let pacing = (self.speech_only && tier == Tier::Cold
            && std::env::var("MEMENTO_SPEECH_BUILD_YIELD").as_deref() == Ok("1"))
            .then(|| speech_archive::Pacing::new(recalls));
        self.rebuild_with_rest(tier, stop, pacing, speech_archive::rest)
    }
    fn rebuild_with_rest(&self, tier: Tier, stop: &AtomicBool, mut pacing: Option<speech_archive::Pacing<'_>>,
        rest: impl Fn(Duration, u32, &AtomicBool)) -> Result<()> {
        let target = self.tier(tier);
        let _maintenance = target.maintenance.lock().map_err(|_| unavailable())?;
        let mut saved = target.saved.lock().map_err(|_| unavailable())?;
        let mut state = target.state.write().map_err(|_| unavailable())?;
        target.ready.store(false, Ordering::Release);
        target.notify();
        let staging = target.path.with_file_name(format!(
            "{}.building-{}",
            tier.as_str(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::DirBuilder::new().mode(0o700).create(&staging)?;
        let result = (|| {
            let (source, fence) = self
                .store
                .read(|tx| Ok((tx.source_cut().clone(), tx.fence(tier)?)))?;
            let shard = Arc::new(edge(EdgeShard::new(&staging.join("edge"), config_for(tier)))?);
            indices(&shard)?;
            let mut checkpoint = Checkpoint {
                format: PROJECTION_FORMAT,
                db_uuid: source.db_uuid,
                signature: self.signature.clone(),
                tier,
                cursor: fence,
                pending: None,
                building: true,
            };
            persist(&staging, &checkpoint)?;
            let mut after = None;
            let mut reader = speech_archive::Reader::default();
            let speech = self.speech_only && tier == Tier::Cold;
            let ratio = if speech && pacing.is_none() { speech_archive::rest_ratio() } else { 0 };
            loop {
                let mut budget = Duration::from_secs(5);
                if let Some(pace) = &mut pacing {
                    pace.give_way(stop, &mut budget);
                }
                if stop.load(Ordering::Acquire) {
                    return Err(unavailable());
                }
                let started = (ratio > 0).then(Instant::now);
                let (next, changed) = self.store.read(|tx| {
                    if speech {
                        let (ids, next) = reader.page(tx, after)?;
                        if ids.is_empty() {
                            return Ok((next, false));
                        }
                        let batch = rows(tx, tier, Some(&ids), None)?;
                        upsert(&shard, points(tx, &batch)?)?;
                        if let Some(pace) = &mut pacing {
                            pace.kept += batch.len();
                        }
                        return Ok((next, !batch.is_empty()));
                    }
                    let batch = rows(tx, tier, None, after)?;
                    upsert(&shard, points(tx, &batch)?)?;
                    Ok((batch.last().map(|r| r.seq), true))
                })?;
                match next {
                    None => break,
                    Some(seq) => {
                        after = Some(seq);
                        if let Some(pace) = &mut pacing {
                            if changed {
                                pace.give_way(stop, &mut budget);
                            }
                            pace.report("scan", reader.scanned, std::io::stderr());
                        }
                        if stop.load(Ordering::Acquire) {
                            return Err(unavailable());
                        }
                        if changed && optimize(&shard)? {
                            edge(shard.flush())?;
                        }
                        if let Some(started) = started {
                            rest(started.elapsed(), ratio, stop);
                        }
                    }
                }
            }
            if stop.load(Ordering::Acquire) {
                return Err(unavailable());
            }
            finish_build(&shard, &staging, &mut checkpoint)?;
            let staged = Shard::new(staging.clone(), Some(shard), Some(checkpoint));
            loop {
                if stop.load(Ordering::Acquire) {
                    return Err(unavailable());
                }
                let synced = self.apply(tier, &staged)?;
                staged.save(false)?;
                if let Some(pace) = &mut pacing {
                    pace.report("replay", reader.scanned, std::io::stderr());
                }
                if stop.load(Ordering::Acquire) {
                    return Err(unavailable());
                }
                if optimize(&staged.current()?.0)? {
                    staged.save(true)?;
                }
                if synced {
                    break;
                }
            }
            let final_checkpoint = staged.current()?.1;
            drop(staged);
            state.shard = None;
            let retired = target.path.with_file_name(format!(
                "{}.retired-{}",
                tier.as_str(),
                uuid::Uuid::new_v4().simple()
            ));
            if target.path.exists() {
                std::fs::rename(&target.path, &retired)?;
            }
            std::fs::rename(&staging, &target.path)?;
            File::open(target.path.parent().unwrap())?.sync_all()?;
            state.shard = Some(Arc::new(edge(EdgeShard::load(
                &target.path.join("edge"),
                if self.speech_only && tier == Tier::Cold { pool_override(cold_threads(tier)) } else { None },
            ))?));
            *saved = Some(final_checkpoint.clone());
            state.checkpoint = Some(final_checkpoint.clone());
            if !(self.speech_only && tier == Tier::Cold) {
                self.store.write(|writer| writer.acknowledge(tier, &final_checkpoint.cursor))?;
            }
            target.lagging.store(false, Ordering::Release);
            target.ready.store(true, Ordering::Release);
            if retired.exists() {
                std::fs::remove_dir_all(retired)?;
            }
            Ok(())
        })();
        if result.is_err() && staging.exists() {
            std::fs::remove_dir_all(&staging)?;
        }
        drop(state);
        drop(saved);
        target.notify();
        result
    }
    fn guards(&self, tiers: &[Tier], deadline: Instant) -> Result<Vec<RwLockReadGuard<'_, State>>> {
        let guard = |tier: &Tier| self.tier(*tier).read_until(deadline, *tier == Tier::Cold);
        tiers.iter().map(guard).collect()
    }
    fn notify(&self, tiers: &[Tier]) {
        tiers.iter().for_each(|tier| self.tier(*tier).notify());
    }
    /// Runs `work` on a snapshot with the indexes of `tiers` (the archive before Hot) at that
    /// snapshot; each stands still until its guard is dropped. An index that is there already
    /// is used at once, also while it is being saved. One that is behind is caught up first.
    fn at_one_cut<'s, T>(
        &'s self,
        tiers: &[Tier],
        deadline: Instant,
        behind_ok: bool,
        timing: &mut SnapshotTiming,
        work: impl FnOnce(&ReadTxn<'_>, Vec<RwLockReadGuard<'s, State>>) -> Result<T>,
    ) -> Result<T> {
        check(Some(deadline))?;
        // Shared read guards, so concurrent recall requests search in parallel.
        let at = Instant::now();
        let guards = self.guards(tiers, deadline);
        timing.hot_lock = at.elapsed();
        timing.index_failed = guards.is_err();
        let mut waiting = Some((guards?, work));
        let at = Instant::now();
        // SQL inside the cut is interrupted at the request deadline as well.
        let done = self.store.read_until(deadline, |tx| {
            timing.open = at.elapsed();
            let at = Instant::now();
            for (tier, state) in tiers.iter().zip(&waiting.as_ref().unwrap().0) {
                if !self.caught_up(tx, *tier, state)? {
                    return Ok(None);
                }
                self.tier(*tier).ready.store(true, Ordering::Release);
            }
            timing.hot_sync = at.elapsed();
            let (guards, work) = waiting.take().unwrap();
            work(tx, guards).map(Some)
        })?;
        let value = match waiting {
            None => done.unwrap(),
            Some((guards, work)) => {
                drop(guards);
                self.notify(tiers);
                self.at_new_cut(tiers, deadline, behind_ok, timing, work)?
            }
        };
        check(Some(deadline))?;
        Ok(value)
    }
    /// `at_one_cut` for an index that is behind. It can have moved past the first snapshot by
    /// now, but it stands still while `saved` is held: a snapshot opened then has all it holds.
    fn at_new_cut<'s, T>(
        &'s self,
        tiers: &[Tier],
        deadline: Instant,
        behind_ok: bool,
        timing: &mut SnapshotTiming,
        work: impl FnOnce(&ReadTxn<'_>, Vec<RwLockReadGuard<'s, State>>) -> Result<T>,
    ) -> Result<T> {
        let at = Instant::now();
        let hold = |tier: &Tier| self.tier(*tier).saved_until(deadline, *tier == Tier::Cold);
        let saved = tiers.iter().map(hold).collect::<Result<Vec<_>>>();
        timing.hot_sync = at.elapsed();
        timing.index_failed = saved.is_err();
        let mut saved = saved?;
        self.store.read_until(deadline, |tx| {
            let caught_up = (|| {
                for (tier, saved) in tiers.iter().zip(&mut saved) {
                    let shard = self.tier(*tier);
                    let cursor = || shard.current().ok().map(|(_, checkpoint)| checkpoint.cursor.id);
                    let before = cursor();
                    let synced = self.sync(tx, *tier, shard, saved, Some(deadline));
                    shard
                        .ready
                        .store(matches!(synced, Ok(true)), Ordering::Release);
                    timing.caught_up |= cursor() != before;
                    let synced = synced.and_then(|all| if all { Ok(()) } else { Err(unavailable()) });
                    behind(synced, behind_ok, timing)?;
                }
                self.guards(tiers, deadline)
            })();
            timing.hot_sync = at.elapsed();
            timing.index_failed = caught_up.is_err();
            let guards = caught_up?;
            drop(saved);
            self.notify(tiers);
            work(tx, guards)
        })
    }
    /// Own every required Hot hit before releasing Hot. The same SQLite read
    /// transaction remains pinned through finish.
    pub fn snapshot_hot_until<H, T>(
        &self,
        deadline: Instant,
        collect_hot: impl FnOnce(&ReadTxn<'_>, &SearchView<'_>) -> Result<H>,
        finish: impl FnOnce(&ReadTxn<'_>, H) -> Result<T>,
    ) -> Result<T> {
        self.snapshot_hot_timed(
            deadline,
            false,
            &mut SnapshotTiming::default(),
            collect_hot,
            finish,
        )
    }
    /// `snapshot_hot_until` that also records lock, open and sync wall time, even on error.
    /// With `behind_ok`, an index whose backlog exceeds the foreground admission (`LAGGING`)
    /// is searched as last synchronized instead of failing, and `timing.behind` is set: its
    /// hits can miss rows written since, and can name rows changed since, so the caller must
    /// revalidate every hit live and label the result partial. Every other sync failure
    /// (invalid checkpoint, rebuild, deadline) still fails the snapshot.
    pub fn snapshot_hot_timed<H, T>(
        &self,
        deadline: Instant,
        behind_ok: bool,
        timing: &mut SnapshotTiming,
        collect_hot: impl FnOnce(&ReadTxn<'_>, &SearchView<'_>) -> Result<H>,
        finish: impl FnOnce(&ReadTxn<'_>, H) -> Result<T>,
    ) -> Result<T> {
        self.at_one_cut(&[Tier::Hot], deadline, behind_ok, timing, |tx, mut guards| {
            let guard = guards.remove(0);
            let owned_hot = {
                let hot_view = SearchView {
                    hot: guard.shard.as_deref(),
                    cold: None,
                    deadline,
                };
                collect_hot(tx, &hot_view)?
            };
            // The borrowed view is gone; no Hot handle escapes in the owned hits.
            drop(guard);
            self.hot.notify();
            finish(tx, owned_hot)
        })
    }
    /// Only a refused catch-up is retried. Neither callback has run at that point.
    pub fn recall_hot<H, T>(
        &self,
        deadline: Instant,
        automatic: bool,
        lag: Option<&LagWait>,
        timing: &mut SnapshotTiming,
        collect: impl FnOnce(&ReadTxn<'_>, &SearchView<'_>) -> Result<H>,
        finish: impl FnOnce(&ReadTxn<'_>, H) -> Result<T>,
    ) -> Result<T> {
        let Some(lag) = lag.filter(|_| !automatic) else {
            return self.snapshot_hot_timed(deadline, automatic, timing, collect, finish);
        };
        let (mut collect, mut finish) = (Some(collect), Some(finish));
        let start = Instant::now();
        let mut partial = false;
        loop {
            let prior = start.elapsed();
            let result = self.snapshot_hot_timed(deadline, partial, timing,
                |tx, view| collect.take().unwrap()(tx, view),
                |tx, hits| finish.take().unwrap()(tx, hits));
            timing.hot_sync += prior;
            if collect.is_none() || !matches!(result, Err(Error::Unavailable(LAGGING))) {
                return result;
            }
            partial = !lag.retry(&self.hot, deadline)?;
        }
    }
    /// What the active index holds of the vectors `seqs`: in memory, where the database has each on
    /// a page of its own. `None` when the index stays busy until `until`, or has not applied all of
    /// the caller's snapshot. It may have applied more: a vector is written once for one version of
    /// a memory and can only stop being current, so one that is current here was current in the
    /// snapshot, and is the same.
    pub fn indexed(&self, tx: &ReadTxn<'_>, seqs: &[i64], until: Instant) -> Option<Indexed> {
        let state = self.hot.read_until(until, false).ok()?;
        let found = (|| {
            let (shard, checkpoint) = (state.shard.as_ref()?, state.checkpoint.as_ref()?);
            let cut = tx.fence(Tier::Hot).ok()?;
            if !self.ours(tx, Tier::Hot, checkpoint) || checkpoint.pending.is_some() || checkpoint.cursor.id < cut.id {
                return None;
            }
            let ids = seqs.iter().map(|seq| PointId::NumId(*seq as u64)).collect();
            let request = RetrieveRequestBuilder::new(ids).with_vector(WithVector::Bool(true)).build();
            let points = shard.retrieve(request).ok()?.into_iter().filter_map(IndexedPoint::read);
            Some(Indexed { points: points.map(|p| (p.row.seq, p)).collect(), exact: checkpoint.cursor == cut })
        })();
        drop(state);
        self.hot.notify();
        found
    }
    /// Searches the archive's raw passages until `until`, on a thread and snapshot of its own:
    /// one search reads tens of thousands of places on disk, which can take a minute or more.
    /// Whoever collected Hot hits before this call misses nothing that moved to the archive
    /// since. The answer is that of one full search whenever that ends in time; quick looks
    /// before it are what a slow disk still finds. One step runs at a time, whoever it is for,
    /// and first looks go before every deeper one: several questions at once all get what a
    /// quick look finds before the disk is spent on one of them. A search that had its first
    /// turn longer than `share` ago stops between two steps while another one is under way; one
    /// that is alone goes on. One that has found something ends at `enough`; only one that has found
    /// nothing yet gets all its time. A step starts only while the time the previous one took is
    /// left, so an abandoned search is at most one step long. Archive changes wait for that step,
    /// recalls do not.
    pub fn search_archive(
        self: &Arc<Self>,
        vector: &[f32; 768],
        limit: usize,
        pool: Pool,
        until: Instant,
        enough: Instant,
        share: Duration,
    ) -> ArchiveSearch {
        self.search_archive_with_wait(vector, limit, pool, until, enough, share, None)
    }
    pub fn search_archive_with_wait(
        self: &Arc<Self>, vector: &[f32; 768], limit: usize, pool: Pool,
        until: Instant, enough: Instant, share: Duration, lag: Option<Arc<LagWait>>,
    ) -> ArchiveSearch {
        self.archive_thread(vector, limit, pool, until, enough.min(until), share, false, lag)
    }
    /// One quick look at the archive as it stands, for a caller that reads and checks every hit
    /// itself: neither a catch-up nor a second step is waited for.
    pub fn glance_archive(
        self: &Arc<Self>,
        vector: &[f32; 768],
        limit: usize,
        pool: Pool,
        until: Instant,
    ) -> ArchiveSearch {
        self.archive_thread(vector, limit, pool, until, until, Duration::MAX, true, None)
    }
    fn archive_thread(
        self: &Arc<Self>,
        vector: &[f32; 768],
        limit: usize,
        pool: Pool,
        until: Instant,
        enough: Instant,
        share: Duration,
        glance: bool,
        lag: Option<Arc<LagWait>>,
    ) -> ArchiveSearch {
        let (found, steps) = mpsc::channel();
        let (projection, vector) = (self.clone(), *vector);
        // Without a thread `found` is dropped with the closure: nothing found.
        let _ = std::thread::Builder::new()
            .name("memento-archive-search".into())
            .spawn(move || {
                let searched = loop {
                    let result = projection.archive_steps(&vector, limit, pool, until, enough, share, glance, &found);
                    let Some(wait) = &lag else { break result };
                    if !matches!(result, Err(Error::Unavailable(LAGGING))) {
                        break result;
                    }
                    match wait.retry(&projection.cold, until) {
                        Ok(true) => continue,
                        Ok(false) => break result,
                        Err(error) => break Err(error),
                    }
                };
                if let Err(error) = searched {
                    let _ = found.send(Err(error));
                }
            });
        ArchiveSearch { steps, until, enough }
    }
    fn archive_turn(&self, until: Instant, first: bool) -> Result<MutexGuard<'_, ()>> {
        let _waiting = first.then(|| Counted::one(&self.archive_looks));
        loop {
            if !first && self.archive_looks.load(Ordering::Acquire) > 0 {
                check(Some(until))?;
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            match self.archive_search.try_lock() {
                Ok(turn) => return Ok(turn),
                // The lock guards no data that a failed search could have left half written.
                Err(TryLockError::Poisoned(turn)) => return Ok(turn.into_inner()),
                Err(TryLockError::WouldBlock) => {
                    check(Some(until))?;
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        }
    }
    fn archive_steps(
        &self,
        vector: &[f32; 768],
        limit: usize,
        pool: Pool,
        until: Instant,
        enough: Instant,
        share: Duration,
        glance: bool,
        found: &mpsc::Sender<Result<(Vec<SearchHit>, bool)>>,
    ) -> Result<()> {
        let _under_way = (!glance).then(|| Counted::one(&self.archive_searches));
        let mut turn = Some(self.archive_turn(until, true)?);
        let begun = Instant::now();
        let full = if glance { self.glance_effort } else { hnsw_ef() };
        let mut took = Duration::ZERO;
        let mut best = Vec::new();
        for effort in QUICK_EFFORTS.into_iter().filter(|e| !glance && *e < full).chain([full]) {
            let first = turn.is_some();
            let end = if best.is_empty() { until } else { enough };
            let _turn = match turn.take() {
                Some(turn) => turn,
                None => self.archive_turn(end, false)?,
            };
            let at = Instant::now();
            let others = self.archive_searches.load(Ordering::Acquire) > 1;
            if !first && (at + took >= end || others && begun.elapsed() >= share) {
                break;
            }
            // Nothing new. Refused when the caller has gone while this search waited its turn.
            if found.send(Ok((best.clone(), false))).is_err() {
                break;
            }
            // Later looks take the archive as it stands: what their caller asked about is in it.
            let state = if first && !glance {
                self.current_archive(until)?
            } else {
                self.cold.read_until(end, true)?
            };
            let view = SearchView {
                hot: None,
                cold: state.shard.as_deref(),
                deadline: until,
            };
            let last = effort == full;
            let limit = if last && !glance { limit } else { limit.min(effort) };
            let hits = view.search_effort(Tier::Cold, vector, limit, effort, "episode", pool, None, None, None);
            took = at.elapsed();
            drop(state);
            self.cold.notify();
            best = hits?;
            if found.send(Ok((best.clone(), last))).is_err() || last {
                break;
            }
        }
        Ok(())
    }
    /// The archive index with everything committed before this call.
    fn current_archive(&self, until: Instant) -> Result<RwLockReadGuard<'_, State>> {
        let mut unused = SnapshotTiming::default();
        self.at_one_cut(&[Tier::Cold], until, false, &mut unused, |_, mut guards| Ok(guards.remove(0)))
    }
    /// Encode query BEFORE calling this method. Hydration uses this same pinned cut.
    pub fn snapshot<T>(
        &self,
        hot: bool,
        cold: bool,
        apply: impl FnOnce(&ReadTxn<'_>, &SearchView<'_>) -> Result<T>,
    ) -> Result<T> {
        self.snapshot_until(hot, cold, Instant::now() + Duration::from_secs(2), apply)
    }
    /// The caller carries its existing request deadline, including encoding time.
    /// Different foreground/deep/archive paths must not inherit an artificial common ceiling.
    pub fn snapshot_until<T>(
        &self,
        hot: bool,
        cold: bool,
        deadline: Instant,
        apply: impl FnOnce(&ReadTxn<'_>, &SearchView<'_>) -> Result<T>,
    ) -> Result<T> {
        // Fixed cold->hot ordering. A cold build never monopolizes the hot lock.
        let mut tiers = Vec::new();
        tiers.extend(cold.then_some(Tier::Cold));
        tiers.extend(hot.then_some(Tier::Hot));
        let mut unused = SnapshotTiming::default();
        self.at_one_cut(&tiers, deadline, false, &mut unused, |tx, guards| {
            let shard = |tier| {
                let at = tiers.iter().position(|t| *t == tier)?;
                guards[at].shard.as_deref()
            };
            let view = SearchView {
                hot: shard(Tier::Hot),
                cold: shard(Tier::Cold),
                deadline,
            };
            let value = apply(tx, &view);
            drop(guards);
            self.notify(&tiers);
            value
        })
    }
}
impl Projection {
    /// The authority this projection derives from.
    pub fn store(&self) -> &Arc<Store> {
        &self.store
    }
}
impl SearchView<'_> {
    pub fn search(
        &self,
        tier: Tier,
        vector: &[f32; 768],
        limit: usize,
        kind: &str,
        pool: Pool,
        scope: Option<&str>,
        memory_type: Option<&str>,
    ) -> Result<Vec<SearchHit>> {
        self.search_within(tier, vector, limit, kind, pool, scope, memory_type, None)
    }
    /// Same exact search, optionally restricted to caller-selected point IDs
    /// from the pinned authority snapshot (e.g. a stored-memory period).
    pub fn search_within(
        &self,
        tier: Tier,
        vector: &[f32; 768],
        limit: usize,
        kind: &str,
        pool: Pool,
        scope: Option<&str>,
        memory_type: Option<&str>,
        points: Option<&[u64]>,
    ) -> Result<Vec<SearchHit>> {
        self.search_effort(tier, vector, limit, hnsw_ef(), kind, pool, scope, memory_type, points)
    }
    fn search_effort(
        &self,
        tier: Tier,
        vector: &[f32; 768],
        limit: usize,
        effort: usize,
        kind: &str,
        pool: Pool,
        scope: Option<&str>,
        memory_type: Option<&str>,
        points: Option<&[u64]>,
    ) -> Result<Vec<SearchHit>> {
        check(Some(self.deadline))?;
        if limit == 0 || points.is_some_and(<[u64]>::is_empty) {
            return Ok(Vec::new());
        }
        if !vector.iter().all(|v| v.is_finite()) || vector.iter().all(|v| *v == 0.0) {
            return Err(Error::Validation("Query vector must be finite and nonzero"));
        }
        let shard = match tier {
            Tier::Hot => self.hot,
            Tier::Cold => self.cold,
        }
        .ok_or_else(unavailable)?;
        let mut must = vec![
            json!({"key":"current","match":{"value":true}}),
            json!({"key":"kind","match":{"value":kind}}),
            json!({"key":pool.field(),"match":{"value":true}}),
        ];
        if let Some(scope) = scope {
            if !["personal", "professional"].contains(&scope) {
                return Err(Error::Validation("Invalid memory scope"));
            }
            must.push(json!({"key":scope,"match":{"value":true}}));
        }
        if let Some(kind) = memory_type {
            must.push(json!({"key":"type","match":{"value":kind}}));
        }
        if let Some(points) = points {
            must.push(json!({"has_id":points}));
        }
        let filter: Filter = serde_json::from_value(json!({"must":must}))?;
        let request = QueryRequestBuilder::new(limit)
            .filter(filter)
            .params(SearchParams {
                hnsw_ef: Some(effort),
                exact: false,
                acorn: Some(AcornSearchParams {
                    enable: true,
                    max_selectivity: Some(0.8.into()),
                }),
                ..Default::default()
            })
            .with_payload(true.into())
            .query(ScoringQuery::Vector(QueryEnum::Nearest(NamedQuery::new(
                VectorInternal::from(vector.to_vec()),
                DEFAULT_VECTOR_NAME.to_string(),
            ))))
            .build();
        let points = edge(shard.query(request))?;
        check(Some(self.deadline))?;
        points
            .into_iter()
            .map(|p| {
                let PointId::NumId(id) = p.id else {
                    return Err(unavailable());
                };
                let payload = p.payload.ok_or_else(unavailable)?;
                let value = serde_json::to_value(payload)?;
                Ok(SearchHit {
                    seq: id as i64,
                    target: value["target"].as_str().ok_or_else(unavailable)?.into(),
                    kind: value["kind"].as_str().ok_or_else(unavailable)?.into(),
                    version: value["version"].as_i64().ok_or_else(unavailable)?,
                    cosine: p.score,
                    memory_type: value["type"].as_str().filter(|v| !v.is_empty()).map(str::to_owned),
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod pagination_tests;

#[cfg(test)]
mod recovery_tests {
    use super::*;
    use memento_core::{VectorKind, VectorWrite};
    use std::os::unix::fs::PermissionsExt;
    fn fixture() -> (tempfile::TempDir, Arc<Store>, Arc<Projection>) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let store = Store::open(dir.path()).unwrap();
        let projection = Projection::open(store.clone(), ModelSignature::pinned()).unwrap();
        (dir, store, projection)
    }
    fn add(store: &Store, id: &str, seq: i64, cos: f32) {
        store
            .write(|tx| {
                tx.sql().execute("INSERT INTO graph_commits SELECT 'test','test','{}','{}','test','test','2026' WHERE NOT \
                    EXISTS(SELECT 1 FROM graph_commits WHERE id='test')", [])?;
                tx.sql().execute("INSERT INTO node_versions VALUES(?,1,'test','person','A recorded \
                    person','active',NULL,NULL,NULL,0,'[\"personal\"]')", [id])?;
                let mut v = [0.; 768];
                v[0] = cos;
                v[1] = (1. - cos * cos).sqrt();
                tx.put_vector(&VectorWrite {
                    seq,
                    target: id.into(),
                    kind: VectorKind::Node,
                    version: 1,
                    current: true,
                    tier: Tier::Hot,
                    embedding: F32Blob::from_values(&v)?,
                })?;
                Ok(())
            })
            .unwrap()
    }
    #[test]
    fn raw_scan_requires_an_untrusted_checkpoint_or_pending_hot_episode() {
        let (_dir, store, index) = fixture();
        assert!(index.needs_raw_reconciliation().unwrap());
        add(&store, "first", 1, 1.);
        index.rebuild(Tier::Hot, &AtomicBool::new(false)).unwrap();
        drop(index);
        let index = Projection::open(store.clone(), ModelSignature::pinned()).unwrap();
        assert!(!index.needs_raw_reconciliation().unwrap());
        add(&store, "second", 2, 0.5);
        assert!(!index.needs_raw_reconciliation().unwrap());
        store
            .write(|tx| {
                tx.sql()
                    .execute("UPDATE vector_items SET kind='episode' WHERE seq=2", [])?;
                tx.touch_vector(2, Tier::Hot)?;
                Ok(())
            })
            .unwrap();
        assert!(index.needs_raw_reconciliation().unwrap());
        drop(index);
        let index = Projection::open(store.clone(), ModelSignature::pinned()).unwrap();
        assert!(!index.needs_raw_reconciliation().unwrap());
        store
            .read(|tx| {
                let tier: String =
                    tx.sql()
                        .query_row("SELECT tier FROM vector_blobs WHERE seq=2", [], |r| {
                            r.get(0)
                        })?;
                assert_eq!(tier, "cold");
                Ok(())
            })
            .unwrap();
        index
            .hot
            .state
            .write()
            .unwrap()
            .checkpoint
            .as_mut()
            .unwrap()
            .cursor
            .nonce
            .push('x');
        assert!(index.needs_raw_reconciliation().unwrap());
    }
    fn top(index: &Projection) -> Result<String> {
        index.snapshot(true, false, |_, view| {
            let mut q = [0.; 768];
            q[0] = 1.;
            Ok(view.search(
                Tier::Hot,
                &q,
                1,
                "node",
                Pool::Ordinary,
                Some("personal"),
                None,
            )?[0]
                .target
                .clone())
        })
    }
    fn accepted_but_unpublished(index: &Projection) {
        let mut state = index.hot.state.write().unwrap();
        index
            .store
            .read(|tx| {
                let through = tx.fence(Tier::Hot)?;
                let mut checkpoint = state.checkpoint.clone().unwrap();
                checkpoint.pending = Some(through);
                persist(&index.hot.path, &checkpoint)?;
                state.checkpoint = Some(checkpoint);
                let all = rows(tx, Tier::Hot, None, None)?;
                upsert(state.shard.as_ref().unwrap(), points(tx, &all)?)?;
                edge(state.shard.as_ref().unwrap().flush())?;
                Ok(())
            })
            .unwrap()
    }
    #[test]
    fn accepted_mutation_with_durable_intent_replays_after_reopen() {
        let (_dir, store, index) = fixture();
        add(&store, "old", 1, 0.7);
        index.rebuild(Tier::Hot, &AtomicBool::new(false)).unwrap();
        add(&store, "new", 2, 0.9);
        accepted_but_unpublished(&index);
        drop(index);
        let index = Projection::open(store.clone(), ModelSignature::pinned()).unwrap();
        assert_eq!(top(&index).unwrap(), "new");
        assert!(index.synchronize(Tier::Hot).unwrap());
        let cp = load_checkpoint(&index.hot.path).unwrap().unwrap();
        assert!(cp.pending.is_none());
        assert!(
            store
                .read(|tx| Ok(tx.dirty(Tier::Hot, i64::MAX)?.is_empty()))
                .unwrap()
        );
    }
    #[test]
    fn older_sqlite_restore_rejects_unknown_pending_timeline_and_rebuilds() {
        let (dir, store, index) = fixture();
        add(&store, "old", 1, 0.7);
        index.rebuild(Tier::Hot, &AtomicBool::new(false)).unwrap();
        let backup = dir.path().join("before.sqlite");
        store
            .read(|tx| {
                tx.sql().backup("main", &backup, None)?;
                Ok(())
            })
            .unwrap();
        add(&store, "future", 2, 0.9);
        accepted_but_unpublished(&index);
        drop(index);
        drop(store);
        for suffix in ["-wal", "-shm"] {
            let p = dir.path().join(format!("memory.sqlite{suffix}"));
            if p.exists() {
                std::fs::remove_file(p).unwrap()
            }
        }
        std::fs::rename(&backup, dir.path().join("memory.sqlite")).unwrap();
        let store = Store::open(dir.path()).unwrap();
        let index = Projection::open(store, ModelSignature::pinned()).unwrap();
        assert!(top(&index).is_err());
        index.rebuild(Tier::Hot, &AtomicBool::new(false)).unwrap();
        assert_eq!(top(&index).unwrap(), "old");
    }
    #[test]
    fn foreground_sync_sees_new_rows_while_sql_writer_is_busy() {
        let (_dir, store, index) = fixture();
        add(&store, "old", 1, 0.7);
        index.rebuild(Tier::Hot, &AtomicBool::new(false)).unwrap();
        add(&store, "new", 2, 0.9);
        std::thread::scope(|scope| {
            let (done, ready) = std::sync::mpsc::channel();
            store.write(|_| {
                let index = &index;
                scope.spawn(move || {
                    let hits = (top(index), top(index));
                    done.send(hits).unwrap();
                });
                let (first, next) = ready.recv_timeout(Duration::from_secs(3)).unwrap();
                assert_eq!(first?, "new");
                assert_eq!(next?, "new");
                Ok(())
            }).unwrap();
        });
        let dirty = || store.read(|tx| Ok(!tx.dirty(Tier::Hot, i64::MAX)?.is_empty())).unwrap();
        assert!(dirty());
        assert!(index.synchronize(Tier::Hot).unwrap());
        assert!(!dirty());
    }
    // The archive's save forces every segment to disk, so its background step waits for a
    // full batch or a minute; a search must not notice.
    #[test]
    fn few_changes_wait_for_a_save_but_not_for_a_search() {
        let (_dir, store, index) = fixture();
        let second = Duration::from_secs(1);
        assert!(index.due(Tier::Hot, Duration::ZERO).unwrap(), "nothing built yet");
        add(&store, "old", 1, 0.5);
        index.rebuild(Tier::Hot, &AtomicBool::new(false)).unwrap();
        assert!(!index.due(Tier::Hot, SAVE_EVERY).unwrap(), "nothing to save");
        add(&store, "new", 2, 0.6);
        assert!(!index.due(Tier::Hot, SAVE_EVERY - second).unwrap());
        assert!(index.due(Tier::Hot, SAVE_EVERY).unwrap());
        assert_eq!(top(&index).unwrap(), "new", "a search applies what waits");
        assert!(index.synchronize(Tier::Hot).unwrap());
        assert!(!index.due(Tier::Hot, SAVE_EVERY).unwrap());
        for i in 0..BATCH as i64 {
            assert!(!index.due(Tier::Hot, Duration::ZERO).unwrap(), "{i} changes wait");
            add(&store, &format!("n{i}"), 10 + i, 0.1);
        }
        assert!(index.due(Tier::Hot, Duration::ZERO).unwrap(), "a full batch");
        add(&store, "last", 1000, 0.9);
        assert!(!index.synchronize(Tier::Hot).unwrap(), "one change is left");
        assert!(index.due(Tier::Hot, Duration::ZERO).unwrap(), "unfinished work continues");
        assert!(index.synchronize(Tier::Hot).unwrap());
        assert_eq!(top(&index).unwrap(), "last");
        index.hot.ready.store(false, Ordering::Release);
        assert!(index.due(Tier::Hot, Duration::ZERO).unwrap(), "a failed step is repaired");
    }
    #[test]
    fn durable_index_cursor_before_sql_ack_is_reconciled_without_empty_result() {
        let (_dir, store, index) = fixture();
        add(&store, "old", 1, 0.7);
        index.rebuild(Tier::Hot, &AtomicBool::new(false)).unwrap();
        add(&store, "new", 2, 0.9);
        assert!(index.apply(Tier::Hot, &index.hot).unwrap());
        index.hot.save(false).unwrap();
        assert!(
            !store
                .read(|tx| Ok(tx.dirty(Tier::Hot, i64::MAX)?.is_empty()))
                .unwrap()
        );
        drop(index);
        let index = Projection::open(store.clone(), ModelSignature::pinned()).unwrap();
        assert_eq!(top(&index).unwrap(), "new");
        assert!(index.synchronize(Tier::Hot).unwrap());
        assert!(
            store
                .read(|tx| Ok(tx.dirty(Tier::Hot, i64::MAX)?.is_empty()))
                .unwrap()
        );
    }
    #[test]
    fn legacy_profile_checkpoint_rebuild_preserves_authority_and_fp32() {
        let (_dir, store, index) = fixture();
        add(&store, "old", 1, 0.7);
        index.rebuild(Tier::Hot, &AtomicBool::new(false)).unwrap();
        let before = store
            .read(|tx| {
                Ok((
                    tx.source_cut().clone(),
                    tx.sql().query_row(
                        "SELECT embedding,current,generation FROM vector_blobs WHERE seq=1",
                        [],
                        |r| {
                            Ok((
                                r.get::<_, Vec<u8>>(0)?,
                                r.get::<_, i64>(1)?,
                                r.get::<_, i64>(2)?,
                            ))
                        },
                    )?,
                ))
            })
            .unwrap();
        let mut legacy = load_checkpoint(&index.hot.path).unwrap().unwrap();
        legacy.format = 2;
        persist(&index.hot.path, &legacy).unwrap();
        drop(index);
        let index = Projection::open(store.clone(), ModelSignature::pinned()).unwrap();
        assert!(index.hot.state.read().unwrap().shard.is_none());
        assert!(!index.ready(Tier::Hot));
        assert!(top(&index).is_err(), "legacy cache was falsely ready");
        index.rebuild(Tier::Hot, &AtomicBool::new(false)).unwrap();
        assert_eq!(top(&index).unwrap(), "old");
        assert_eq!(
            load_checkpoint(&index.hot.path).unwrap().unwrap().format,
            PROJECTION_FORMAT
        );
        let after = store
            .read(|tx| {
                Ok((
                    tx.source_cut().clone(),
                    tx.sql().query_row(
                        "SELECT embedding,current,generation FROM vector_blobs WHERE seq=1",
                        [],
                        |r| {
                            Ok((
                                r.get::<_, Vec<u8>>(0)?,
                                r.get::<_, i64>(1)?,
                                r.get::<_, i64>(2)?,
                            ))
                        },
                    )?,
                ))
            })
            .unwrap();
        assert_eq!(after, before, "derived profile upgrade changed authority");
    }
    #[test]
    fn background_optimization_releases_foreground_and_serializes_rebuild_path() {
        use std::sync::mpsc;
        let (_dir, store, index) = fixture();
        add(&store, "old", 1, 0.7);
        index.rebuild(Tier::Hot, &AtomicBool::new(false)).unwrap();
        let native = index.hot.state.read().unwrap().shard.clone().unwrap();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let background = {
            let index = index.clone();
            std::thread::spawn(move || {
                index.synchronize_with(Tier::Hot, |shard| {
                    entered_tx.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                    optimize(shard)
                })
            })
        };
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(index.hot.maintenance.try_lock().is_err());
        assert!(
            index.hot.state.try_write().is_ok(),
            "State held during native maintenance"
        );
        assert!(
            index.cold.maintenance.try_lock().is_ok(),
            "maintenance crossed tiers"
        );
        // A fresh authoritative mutation and foreground fence/query must proceed
        // while maintenance is paused; no SQL read transaction/State guard remains.
        add(&store, "new", 2, 0.9);
        assert_eq!(top(&index).unwrap(), "new");
        let (started_tx, started_rx) = mpsc::channel();
        let (finished_tx, finished_rx) = mpsc::channel();
        let rebuilding = {
            let index = index.clone();
            std::thread::spawn(move || {
                started_tx.send(()).unwrap();
                let result = index.rebuild(Tier::Hot, &AtomicBool::new(false));
                finished_tx.send(()).unwrap();
                result
            })
        };
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            matches!(
                finished_rx.recv_timeout(Duration::from_millis(100)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ),
            "rebuild reused path during old-Arc maintenance"
        );
        assert!(Arc::ptr_eq(
            index.hot.state.read().unwrap().shard.as_ref().unwrap(),
            &native
        ));
        release_tx.send(()).unwrap();
        assert!(background.join().unwrap().unwrap());
        rebuilding.join().unwrap().unwrap();
        assert!(!Arc::ptr_eq(
            index.hot.state.read().unwrap().shard.as_ref().unwrap(),
            &native
        ));
        assert_eq!(top(&index).unwrap(), "new");
    }
    #[test]
    fn archive_pool_override_preserves_every_other_shard_setting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("edge");
        let config = config_for(Tier::Cold);
        let native = EdgeShard::new(&path, config).unwrap();
        native.flush().unwrap();
        drop(native);
        let saved = || -> serde_json::Value {
            serde_json::from_slice(&std::fs::read(path.join("edge_config.json")).unwrap()).unwrap()
        };
        let mut expected = saved();
        let native = EdgeShard::load(&path, pool_override(Some(6))).unwrap();
        native.flush().unwrap();
        drop(native);
        expected["max_search_threads"] = json!(6);
        assert_eq!(saved(), expected);
        assert!(pool_override(cold_threads(Tier::Hot)).is_none());
        assert!(pool_override(None).is_none());
    }

    #[test]
    fn below_threshold_bulk_build_flushes_before_ready_checkpoint_without_wal_replay() {
        fn disk_version(path: &Path) -> u64 {
            let versions: Vec<_> = std::fs::read_dir(path.join("edge/segments"))
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| path.join("version.info").is_file())
                .map(|path| {
                    serde_json::from_slice::<qdrant_edge::SegmentState>(
                        &std::fs::read(path.join("segment.json")).unwrap(),
                    )
                    .unwrap()
                    .version
                    .unwrap()
                })
                .collect();
            assert_eq!(versions.len(), 1, "tiny fixture must remain appendable");
            versions[0]
        }
        let (_dir, store, index) = fixture();
        add(&store, "durable", 1, 0.7);
        let path = index.hot.path.with_file_name("unpublished-flush-proof");
        std::fs::create_dir(&path).unwrap();
        let native = EdgeShard::new(&path.join("edge"), config()).unwrap();
        indices(&native).unwrap();
        native.flush().unwrap();
        let before = disk_version(&path);
        let mut checkpoint = store
            .read(|tx| {
                let checkpoint = Checkpoint {
                    format: PROJECTION_FORMAT,
                    db_uuid: tx.source_cut().db_uuid.clone(),
                    signature: ModelSignature::pinned(),
                    tier: Tier::Hot,
                    cursor: tx.fence(Tier::Hot)?,
                    pending: None,
                    building: true,
                };
                persist(&path, &checkpoint)?;
                upsert(&native, points(tx, &rows(tx, Tier::Hot, None, None)?)?)?;
                Ok(checkpoint)
            })
            .unwrap();
        optimize(&native).unwrap();
        assert_eq!(
            disk_version(&path),
            before,
            "unchanged optimizer unexpectedly force-flushed"
        );
        assert!(load_checkpoint(&path).unwrap().unwrap().building);
        finish_build(&native, &path, &mut checkpoint).unwrap();
        // Check actual persisted segment state BEFORE load can replay/flush WAL.
        assert!(
            disk_version(&path) > before,
            "ready checkpoint preceded bulk data flush"
        );
        assert!(!load_checkpoint(&path).unwrap().unwrap().building);
        drop(native);
        let native = EdgeShard::load(&path.join("edge"), None).unwrap();
        let mut query = [0.; 768];
        query[0] = 1.;
        let view = SearchView {
            hot: Some(&native),
            cold: None,
            deadline: Instant::now() + Duration::from_secs(2),
        };
        let hits = view
            .search(
                Tier::Hot,
                &query,
                1,
                "node",
                Pool::Ordinary,
                Some("personal"),
                None,
            )
            .unwrap();
        assert_eq!(hits[0].target, "durable");
        assert!((hits[0].cosine - 0.7).abs() < 1e-6);
    }
    #[test]
    fn cold_rebuild_unavailable_returns_without_waiting_or_blocking_hot() {
        use std::sync::mpsc;
        let (_dir, store, index) = fixture();
        add(&store, "curated", 1, 0.9);
        for tier in [Tier::Hot, Tier::Cold] {
            index.rebuild(tier, &AtomicBool::new(false)).unwrap();
        }
        // Pause the exact Cold rebuild ownership boundary; no Hot lock is held.
        let maintenance = index.cold.maintenance.lock().unwrap();
        let cold = index.cold.state.write().unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let (result_tx, result_rx) = mpsc::channel();
        let callbacks = Arc::new(AtomicBool::new(false));
        let workers: Vec<_> = [false, true]
            .into_iter()
            .map(|beside| {
                let index = index.clone();
                let started = started_tx.clone();
                let result = result_tx.clone();
                let callbacks = callbacks.clone();
                std::thread::spawn(move || {
                    started.send(()).unwrap();
                    let deadline = Instant::now() + Duration::from_secs(10);
                    let value = if beside {
                        let query = [0.5; 768];
                        let search = index.search_archive(&query, 1, Pool::Ordinary, deadline, deadline, Duration::from_secs(10));
                        search.finish().1
                    } else {
                        index.snapshot_until(true, true, deadline, |_, _| {
                            callbacks.store(true, Ordering::Release);
                            Ok(())
                        })
                    };
                    result
                        .send(matches!(
                            value,
                            Err(Error::Unavailable("Semantic search is not ready"))
                        ))
                        .unwrap();
                })
            })
            .collect();
        for _ in 0..2 {
            started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        // Covers readiness becoming false while the lock is contended, as well
        // as a request arriving after rebuild has already announced unavailability.
        index.cold.ready.store(false, Ordering::Release);
        let first = result_rx.recv_timeout(Duration::from_secs(1));
        let second = result_rx.recv_timeout(Duration::from_secs(1));
        let hot = top(&index);
        drop(cold);
        drop(maintenance);
        index.cold.ready.store(true, Ordering::Release);
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(
            first.unwrap(),
            true,
            "Cold request waited for rebuild State"
        );
        assert_eq!(
            second.unwrap(),
            true,
            "Cold request waited for rebuild State"
        );
        assert!(
            !callbacks.load(Ordering::Acquire),
            "unavailable Cold invoked snapshot callbacks"
        );
        assert_eq!(
            hot.unwrap(),
            "curated",
            "Cold rebuild blocked available Hot results"
        );
    }
}

#[cfg(test)]
mod archive_search_tests;

#[cfg(test)]
mod indexed_tests;

#[cfg(test)]
mod owned_snapshot_tests;

#[cfg(test)]
mod save_tests;

#[cfg(test)]
mod lifecycle_tests;
