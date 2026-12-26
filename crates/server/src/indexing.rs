//! Bounded background text indexing. Model and ANN hint work never hold the writer.
mod recut;
use crate::{index_cleanup::Cleanup, records, state_file};
use memento_ann::{Pool, Projection, eligibility::ACTIVE_CANDIDATE, speech, unsaid::Unsaid};
use memento_core::{CharSpan, Error, F32Blob, Result, Store, Tier, VectorKind, VectorWrite, raw};
use memento_domain::{self as domain, jobs::timestamp};
use memento_embedding::EmbeddingModel;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::{
    cell::Cell,
    collections::BTreeSet,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
const NODE: &str = "SELECT n.id,'node' AS kind,n.version,n.text,n.type,NULL AS episode_id,NULL AS start,NULL AS \
    end,n.rowid AS position FROM node_versions n WHERE n.state='active' AND n.type<>'media' AND \
    n.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=n.id) AND NOT \
    EXISTS(SELECT 1 FROM forgotten_targets f WHERE f.target=n.id)";
fn candidate_source() -> String {
    format!(
        "SELECT c.id,'candidate' AS kind,1 AS version,c.text,c.type,NULL AS episode_id,NULL AS \
        start,NULL AS end,c.rowid AS position FROM candidates c WHERE {ACTIVE_CANDIDATE}"
    )
}
/// Communicated user/assistant messages: the only raw episodes given vectors.
/// Tool output, tool-call turns, hooks and instructions stay literal-search raw
/// history. Text matches `episodes_status_indexable_v2`, so checks stay index-only.
macro_rules! message {
    ($alias:literal) => {
        concat!(
            $alias,
            ".kind IN ('user','assistant') AND CAST(coalesce(json_extract(",
            $alias,
            ".metadata,'$.extraction_mode'),'message') AS TEXT)<>'skip' AND coalesce(json_extract(",
            $alias,
            ".metadata,'$.evidence_eligible'),1)<>0"
        )
    };
}
/// What the harness writes when a long chat is compacted: it repeats what was said.
macro_rules! summary {
    ($alias:literal) => {
        concat!(
            "coalesce(",
            $alias,
            ".text,'') LIKE 'This session is being continued from a previous conversation%'"
        )
    };
}
/// A message nobody said: thinking and other blocks an assistant turn is stored with as
/// JSON (mostly their signatures), and summaries. They get vectors after everything else.
macro_rules! aside {
    ($alias:literal) => {
        concat!("(", $alias, ".kind='assistant' AND ", $alias, ".text LIKE '[{\"type\":\"%' OR ", $alias,
            ".kind='user' AND ", summary!($alias), ")")
    };
}
/// See `aside`, for a row `e`.
pub const ASIDE: &str = aside!("e");
/// Messages in `(?1, ?2]` from the message index alone: 0.7 s for the 507,000 among 8.5
/// million records, where a walk over the records themselves takes hours.
const LISTED: &str = concat!(
    "SELECT m.rowid,m.id FROM episodes m INDEXED BY episodes_status_indexable_v2 WHERE ",
    message!("m"),
    " AND m.rowid>?1 AND m.rowid<=?2"
);
/// The same for a few new records.
const ARRIVED: &str = concat!(
    "SELECT e.seq,e.id FROM episodes e WHERE e.seq>?1 AND e.seq<=?2 AND ",
    message!("e")
);
/// So many new records are read one by one; more are cheaper to list from the index.
const FEW: i64 = 20_000;
/// The message `?1` if it still needs chunks or a vector. A finished one, as nearly all are,
/// is known from the indexes; its record is not read.
const WAITS: &str = concat!(
    "SELECT ",
    aside!("e"),
    ",EXISTS(SELECT 1 FROM episode_chunks x WHERE x.episode_id=?1) FROM episodes e WHERE e.id=?1 AND \
    (NOT EXISTS(SELECT 1 FROM episode_chunks x WHERE x.episode_id=?1) OR EXISTS(SELECT 1 FROM \
    episode_chunks x WHERE x.episode_id=?1 AND NOT EXISTS(SELECT 1 FROM vector_items i JOIN vector_blobs b \
    INDEXED BY vector_blobs_status_current_v1 ON b.seq=i.seq AND b.current=1 WHERE i.target=x.id AND \
    i.kind='episode' AND i.version=1) AND NOT EXISTS(SELECT 1 FROM index_failures f WHERE f.target=x.id \
    AND f.version=1 AND f.resolved=0) AND (?2=0 OR x.start<x.end))) AND NOT EXISTS(SELECT 1 FROM forgotten_sources f WHERE \
    f.source=e.source AND f.event_id=e.event_id)"
);
const EPISODE: &str = concat!(
    "SELECT x.id,'episode' AS kind,1 AS version,NULL AS text,NULL AS \
    type,x.episode_id,x.start,x.end,x.rowid AS position FROM episode_chunks x JOIN episodes e \
    INDEXED BY episodes_status_indexable_v2 ON e.id=x.episode_id WHERE ",
    message!("e"),
    " AND NOT EXISTS(SELECT 1 FROM forgotten_sources f WHERE f.source=e.source AND \
    f.event_id=e.event_id)"
);
fn speech_chunks() -> bool {
    static ENABLED: std::sync::LazyLock<bool> = std::sync::LazyLock::new(||
        std::env::var("MEMENTO_SPEECH_CHUNKS").as_deref() == Ok("1"));
    *ENABLED
}
fn episode_source() -> String {
    if speech_chunks() {
        format!("{EPISODE} AND x.start<x.end")
    } else {
        EPISODE.into()
    }
}
/// Excluded raw chunks whose vectors predate the message-only rule. Only embeddings
/// are removed here; `UNUSED` then removes the vectorless chunk rows.
const RETIRED: &str = concat!(
    "SELECT i.seq FROM vector_items i JOIN episode_chunks x ON x.id=i.target WHERE \
    i.kind='episode' AND i.seq BETWEEN ?1 AND ?2 AND NOT EXISTS(SELECT 1 FROM episodes e \
    INDEXED BY episodes_status_indexable_v2 WHERE e.id=x.episode_id AND ",
    message!("e"),
    ")"
);
/// Chunk rows of excluded episodes once vectorless: bookkeeping no reader reaches.
/// Literal hits fall back to an episode span; cited or shown chunks stay references.
/// Mirrors the `episode_chunks_no_DELETE_v2` trigger, which refuses every other delete.
const UNUSED: &str = concat!(
    "SELECT x.id FROM episode_chunks x WHERE x.rowid BETWEEN ?1 AND ?2 AND EXISTS(SELECT 1 FROM \
    episodes e WHERE e.id=x.episode_id) AND NOT EXISTS(SELECT 1 FROM episodes m INDEXED BY \
    episodes_status_indexable_v2 WHERE m.id=x.episode_id AND ",
    message!("m"),
    ") AND NOT EXISTS(SELECT 1 FROM vector_items i WHERE i.target=x.id) AND NOT EXISTS(SELECT 1 \
    FROM node_stats s WHERE s.node_id=x.id) AND x.id NOT IN (SELECT q.target FROM \
    query_feedback q WHERE q.target IS NOT NULL)"
);
const RETIRE_BATCH: i64 = 512;
/// At most one aggregated `index_timing` line per interval; quiet intervals print nothing.
const TIMING_INTERVAL: Duration = Duration::from_secs(60);
macro_rules! keys {
    ($kind:ident, $names:ident, $($variant:ident = $name:literal),+ $(,)?) => {
        #[derive(Clone, Copy)]
        enum $kind { $($variant),+ }
        const $names: &[&str] = &[$($name),+];
    };
}
// Disjoint wall-clock intervals inside `run_once`. Every store read opens its own
// connection, which is part of the stage that reads. `encode` is the whole background
// lane call: lane lock wait, prompt tokenization and inference are not separable here.
keys!(
    Stage,
    STAGES,
    ResolveFailures = "resolve_failures",
    Retire = "retire",
    SelectRetry = "select_retry",
    SelectCursor = "select_cursor",
    SelectWalk = "select_walk",
    SelectChunk = "select_chunk",
    PrepareHydrate = "prepare_hydrate",
    PrepareTokenize = "prepare_tokenize",
    PrepareWrite = "prepare_write",
    Hydrate = "hydrate",
    Encode = "encode",
    EntityHints = "entity_hints",
    Commit = "commit",
    FailureWrite = "failure_write",
);
// `node`/`candidate`/`episode` are units whose vector was encoded and handed to the
// commit; `failures` are units recorded for retry; `errors` are failed `run_once` calls.
keys!(
    Count,
    COUNTS,
    Calls = "calls",
    Node = "node",
    Candidate = "candidate",
    Episode = "episode",
    Failures = "failures",
    Errors = "errors",
    PreparedEpisodes = "prepared_episodes",
    PreparedChunks = "prepared_chunks",
    RetireBatches = "retire_batches",
    HydratedBytes = "hydrated_bytes",
    EncodedBytes = "encoded_bytes",
);
/// One `run_once` call's clocks. `Instant` reads only: no IDs, text or payloads.
#[derive(Default)]
struct Tally {
    stages: [Cell<Duration>; STAGES.len()],
    counts: [Cell<u64>; COUNTS.len()],
}
impl Tally {
    /// Adds the time since `since` to `stage` and restarts `since`.
    fn lap(&self, stage: Stage, since: &mut Instant) {
        let now = Instant::now();
        let cell = &self.stages[stage as usize];
        cell.set(cell.get() + (now - *since));
        *since = now;
    }
    fn count(&self, count: Count, n: usize) {
        let cell = &self.counts[count as usize];
        cell.set(cell.get() + n as u64);
    }
}
/// The current interval's totals over all calls.
struct IndexTimings {
    since: Instant,
    busy: Duration,
    stages: [Duration; STAGES.len()],
    counts: [u64; COUNTS.len()],
}
impl IndexTimings {
    fn new(since: Instant) -> Self {
        Self {
            since,
            busy: Duration::ZERO,
            stages: Default::default(),
            counts: Default::default(),
        }
    }
    /// An interval is worth a line only when a unit was processed or a call failed;
    /// idle polls and retirement-only batches print nothing.
    fn worked(&self) -> bool {
        [
            Count::Node,
            Count::Candidate,
            Count::Episode,
            Count::Failures,
            Count::Errors,
        ]
        .iter()
        .any(|count| self.counts[*count as usize] > 0)
    }
    /// Ends the interval at `now`. Returns its line when anything was processed.
    fn take(&mut self, now: Instant, reason: &'static str) -> Option<String> {
        let done = std::mem::replace(self, Self::new(now));
        if !done.worked() {
            return None;
        }
        let us = |d: Duration| json!(u64::try_from(d.as_micros()).unwrap_or(u64::MAX));
        let stages: serde_json::Map<String, Value> = STAGES
            .iter()
            .zip(&done.stages)
            .map(|(k, v)| ((*k).to_owned(), us(*v)))
            .collect();
        let counts: serde_json::Map<String, Value> = COUNTS
            .iter()
            .zip(&done.counts)
            .map(|(k, v)| ((*k).to_owned(), json!(v)))
            .collect();
        Some(
            json!({
                "event":"index_timing",
                "reason":reason,
                "interval_us":us(now.saturating_duration_since(done.since)),
                "busy_us":us(done.busy),
                "stages_us":stages,
                "counts":counts
            })
            .to_string(),
        )
    }
}
/// The indexer's two model calls. Tests substitute a deterministic encoder.
enum Encoder {
    Model(EmbeddingModel),
    #[cfg(test)]
    Fixed(fn(&str) -> Option<[f32; 768]>),
}
impl Encoder {
    /// Passage spans of `text` as character offsets.
    fn chunks(&self, text: &str) -> Result<Vec<(usize, usize)>> {
        match self {
            Self::Model(model) => Ok(model
                .chunk_text(text)
                .map_err(|_| Error::Unavailable("Passage tokenization failed"))?
                .into_iter()
                .map(|chunk| (chunk.start, chunk.end))
                .collect()),
            #[cfg(test)]
            Self::Fixed(_) => {
                let all = text.chars().count();
                Ok((0..all.max(1)).step_by(200).map(|at| (at, all.min(at + 200))).collect())
            }
        }
    }
    fn encode(&self, text: &str) -> Result<[f32; 768]> {
        match self {
            Self::Model(model) => model.background().encode_document(text, None).ok(),
            #[cfg(test)]
            Self::Fixed(encode) => encode(text),
        }
        .ok_or(Error::Unavailable("Native background encoding failed"))
    }
}
pub(crate) fn sources() -> [(String, &'static str); 3] {
    [
        (NODE.into(), "node_versions"),
        (candidate_source(), "candidates"),
        (episode_source(), "episode_chunks"),
    ]
}
/// Rename when it changes which memories or candidates get vectors, so that all are checked again.
const MEMORIES_FILE: &str = "index-memories-v1.json";
/// New rows between saves of the place.
const MEMORIES_SAVE: i64 = 500;
/// Rows checked again after a start: a power cut can lose the last commits but not the file.
const MEMORIES_AGAIN: i64 = 1_000;
/// How far nodes and candidates were checked, kept across restarts. Both are served in ascending
/// order, and a checked row never needs a vector again: it has one, waits in `index_failures`, or
/// was replaced, decided or forgotten. Checking all of them anyway read gigabytes beside live
/// recall after every start.
#[derive(Default)]
struct Memories {
    /// Rowids, for nodes and candidates.
    checked: [i64; 2],
    saved: [i64; 2],
}
impl Memories {
    fn load(store: &Store) -> Self {
        let checked = Self::place(store).unwrap_or_default();
        Self { checked, saved: checked }
    }
    /// Compaction renumbers rows but keeps their order, so the place is saved by id.
    fn place(store: &Store) -> Option<[i64; 2]> {
        let saved = state_file::read(store, MEMORIES_FILE)?;
        let (node, version) = (saved["node"].as_str(), saved["version"].as_i64());
        let candidate = saved["candidate"].as_str();
        let rows = store.read(|tx| {
            let row = |sql, id: &[&dyn rusqlite::ToSql]| {
                tx.sql().query_row(sql, id, |r| r.get::<_, i64>(0)).optional()
            };
            Ok([
                row("SELECT rowid FROM node_versions WHERE id=? AND version=?", params![node, version])?,
                row("SELECT rowid FROM candidates WHERE id=?", params![candidate])?,
            ])
        });
        Some(rows.ok()?.map(|row| (row.unwrap_or(0) - MEMORIES_AGAIN).max(0)))
    }
    fn advance(&mut self, store: &Store, to: [i64; 2]) {
        for (checked, to) in self.checked.iter_mut().zip(to) {
            *checked = to.max(*checked);
        }
        if (0..2).all(|kind| self.checked[kind] - self.saved[kind] < MEMORIES_SAVE) {
            return;
        }
        self.saved = self.checked;
        if self.save(store).is_err() {
            eprintln!("Position in the memory index was not saved; a restart repeats it");
        }
    }
    fn save(&self, store: &Store) -> Result<()> {
        let [node, candidate] = self.checked;
        let mut place = json!({});
        store.read(|tx| {
            tx.sql()
                .query_row("SELECT id,version FROM node_versions WHERE rowid=?", [node], |r| {
                    place["node"] = json!(r.get::<_, String>(0)?);
                    place["version"] = json!(r.get::<_, i64>(1)?);
                    Ok(())
                })
                .optional()?;
            tx.sql()
                .query_row("SELECT id FROM candidates WHERE rowid=?", [candidate], |r| {
                    place["candidate"] = json!(r.get::<_, String>(0)?);
                    Ok(())
                })
                .optional()?;
            Ok(())
        })?;
        state_file::write(store, MEMORIES_FILE, place)
    }
}
pub struct Indexer {
    store: Arc<Store>,
    projection: Arc<Projection>,
    model: Encoder,
    /// Nodes and candidates are served before episodes.
    memories: Mutex<Memories>,
    /// Newest-first walk over message episodes: chunking happens when the walk
    /// reaches an episode, so new chunks never land behind it.
    messages: Mutex<Walk>,
    /// Retirement cursors: episode vector seqs, then chunk rowids removing excluded chunks
    /// the vector pass left vectorless. Finished once per database, across restarts.
    cleanup: Mutex<Cleanup>,
    timings: Mutex<IndexTimings>,
    #[cfg(test)]
    lines: Arc<Mutex<Vec<String>>>,
    pub stop: Arc<AtomicBool>,
}
/// The worker may never call `run_once` again after the stop flag is set.
impl Drop for Indexer {
    fn drop(&mut self) {
        self.flush(Instant::now(), true);
    }
}
impl Indexer {
    pub fn new(
        store: Arc<Store>,
        projection: Arc<Projection>,
        model: EmbeddingModel,
        stop: Arc<AtomicBool>,
    ) -> Arc<Self> {
        Self::with_encoder(store, projection, Encoder::Model(model), stop)
    }
    fn with_encoder(
        store: Arc<Store>,
        projection: Arc<Projection>,
        model: Encoder,
        stop: Arc<AtomicBool>,
    ) -> Arc<Self> {
        let cleanup = Mutex::new(Cleanup::load(&store));
        let messages = Mutex::new(Walk::load(&store));
        let memories = Mutex::new(Memories::load(&store));
        Arc::new(Self {
            store,
            projection,
            model,
            memories,
            messages,
            cleanup,
            timings: Mutex::new(IndexTimings::new(Instant::now())),
            #[cfg(test)]
            lines: Default::default(),
            stop,
        })
    }
    /// Folds one call into the open interval. Timing never fails indexing: a
    /// poisoned clock is skipped.
    fn record(&self, tally: &Tally, busy: Duration, failed: bool) {
        tally.count(Count::Calls, 1);
        tally.count(Count::Errors, usize::from(failed));
        if let Ok(mut total) = self.timings.lock() {
            total.busy += busy;
            for (sum, cell) in total.stages.iter_mut().zip(&tally.stages) {
                *sum += cell.get();
            }
            for (sum, cell) in total.counts.iter_mut().zip(&tally.counts) {
                *sum += cell.get();
            }
        }
        self.flush(Instant::now(), self.stop.load(Ordering::Acquire));
    }
    /// Prints the open interval's `index_timing` line when it is over at `now` or the
    /// indexer is stopping. The idle worker still polls, so a finished burst is
    /// reported at its interval end; an interval without work prints nothing.
    fn flush(&self, now: Instant, stopping: bool) {
        let line = match self.timings.lock() {
            Ok(mut total)
                if stopping || now.saturating_duration_since(total.since) >= TIMING_INTERVAL =>
            {
                total.take(now, if stopping { "shutdown" } else { "interval" })
            }
            _ => None,
        };
        if let Some(line) = line {
            #[cfg(test)]
            if let Ok(mut lines) = self.lines.lock() {
                lines.push(line.clone());
            }
            // Never `eprintln!`: it panics on a closed stderr, which would end the background
            // jobs thread (interval) or abort shutdown cleanup (Drop). A lost line is ignored.
            use std::io::Write as _;
            let _ = std::io::stderr().write_all(format!("{line}\n").as_bytes());
        }
    }
    /// Chunks one message episode; a concurrent chunking or forgetting wins.
    fn prepare(&self, id: &str, tally: &Tally) -> Result<()> {
        // Full original hydration and tokenization happen outside the writer transaction.
        let mut at = Instant::now();
        let source = self.store.read(|tx| {
            let kind: String = tx.sql().query_row(
                "SELECT CASE WHEN ?2 AND coalesce(json_extract(metadata,'$.extraction_mode'),'message')<>'message' \
                 THEN '' ELSE kind END FROM episodes WHERE id=?1",
                params![id, speech_chunks()], |r| r.get(0)
            )?;
            Ok((kind, tx.original_text(id)?))
        });
        tally.lap(Stage::PrepareHydrate, &mut at);
        let (kind, text) = source?;
        let text = text.ok_or(Error::Unavailable("Index source is unavailable"))?;
        let speech_only = speech_chunks();
        let unsaid = (!speech_only).then(|| Unsaid::new(&kind, &text));
        let ranges = if speech_only {
            let mut selected = speech::Speech::new(&kind, &text);
            if selected.spans.iter().any(|span| span.peer.is_some()) {
                self.store.read(|tx| selected.unique(tx, id, &mut Default::default()))?;
            }
            selected.spans.into_iter().map(|span| (span.start, span.end)).collect()
        } else {
            domain::source_text_ranges(&text)
        };
        let mut spans = Vec::new();
        for (left, right) in ranges {
            let part = CharSpan {
                start: left,
                end: right,
            }
            .slice(&text)?;
            for (start, end) in self.model.chunks(&part)? {
                if let Some(unsaid) = &unsaid {
                    let piece = CharSpan { start, end }.slice(&part)?;
                    if unsaid.is(&piece, left + start) {
                        continue;
                    }
                }
                spans.push((left + start, left + end));
            }
        }
        // Any piece, including this marker, makes prepare skip the message
        // on future walks. Changing the cutting rule does not recut it.
        if spans.is_empty() {
            spans.push((0, 0));
        }
        tally.lap(Stage::PrepareTokenize, &mut at);
        let written = self.store.write(|tx| {
            let exists: bool = tx.sql().query_row("SELECT EXISTS(SELECT 1 FROM episode_chunks WHERE episode_id=?1) OR EXISTS(SELECT 1 FROM \
                episodes e JOIN forgotten_sources f ON f.source=e.source AND f.event_id=e.event_id WHERE \
                e.id=?1)", [id], |r| r.get(0))?;
            if exists {
                return Ok(0);
            }
            for (start, end) in &spans {
                let chunk =
                    format!("e_{}", &raw::sha256(format!("{id}:{start}:{end}").as_bytes())[..32]);
                tx.sql()
                    .execute("INSERT INTO episode_chunks VALUES(?,?,?,?)", params![chunk, id, start, end])?;
            }
            Ok(spans.len())
        });
        tally.lap(Stage::PrepareWrite, &mut at);
        // Counted only once committed, with what this call inserted.
        let inserted = written?;
        if inserted > 0 {
            tally.count(Count::PreparedEpisodes, 1);
            tally.count(Count::PreparedChunks, inserted);
        }
        Ok(())
    }
    /// Next raw chunk, newest message episode first.
    fn episode_unit(&self, tally: &Tally) -> Result<Pending> {
        self.episode_until(tally, Instant::now() + SLICE)
    }
    fn episode_until(&self, tally: &Tally, until: Instant) -> Result<Pending> {
        let mut walk = self
            .messages
            .lock()
            .map_err(|_| Error::Unavailable("Index cursor is unavailable"))?;
        loop {
            let mut at = Instant::now();
            let next = self.store.read(|tx| walk.next(tx.sql(), until));
            walk.keep(&self.store);
            tally.lap(Stage::SelectWalk, &mut at);
            let (seq, id, chunked) = match next? {
                Next::Message(seq, id, chunked) => (seq, id, chunked),
                Next::Unfinished => return Ok(Pending::Unfinished),
                Next::Nothing => return Ok(Pending::Nothing),
            };
            if !chunked {
                self.prepare(&id, tally)?;
            }
            let mut at = Instant::now();
            let chunk = self
                .store
                .read(|tx| records::one(tx.sql(), &format!("SELECT a.* FROM ({}) a WHERE a.episode_id=? AND NOT EXISTS(SELECT 1 FROM \
                    vector_items i JOIN vector_blobs b ON b.seq=i.seq WHERE i.target=a.id AND i.kind=a.kind AND \
                    i.version=a.version) AND NOT EXISTS(SELECT 1 FROM index_failures f WHERE f.target=a.id AND \
                    f.version=a.version AND f.resolved=0) ORDER BY a.start LIMIT 1", episode_source()), [&id]));
            tally.lap(Stage::SelectChunk, &mut at);
            if let Some(chunk) = chunk? {
                return Ok(Pending::Unit(chunk));
            }
            // Forgotten meanwhile, or every chunk awaits its failure retry.
            walk.pass(seq);
            if self.stop.load(Ordering::Acquire) || Instant::now() >= until {
                return Ok(Pending::Unfinished);
            }
        }
    }
    fn retire_excluded(&self) -> Result<bool> {
        let mut cleanup = self
            .cleanup
            .lock()
            .map_err(|_| Error::Unavailable("Index cursor is unavailable"))?;
        let (scanned, next) = if let Some(from) = cleanup.vectors {
            let (scanned, next) = retire_batch(&self.store, from)?;
            cleanup.vectors = next;
            (scanned, next)
        } else if let Some(from) = cleanup.chunks {
            let (scanned, next) = retire_chunks(&self.store, from)?;
            cleanup.chunks = next;
            (scanned, next)
        } else {
            return Ok(false);
        };
        cleanup.advanced(&self.store, next.is_none());
        Ok(scanned > 0)
    }
    fn pending(&self, tally: &Tally) -> Result<Pending> {
        let mut memories = self
            .memories
            .lock()
            .map_err(|_| Error::Unavailable("Index cursor is unavailable"))?;
        let (mut at, mut stage) = (Instant::now(), Stage::SelectRetry);
        let mut checked = memories.checked;
        let ordered = self.store.read(|tx| {
            for (source, _) in sources() {
                if let Some(row) = records::one(tx.sql(), &format!("SELECT a.* FROM ({source}) a JOIN index_failures f ON f.target=a.id AND f.version=a.version \
                    WHERE f.resolved=0 AND f.next_attempt<=? AND NOT EXISTS(SELECT 1 FROM vector_items i JOIN \
                    vector_blobs b ON b.seq=i.seq WHERE i.target=a.id AND i.kind=a.kind AND \
                    i.version=a.version) ORDER BY f.next_attempt LIMIT 1"), [timestamp()])? {
                    return Ok(Some(row));
                }
            }
            tally.lap(stage, &mut at);
            stage = Stage::SelectCursor;
            for (index, (source, table)) in sources().iter().take(2).enumerate() {
                let row = records::one(tx.sql(), &format!("SELECT a.* FROM ({source}) a WHERE a.position>? AND NOT EXISTS(SELECT 1 FROM vector_items i \
                    JOIN vector_blobs b ON b.seq=i.seq WHERE i.target=a.id AND i.kind=a.kind AND \
                    i.version=a.version) AND NOT EXISTS(SELECT 1 FROM index_failures f WHERE f.target=a.id AND \
                    f.version=a.version AND f.resolved=0) ORDER BY a.position LIMIT 1"), [checked[index]])?;
                if let Some(row) = row {
                    return Ok(Some(row));
                }
                checked[index] = tx
                    .sql()
                    .query_row(&format!("SELECT coalesce(max(rowid),0) FROM {table}"), [], |r| r.get(0))?;
            }
            Ok(None)
        });
        tally.lap(stage, &mut at);
        let ordered = ordered?;
        memories.advance(&self.store, checked);
        drop(memories);
        match ordered {
            Some(row) => Ok(Pending::Unit(row)),
            None => self.episode_unit(tally),
        }
    }
    /// Index units one after another until `share` is used up or nothing waits. One unit a
    /// round let a backlog of attachments, seconds each, keep new messages out of the index.
    pub fn run_for(&self, share: Duration) -> Result<bool> {
        let started = Instant::now();
        let mut worked = false;
        while self.run_once()? {
            worked = true;
            if started.elapsed() >= share {
                break;
            }
        }
        Ok(worked)
    }
    /// One unit at most. Also feeds the aggregated `index_timing` line: counts and
    /// durations only.
    pub fn run_once(&self) -> Result<bool> {
        let (tally, started) = (Tally::default(), Instant::now());
        let result = self.step(&tally);
        self.record(&tally, started.elapsed(), result.is_err());
        result
    }
    fn step(&self, tally: &Tally) -> Result<bool> {
        if self.stop.load(Ordering::Acquire) || !self.projection.ready(Tier::Hot) {
            return Ok(false);
        }
        let mut at = Instant::now();
        let resolved = resolve_due_failures(&self.store);
        tally.lap(Stage::ResolveFailures, &mut at);
        resolved?;
        let retired = if speech::enabled() || speech_chunks() { Ok(false) } else { self.retire_excluded() };
        tally.lap(Stage::Retire, &mut at);
        let retired = retired?;
        tally.count(Count::RetireBatches, usize::from(retired));
        let mut row = match self.pending(tally)? {
            Pending::Unit(row) => row,
            // Not idle: the next call looks at candidates and new messages, then goes on.
            Pending::Unfinished => return Ok(true),
            Pending::Nothing => return Ok(retired),
        };
        let mut at = Instant::now();
        if row["kind"] == "episode" {
            let original = self
                .store
                .read(|tx| tx.original_text(row["episode_id"].as_str().unwrap()));
            tally.lap(Stage::Hydrate, &mut at);
            let original = original?.ok_or(Error::Unavailable("Index source is unavailable"))?;
            tally.count(Count::HydratedBytes, original.len());
            row["text"] = json!(
                CharSpan {
                    start: row["start"].as_u64().unwrap() as usize,
                    end: row["end"].as_u64().unwrap() as usize
                }
                .slice(&original)?
            );
            tally.lap(Stage::Hydrate, &mut at);
        }
        if self.stop.load(Ordering::Acquire) {
            return Ok(true);
        }
        let text = row["text"].as_str().unwrap();
        tally.count(Count::EncodedBytes, text.len());
        let vector = self.model.encode(text);
        tally.lap(Stage::Encode, &mut at);
        match vector {
            Ok(vector) => {
                let norm = vector
                    .iter()
                    .map(|v| (*v as f64).powi(2))
                    .sum::<f64>()
                    .sqrt();
                if !vector.iter().all(|v| v.is_finite()) || (norm - 1.).abs() > 0.001 {
                    let failed = self.failed(&row);
                    tally.lap(Stage::FailureWrite, &mut at);
                    failed?;
                    tally.count(Count::Failures, 1);
                    return Ok(true);
                }
                let hints = if row["kind"] == "candidate" {
                    let hints = self.entity_hints(&row, &vector);
                    tally.lap(Stage::EntityHints, &mut at);
                    hints?
                } else {
                    Vec::new()
                };
                let committed = self.commit(&row, &vector, &hints);
                tally.lap(Stage::Commit, &mut at);
                committed?;
                tally.count(
                    match row["kind"].as_str() {
                        Some("node") => Count::Node,
                        Some("candidate") => Count::Candidate,
                        _ => Count::Episode,
                    },
                    1,
                );
            }
            Err(_) => {
                let failed = self.failed(&row);
                tally.lap(Stage::FailureWrite, &mut at);
                failed?;
                tally.count(Count::Failures, 1);
            }
        }
        if let Some(index) = match row["kind"].as_str() {
            Some("node") => Some(0),
            Some("candidate") => Some(1),
            _ => None,
        } {
            let mut checked = [0; 2];
            checked[index] = row["position"].as_i64().unwrap_or(0);
            self.memories
                .lock()
                .map_err(|_| Error::Unavailable("Index cursor is unavailable"))?
                .advance(&self.store, checked);
        }
        Ok(true)
    }
    fn failed(&self, row: &Value) -> Result<()> {
        self.store.write(|tx| {
            let attempts = tx
                .sql()
                .query_row(
                    "SELECT attempts FROM index_failures WHERE target=? AND version=?",
                    params![row["id"].as_str(), row["version"].as_i64()],
                    |r| r.get::<_, i64>(0),
                )
                .optional()?
                .unwrap_or(0)
                + 1;
            let next = timestamp() + (5. * 2f64.powi((attempts - 1).min(10) as i32)).min(3600.);
            tx.sql().execute(
                "INSERT INTO index_failures VALUES(?,?,?,?,?,0) ON CONFLICT(target,version) DO UPDATE SET \
                    attempts=excluded.attempts,error=excluded.error,next_attempt=excluded.next_attempt,resolved=0",
                params![
                    row["id"].as_str(),
                    row["version"].as_i64(),
                    attempts,
                    "NativeEncodingError",
                    next
                ],
            )?;
            Ok(())
        })
    }
    fn entity_hints(&self, row: &Value, vector: &[f32; 768]) -> Result<Vec<Value>> {
        let eligible = self.store.read(|tx| {
            Ok(tx
                .sql()
                .query_row(&format!("SELECT EXISTS(SELECT 1 FROM candidates c WHERE c.id=? AND c.kind='entity' AND {ACTIVE_CANDIDATE})"), [row["id"].as_str()], |r| {
                    r.get::<_, bool>(0)
                })?)
        })?;
        if !eligible {
            return Ok(Vec::new());
        }
        let result = self.projection.snapshot_until(
            true,
            false,
            Instant::now() + Duration::from_secs(2),
            |tx, view| {
                let mut found = Vec::new();
                for node in
                    domain::recall_keywords(tx.sql(), row["text"].as_str().unwrap(), 20, None)?
                {
                    if node["type"] != row["type"] {
                        continue;
                    }
                    let bytes: Option<Vec<u8>> = tx
                        .sql()
                        .query_row(
                            "SELECT b.embedding FROM vector_items i JOIN vector_blobs b ON b.seq=i.seq WHERE i.target=? \
                                AND i.kind='node' AND i.version=? AND b.current=1",
                            params![node["id"].as_str(), node["version"].as_i64()],
                            |r| r.get(0),
                        )
                        .optional()?;
                    let cosine = bytes.map(F32Blob::from_bytes).transpose()?.map(|b| {
                        b.values()
                            .iter()
                            .zip(vector)
                            .map(|(a, b)| *a as f64 * *b as f64)
                            .sum::<f64>()
                            .clamp(-1., 1.)
                    });
                    found.push(json!({"target":node["id"],"version":node["version"],"cosine":cosine,"name_match":1}));
                }
                for hit in view.search(
                    Tier::Hot,
                    vector,
                    5,
                    "node",
                    Pool::Entity,
                    None,
                    row["type"].as_str(),
                )? {
                    if hit.cosine >= 0.78 && !found.iter().any(|v| v["target"] == hit.target) {
                        found.push(json!({
                            "target":hit.target,
                            "version":hit.version,
                            "cosine":hit.cosine,
                            "name_match":0
                        }));
                    }
                }
                found.sort_by(|a, b| {
                    b["name_match"]
                        .as_i64()
                        .cmp(&a["name_match"].as_i64())
                        .then_with(|| {
                            b["cosine"]
                                .as_f64()
                                .unwrap_or(-1.)
                                .total_cmp(&a["cosine"].as_f64().unwrap_or(-1.))
                        })
                        .then_with(|| a["target"].as_str().cmp(&b["target"].as_str()))
                });
                found.truncate(5);
                Ok(found)
            },
        );
        match result {
            Err(Error::Unavailable(_)) => Ok(Vec::new()),
            other => other,
        }
    }
    fn commit(&self, row: &Value, vector: &[f32; 768], hints: &[Value]) -> Result<()> {
        commit_index(&self.store, row, vector, hints)
    }
}
/// What to encode next.
enum Pending {
    Unit(Value),
    /// Nothing found in this slice of the walk, which is not at its end.
    Unfinished,
    Nothing,
}
enum Next {
    Message(i64, String, bool),
    Unfinished,
    Nothing,
}
/// Messages are checked for so long before memories, candidates and new messages are looked at
/// again. A check costs up to 5 ms on a cold store, the whole archive 40 minutes.
#[cfg(not(test))]
const SLICE: Duration = Duration::from_millis(500);
#[cfg(test)]
const SLICE: Duration = Duration::ZERO;
/// Rename when it changes which messages get vectors, so that all are checked once more.
const WALK_FILE: &str = "index-messages-v1.json";
// The original walk must revisit messages that were completed with a
// vectorless marker during the trial, even when rolling back the binary.
fn walk_file() -> &'static str {
    if speech_chunks() { "index-dialogue-v1.json" } else { WALK_FILE }
}
/// Checked messages between saves; a restart checks at most so many again.
const WALK_SAVE: usize = 5_000;
/// The messages not known to have all their vectors, newest first: what was said before
/// `aside` rows. New ones come before the archive, wherever the walk stands in it.
#[derive(Default)]
struct Walk {
    /// Ascending; the last one is checked next.
    unchecked: Vec<(i64, String)>,
    /// `aside` rows that wait, served once nothing is unchecked.
    aside: BTreeSet<i64>,
    /// Records up to here were listed.
    top: i64,
    /// What is unchecked above this one came while the walk was under way.
    under_way: i64,
    /// Every message up to here is finished or in `aside`.
    finished: i64,
    /// From the previous run: messages above this one, up to `top`, were checked.
    resumed: Option<i64>,
    unsaved: usize,
    /// Whether the file says that the whole archive was checked.
    complete: bool,
}
impl Walk {
    fn load(store: &Store) -> Self {
        Self::saved(store).unwrap_or_default()
    }
    fn saved(store: &Store) -> Option<Self> {
        let saved = state_file::read(store, walk_file())
            .or_else(|| speech_chunks().then(|| state_file::read(store, WALK_FILE)).flatten())?;
        let (top, finished) = (saved["top"].as_i64()?, saved["finished"].as_i64()?);
        let resumed = saved["unchecked_to"].as_i64()?;
        let aside = saved["aside"].as_array()?.iter().map(Value::as_i64).collect::<Option<_>>()?;
        let high = store.read(|tx| highest(tx.sql())).ok()?;
        // More was checked than there is: an older copy of the database.
        (top <= high).then(|| Self {
            aside,
            top,
            finished,
            resumed: Some(resumed),
            complete: finished > 0,
            ..Self::default()
        })
    }
    /// Lists records captured since the last call; the first call lists the archive.
    fn list(&mut self, db: &Connection) -> Result<()> {
        let high = highest(db)?;
        let from = if self.resumed.is_some() { self.finished } else { self.top };
        if high <= from {
            self.resumed = None;
            return Ok(());
        }
        let mut query = db.prepare(if high - from > FEW { LISTED } else { ARRIVED })?;
        let mut found = query
            .query_map([from, high], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if let Some(to) = self.resumed.take() {
            found.retain(|(seq, _)| *seq <= to || *seq > self.top);
            self.under_way = to;
        } else if self.unchecked.is_empty() {
            self.under_way = high;
        }
        found.sort_unstable();
        self.unchecked.append(&mut found);
        self.top = high;
        Ok(())
    }
    /// The next message that waits. It is served again until all of it has vectors.
    fn next(&mut self, db: &Connection, until: Instant) -> Result<Next> {
        self.list(db)?;
        let mut waits = db.prepare(WAITS)?;
        let mut waits = |id: &str| {
            waits.query_row(params![id, speech_chunks()], |r| Ok((r.get::<_, bool>(0)?, r.get::<_, bool>(1)?))).optional()
        };
        while let Some((seq, id)) = self.unchecked.last() {
            let seq = *seq;
            match waits(id)? {
                Some((false, chunked)) => return Ok(Next::Message(seq, id.clone(), chunked)),
                Some((true, _)) => {
                    self.aside.insert(seq);
                }
                None => {}
            }
            self.pass(seq);
            if Instant::now() >= until {
                return Ok(Next::Unfinished);
            }
        }
        while let Some(&seq) = self.aside.last() {
            let id: Option<String> =
                db.query_row("SELECT id FROM episodes WHERE seq=?", [seq], |r| r.get(0)).optional()?;
            if let Some(id) = id && let Some((_, chunked)) = waits(&id)? {
                return Ok(Next::Message(seq, id, chunked));
            }
            self.aside.remove(&seq);
            if Instant::now() >= until {
                return Ok(Next::Unfinished);
            }
        }
        Ok(Next::Nothing)
    }
    /// This message needs no more work now.
    fn pass(&mut self, seq: i64) {
        if self.unchecked.last().is_some_and(|(last, _)| *last == seq) {
            self.unchecked.pop();
            self.unsaved += 1;
        } else {
            self.aside.remove(&seq);
        }
        if self.unchecked.is_empty() {
            self.unchecked = Vec::new();
            self.finished = self.top;
        }
    }
    /// Saves the position now and then, and when the archive was checked for the first time.
    fn keep(&mut self, store: &Store) {
        let ended = self.unchecked.is_empty() && self.finished > 0 && !self.complete;
        let between = self.unchecked.last().is_some_and(|(seq, _)| *seq > self.under_way);
        // While a newer message is served, one number does not say how far the walk came.
        if between || !ended && self.unsaved < WALK_SAVE {
            return;
        }
        self.unsaved = 0;
        self.complete |= ended;
        let unchecked_to = self.unchecked.last().map_or(self.finished, |(seq, _)| *seq);
        let position = json!({"top":self.top, "finished":self.finished, "unchecked_to":unchecked_to, "aside":self.aside});
        if state_file::write(store, walk_file(), position).is_err() {
            eprintln!("Position in the message index was not saved; a restart repeats it");
        }
    }
}
fn highest(db: &Connection) -> Result<i64> {
    Ok(db.query_row("SELECT coalesce(max(seq),0) FROM episodes", [], |r| r.get(0))?)
}
/// One bounded batch from `from`: remove pre-rule vectors of excluded raw chunks.
/// The projection drops touched points whose rows are gone; chunk rows remain here.
/// Returns the scanned count and the next cursor, `None` once the pass is done.
fn retire_batch(store: &Store, from: i64) -> Result<(i64, Option<i64>)> {
    // Episode kind/metadata and chunk rows are immutable, so a read scan stays
    // valid for the write; the writer is taken only to delete.
    let (scanned, last, seqs) = store.read(|tx| {
        let (scanned, last) =
            tx.sql()
                .query_row("SELECT count(*),max(seq) FROM (SELECT i.seq FROM vector_items i WHERE i.kind='episode' AND \
                    i.seq>=?1 ORDER BY i.seq LIMIT ?2)", params![from, RETIRE_BATCH], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?))
                })?;
        let Some(last) = last else {
            return Ok((0, from, Vec::new()));
        };
        let mut query = tx.sql().prepare(RETIRED)?;
        let seqs = query
            .query_map(params![from, last], |r| r.get::<_, i64>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok((scanned, last, seqs))
    })?;
    if !seqs.is_empty() {
        store.write(|tx| {
            for seq in &seqs {
                for tier in [Tier::Hot, Tier::Cold] {
                    tx.touch_vector(*seq, tier)?;
                }
                tx.sql()
                    .execute("DELETE FROM vector_blobs WHERE seq=?", [seq])?;
                tx.sql()
                    .execute("DELETE FROM vector_items WHERE seq=?", [seq])?;
            }
            Ok(())
        })?;
    }
    let next = if scanned < RETIRE_BATCH {
        None
    } else {
        last.checked_add(1)
    };
    Ok((scanned, next))
}
/// One bounded batch from chunk rowid `from`: delete excluded episodes' chunk rows the
/// vector pass left vectorless, with their index failures. Rescanning is harmless;
/// deleted rows are simply gone. Same cursor contract as `retire_batch`.
fn retire_chunks(store: &Store, from: i64) -> Result<(i64, Option<i64>)> {
    let (scanned, last, ids) = store.read(|tx| {
        let (scanned, last) =
            tx.sql()
                .query_row("SELECT count(*),max(rowid) FROM (SELECT rowid FROM episode_chunks WHERE rowid>=?1 ORDER BY \
                    rowid LIMIT ?2)", params![from, RETIRE_BATCH], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?))
                })?;
        let Some(last) = last else {
            return Ok((0, from, Vec::new()));
        };
        let mut query = tx.sql().prepare(UNUSED)?;
        let ids = query
            .query_map(params![from, last], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok((scanned, last, ids))
    })?;
    if !ids.is_empty() {
        // Episode kind/metadata are immutable and excluded chunks get no new vectors;
        // a citation committed since the scan keeps its chunk.
        store.write(|tx| {
            for id in &ids {
                if tx.sql().execute("DELETE FROM episode_chunks WHERE id=?1 AND NOT EXISTS(SELECT 1 FROM node_stats s WHERE \
                    s.node_id=?1) AND NOT EXISTS(SELECT 1 FROM vector_items i WHERE i.target=?1)", [id])? == 1 {
                    tx.sql().execute("DELETE FROM index_failures WHERE target=?", [id])?;
                }
            }
            Ok(())
        })?;
    }
    let next = if scanned < RETIRE_BATCH {
        None
    } else {
        last.checked_add(1)
    };
    Ok((scanned, next))
}
fn commit_index(store: &Store, row: &Value, vector: &[f32; 768], hints: &[Value]) -> Result<()> {
    store.write(|tx| Indexer::commit_index_tx(tx, row, vector, hints))
}
impl Indexer {
    fn commit_index_tx(
        tx: &memento_core::WriteTxn<'_, '_>, row: &Value, vector: &[f32; 768], hints: &[Value],
    ) -> Result<()> {
        if !still_indexable(tx.sql(), row)? {
            return Ok(());
        }
        let exists: bool = tx.sql().query_row(
            "SELECT EXISTS(SELECT 1 FROM vector_items i JOIN vector_blobs b ON b.seq=i.seq WHERE \
                i.target=? AND i.kind=? AND i.version=?)",
            params![
                row["id"].as_str(),
                row["kind"].as_str(),
                row["version"].as_i64()
            ],
            |r| r.get(0),
        )?;
        if !exists {
            let existing: Option<i64> = tx
                .sql()
                .query_row(
                    "SELECT seq FROM vector_items WHERE target=? AND kind=? AND version=?",
                    params![
                        row["id"].as_str(),
                        row["kind"].as_str(),
                        row["version"].as_i64()
                    ],
                    |r| r.get(0),
                )
                .optional()?;
            let seq = match existing {
                Some(seq) => seq,
                None => {
                    tx.sql().execute(
                        "INSERT INTO vector_items(target,kind,version) VALUES(?,?,?)",
                        params![
                            row["id"].as_str(),
                            row["kind"].as_str(),
                            row["version"].as_i64()
                        ],
                    )?;
                    tx.sql().last_insert_rowid()
                }
            };
            let tier = if row["kind"] == "episode" {
                Tier::Cold
            } else {
                Tier::Hot
            };
            tx.put_vector(&VectorWrite {
                seq,
                target: row["id"].as_str().unwrap().into(),
                kind: match row["kind"].as_str() {
                    Some("node") => VectorKind::Node,
                    Some("candidate") => VectorKind::Candidate,
                    _ => VectorKind::Episode,
                },
                version: row["version"].as_i64().unwrap(),
                embedding: F32Blob::from_values(vector)?,
                current: true,
                tier,
            })?;
        }
        if row["kind"] == "candidate" {
            for hint in hints {
                let valid: bool = tx.sql().query_row(
                    "SELECT EXISTS(SELECT 1 FROM node_versions n WHERE n.id=? AND n.version=? AND n.type=? AND \
                        n.state='active' AND n.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=n.id) \
                        AND NOT EXISTS(SELECT 1 FROM forgotten_targets f WHERE f.target=n.id))",
                    params![
                        hint["target"].as_str(),
                        hint["version"].as_i64(),
                        row["type"].as_str()
                    ],
                    |r| r.get(0),
                )?;
                if valid {
                    tx.sql().execute(
                        "INSERT OR IGNORE INTO candidate_entity_matches VALUES(?,?,?,?,?,?,?,?)",
                        params![
                            row["id"].as_str(),
                            hint["target"].as_str(),
                            hint["version"].as_i64(),
                            hint["cosine"].as_f64(),
                            hint["name_match"].as_i64(),
                            format!(
                                "native-indexer/{}@{}",
                                memento_core::MODEL_ID,
                                memento_core::MODEL_REVISION
                            ),
                            "Tentative name/vector association only; no identity merge or primary assertion",
                            memento_core::now_utc()
                        ],
                    )?;
                }
            }
        }
        tx.sql().execute(
            "UPDATE index_failures SET resolved=1 WHERE target=? AND version=?",
            params![row["id"].as_str(), row["version"].as_i64()],
        )?;
        Ok(())
    }
}
fn still_indexable(db: &Connection, row: &Value) -> Result<bool> {
    for (source, _) in sources() {
        let eligible = db.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM ({source}) a WHERE a.id=? AND a.kind=? AND a.version=? AND \
                (a.text IS NULL OR a.text=?))"),
            params![
                row["id"].as_str(),
                row["kind"].as_str(),
                row["version"].as_i64(),
                row["text"].as_str()
            ],
            |r| r.get::<_, bool>(0),
        )?;
        if eligible {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use memento_domain::Graph;
    fn fixture() -> (tempfile::TempDir, Arc<Store>, Graph, String) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        let source = store
            .capture(
                serde_json::from_value(json!({
                    "source":"synthetic",
                    "event_id":"one",
                    "conversation_id":"thread",
                    "kind":"user",
                    "text":"Original exact source for revision tests",
                    "metadata":{}
                }))
                .unwrap(),
            )
            .unwrap();
        let graph = Graph::new(store.clone());
        (dir, store, graph, source.id)
    }
    #[test]
    fn raw_pool_new_unparked_index_unit_is_cold_without_reembedding_or_parking() {
        let (_dir, store, _graph, episode) = fixture();
        store
            .write(|tx| {
                tx.sql().execute(
                    "INSERT INTO episode_chunks VALUES('fresh-chunk',?,0,8)",
                    [&episode],
                )?;
                Ok(())
            })
            .unwrap();
        let mut vector = [0.; 768];
        vector[0] = 1.;
        commit_index(
            &store,
            &json!({"id":"fresh-chunk","kind":"episode","version":1,"text":"Original"}),
            &vector,
            &[],
        )
        .unwrap();
        store
            .read(|tx| {
                let (tier, bytes): (String, Vec<u8>) =
                    tx.sql()
                        .query_row("SELECT b.tier,b.embedding FROM vector_items i JOIN vector_blobs b ON b.seq=i.seq WHERE \
                            i.target='fresh-chunk'", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
                assert_eq!(tier, "cold");
                assert_eq!(bytes, F32Blob::from_values(&vector)?.as_bytes());
                assert_eq!(
                    tx.sql()
                        .query_row("SELECT count(*) FROM historical_parking", [], |r| r.get::<_, i64>(0))?,
                    0
                );
                Ok(())
            })
            .unwrap();
    }
    #[test]
    fn native_index_commit_is_idempotent_and_revalidates_old_version_after_encoding() {
        let (_dir, store, graph, episode) = fixture();
        let saved = graph
            .remember(
                serde_json::from_value(json!({
                    "command_id":"save",
                    "actor":"owner",
                    "why":"Grounded source",
                    "type":"knowledge",
                    "text":"Original assertion",
                    "scope":["personal"],
                    "evidence":[{"episode_id":episode,"quote":"Original exact source"}]
                }))
                .unwrap(),
            )
            .unwrap();
        let row = json!({"id":saved["id"],"kind":"node","version":1,"text":"Original assertion"});
        let mut vector = [0f32; 768];
        vector[0] = 1.;
        commit_index(&store, &row, &vector, &[]).unwrap();
        commit_index(&store, &row, &vector, &[]).unwrap();
        let bytes = store
            .read(|tx| {
                assert_eq!(
                    tx.sql()
                        .query_row("SELECT count(*) FROM vector_blobs", [], |r| r
                            .get::<_, i64>(0))?,
                    1
                );
                Ok(tx
                    .sql()
                    .query_row("SELECT embedding FROM vector_blobs", [], |r| {
                        r.get::<_, Vec<u8>>(0)
                    })?)
            })
            .unwrap();
        assert_eq!(bytes, F32Blob::from_values(&vector).unwrap().as_bytes());
        graph
            .supersede(
                serde_json::from_value(json!({
                    "command_id":"correct",
                    "actor":"owner",
                    "why":"Exact supported correction",
                    "old":saved["id"],
                    "kind":"correction",
                    "new":{"type":"knowledge","text":"Corrected assertion","scope":["personal"]},
                    "evidence":[{"episode_id":episode,"quote":"revision tests"}]
                }))
                .unwrap(),
            )
            .unwrap();
        // A vector encoded before the replacement cannot overwrite/recreate a stale unit.
        let stale = json!({"id":saved["id"],"kind":"node","version":1,"text":"Original assertion"});
        let mut changed = [0f32; 768];
        changed[1] = 1.;
        commit_index(&store, &stale, &changed, &[]).unwrap();
        assert_eq!(
            store
                .read(|tx| Ok(tx.sql().query_row(
                    "SELECT embedding FROM vector_blobs",
                    [],
                    |r| r.get::<_, Vec<u8>>(0)
                )?))
                .unwrap(),
            bytes
        );
    }
    #[test]
    fn forgotten_source_before_index_commit_excludes_candidate_without_creating_a_vector() {
        let (_dir, store, graph, episode) = fixture();
        store
            .command(
                &domain::context("extract".into(), "model-fixture".into(), "Synthetic candidate".into()),
                &json!({"kind":"fixture"}),
                |tx, commit| {
                    tx.sql().execute(
                        "INSERT INTO extraction_runs VALUES('run',?,?,'extract-v2','native','[]','{}',?)",
                        params![commit, episode, memento_core::now_utc()],
                    )?;
                    tx.sql().execute("INSERT INTO candidates(id,run_id,kind,type,text,confidence,why,scope) \
                        VALUES('candidate','run','memory','knowledge','Tentative source fact',0.8,'Exact synthetic \
                        source','[\"personal\"]')", [])?;
                    Ok(json!({}))
                },
            )
            .unwrap();
        let row = json!({
            "id":"candidate",
            "kind":"candidate",
            "version":1,
            "text":"Tentative source fact",
            "type":"knowledge"
        });
        let carrier = graph
            .remember(
                serde_json::from_value(json!({
                    "command_id":"carrier",
                    "actor":"owner",
                    "why":"Exact carrier evidence",
                    "type":"knowledge",
                    "text":"Source carrier assertion",
                    "scope":["personal"],
                    "evidence":[{"episode_id":episode,"quote":"Original exact source"}]
                }))
                .unwrap(),
            )
            .unwrap();
        let preview = graph
            .forget_preview(carrier["id"].as_str().unwrap())
            .unwrap();
        graph
            .forget(
                serde_json::from_value(json!({
                    "command_id":"forget",
                    "actor":"owner",
                    "why":"Explicit synthetic privacy fence",
                    "target":carrier["id"],
                    "token":preview["token"]
                }))
                .unwrap(),
            )
            .unwrap();
        let mut vector = [0f32; 768];
        vector[0] = 1.;
        commit_index(&store, &row, &vector, &[]).unwrap();
        assert_eq!(
            store
                .read(|tx| Ok(tx.sql().query_row(
                    "SELECT count(*) FROM vector_blobs",
                    [],
                    |r| r.get::<_, i64>(0)
                )?))
                .unwrap(),
            0
        );
    }
    const UNENCODABLE: &str = "Qzvunencodable";
    fn fixed(text: &str) -> Option<[f32; 768]> {
        let mut vector = [0f32; 768];
        vector[0] = 1.;
        (!text.contains(UNENCODABLE)).then_some(vector)
    }
    /// A store with one node, one candidate and three message episodes (one of them
    /// unencodable), and an indexer over a deterministic encoder.
    fn timed() -> (tempfile::TempDir, Arc<Store>, Arc<Indexer>) {
        let (dir, store, graph, episode) = fixture();
        for (event, kind, text) in [
            ("two", "assistant", "Wxyreplysentinel assistant passage"),
            ("three", "user", "Qzvunencodable user passage"),
        ] {
            store
                .capture(
                    serde_json::from_value(json!({
                        "source":"synthetic",
                        "event_id":event,
                        "conversation_id":"thread",
                        "kind":kind,
                        "text":text,
                        "metadata":{}
                    }))
                    .unwrap(),
                )
                .unwrap();
        }
        graph
            .remember(
                serde_json::from_value(json!({
                    "command_id":"save",
                    "actor":"owner",
                    "why":"Grounded source",
                    "type":"knowledge",
                    "text":"Jkqnodesentinel assertion",
                    "scope":["personal"],
                    "evidence":[{"episode_id":episode,"quote":"Original exact source"}]
                }))
                .unwrap(),
            )
            .unwrap();
        store
            .command(
                &domain::context("extract".into(), "model-fixture".into(), "Synthetic candidate".into()),
                &json!({"kind":"fixture"}),
                |tx, commit| {
                    tx.sql().execute(
                        "INSERT INTO extraction_runs VALUES('run',?,?,'extract-v2','native','[]','{}',?)",
                        params![commit, episode, memento_core::now_utc()],
                    )?;
                    tx.sql().execute("INSERT INTO candidates(id,run_id,kind,type,text,confidence,why,scope) \
                        VALUES('candidate-sentinel','run','memory','knowledge','Vbncandidatesentinel fact',0.8,'Exact \
                        synthetic source','[\"personal\"]')", [])?;
                    Ok(json!({}))
                },
            )
            .unwrap();
        let projection =
            Projection::open(store.clone(), memento_core::ModelSignature::pinned()).unwrap();
        projection
            .rebuild(Tier::Hot, &AtomicBool::new(false))
            .unwrap();
        let indexer = Indexer::with_encoder(
            store.clone(),
            projection,
            Encoder::Fixed(fixed),
            Arc::new(AtomicBool::new(false)),
        );
        (dir, store, indexer)
    }
    fn drain(indexer: &Indexer) {
        for _ in 0..64 {
            if !indexer.run_once().unwrap() {
                return;
            }
        }
        panic!("indexer did not go idle");
    }
    #[test]
    fn archive_switch_leaves_new_chunks_and_walk_unchanged() -> Result<()> {
        if !speech::enabled() || speech_chunks() {
            let child = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", "indexing::tests::archive_switch_leaves_new_chunks_and_walk_unchanged"])
                .env("MEMENTO_SPEECH_ONLY", "1")
                .env_remove("MEMENTO_SPEECH_CHUNKS")
                .status()?;
            assert!(child.success());
            return Ok(());
        }
        assert_eq!(walk_file(), WALK_FILE);
        assert_eq!(episode_source(), EPISODE);
        let (_dir, store, indexer) = timed();
        let id = store.capture(serde_json::from_value(json!({
            "source":"synthetic","event_id":"normal","conversation_id":"thread","kind":"assistant",
            "text":r#"{"risk_level":"low","outcome":"allow"}"#,"metadata":{}
        })).unwrap())?.id;
        indexer.prepare(&id, &Tally::default())?;
        store.read(|tx| {
            assert!(tx.sql().query_row("SELECT end>start FROM episode_chunks WHERE episode_id=?", [id], |r| r.get::<_,bool>(0))?);
            Ok(())
        })
    }
    #[test]
    fn speech_chunks_encode_dialogue_and_finish_silent_messages() -> Result<()> {
        if !speech_chunks() {
            let child = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", "indexing::tests::speech_chunks_encode_dialogue_and_finish_silent_messages"])
                .env("MEMENTO_SPEECH_CHUNKS", "1")
                .status()?;
            assert!(child.success());
            return Ok(());
        }
        let (_dir, store, _, _) = fixture();
        let baseline = json!({"top":0,"finished":0,"unchecked_to":0,"aside":[]});
        state_file::write(&store, WALK_FILE, baseline)?;
        let capture = |event: &str, text: &str, metadata: Value| {
            store.capture(serde_json::from_value(json!({
                "source":"synthetic","event_id":event,"conversation_id":"thread","kind":"assistant",
                "text":text,"metadata":metadata
            })).unwrap()).unwrap().id
        };
        let answer = capture("answer", r#"[{"type":"thinking","signature":"hidden"},{"type":"text","text":"Привет"}]"#, json!({}));
        let blank = capture("blank", r#"[{"type":"thinking","signature":"hidden"}]"#, json!({}));
        capture("skip", "hook", json!({"extraction_mode":"skip"}));
        capture("mixed", r#"[{"type":"text","text":"extra"},{"type":"tool_use","input":"hidden"}]"#, json!({"evidence_eligible":false}));
        let projection = Projection::open(store.clone(), memento_core::ModelSignature::pinned())?;
        projection.rebuild(Tier::Hot, &AtomicBool::new(false))?;
        let indexer = Indexer::with_encoder(store.clone(), projection, Encoder::Fixed(|text| {
            assert!(matches!(text, "Привет" | "Original exact source for revision tests"), "{text}");
            fixed(text)
        }), Arc::new(AtomicBool::new(false)));
        drain(&indexer);
        assert_eq!(state_file::read(&store, WALK_FILE).unwrap()["finished"], 0);
        assert_eq!(state_file::read(&store, walk_file()).unwrap()["finished"], 5);
        store.read(|tx| {
            let db = tx.sql();
            let query = "SELECT count(*) FROM episode_chunks x JOIN vector_items i ON i.target=x.id WHERE x.episode_id=?";
            assert_eq!(db.query_row(query, [&answer], |r|r.get::<_,i64>(0))?,1);
            assert_eq!(db.query_row(query, [&blank], |r|r.get::<_,i64>(0))?,0);
            for source in [None, Some("synthetic")] {
                let counts = status(db, source, false, true, false)?;
                assert_eq!(counts["total"], 2);
                assert_eq!(counts["indexed"], 2);
                assert_eq!(counts["unprepared_episodes"], 0);
                assert_eq!(counts["pending"], 0);
            }
            let waiting = waiting_messages(db)?;
            assert_eq!(waiting["waiting"],0);
            assert_eq!(waiting["waiting_blocks_and_summaries"],0);
            Ok(())
        })?;
        for n in 0..20 {
            capture(&format!("empty-{n}"), r#"{"type":"thinking","thinking":"hidden"}"#, json!({}));
        }
        let prepared = || store.read(|tx| Ok(tx.sql().query_row(
            "SELECT count(*) FROM episode_chunks x JOIN episodes e ON e.id=x.episode_id WHERE e.event_id LIKE 'empty-%'",
            [], |r| r.get::<_,i64>(0))?));
        let tally = Tally::default();
        assert!(matches!(indexer.episode_until(&tally, Instant::now())?, Pending::Unfinished));
        assert_eq!(prepared()?, 1);
        indexer.stop.store(true, Ordering::Release);
        assert!(matches!(indexer.episode_until(&tally, Instant::now()+Duration::from_secs(60))?, Pending::Unfinished));
        assert_eq!(prepared()?, 2);
        Ok(())
    }
    #[test]
    fn one_turn_indexes_the_waiting_messages_behind_memories_and_ends_with_its_share() {
        let messages = |store: &Store| -> i64 {
            store.read(|tx| Ok(tx.sql().query_row(
                "SELECT count(*) FROM vector_items v JOIN episode_chunks c ON c.id=v.target", [], |r| r.get(0),
            )?)).unwrap()
        };
        let (_dir, store, indexer) = timed();
        let waiting = |store: &Store| store.read(|tx| waiting_messages(tx.sql())).unwrap();
        assert_eq!(waiting(&store)["waiting"], 3);
        assert!(waiting(&store)["oldest_seconds"].as_i64().is_some_and(|age| (0..60).contains(&age)));
        // No time left still does one unit, and no more: the memory comes before messages.
        assert!(indexer.run_for(Duration::ZERO).unwrap());
        assert_eq!(messages(&store), 0);
        // One turn of the background thread, whatever job it runs next.
        assert!(indexer.run_for(Duration::from_secs(60)).unwrap());
        assert_eq!(messages(&store), 2);
        // The third one cannot be encoded: a failure, counted as such, and not a wait.
        assert_eq!(waiting(&store)["waiting"], 0);
        assert!(waiting(&store)["oldest_seconds"].is_null());
        assert!(!indexer.run_for(Duration::from_secs(60)).unwrap());
    }
    #[test]
    fn a_restart_goes_on_where_memories_were_checked_and_misses_none() {
        let (_dir, store, first) = timed();
        let restarted = || {
            Indexer::with_encoder(
                store.clone(), first.projection.clone(), Encoder::Fixed(fixed), Arc::default(),
            )
        };
        let candidates = |ids: std::ops::Range<i64>| {
            store.write(|tx| {
                for id in ids {
                    tx.sql().execute(
                        "INSERT INTO candidates SELECT ?1,run_id,kind,type,'Wxy '||?1,why,src,dst,confidence,\
                        valid_from,valid_to,scope FROM candidates LIMIT 1", [format!("c{id}")],
                    )?;
                }
                Ok(())
            }).unwrap();
        };
        let vector = |id: &str| -> bool {
            store.read(|tx| Ok(tx.sql().query_row(
                "SELECT EXISTS(SELECT 1 FROM vector_items WHERE target=? AND kind='candidate')", [id], |r| r.get(0),
            )?)).unwrap()
        };
        let place = |indexer: &Indexer| indexer.memories.lock().unwrap().checked;
        drain(&first);
        // Too little for a save: the next start checks all of it again.
        assert_eq!(place(&first), [1, 1]);
        assert_eq!(place(&restarted()), [0, 0]);
        // Decided ones need no vector and are passed in one step.
        candidates(2..2_001);
        store.write(|tx| {
            tx.sql().execute(
                "INSERT INTO candidate_decisions SELECT 'd'||id,id,(SELECT id FROM graph_commits LIMIT 1),\
                'reject',NULL,NULL FROM candidates WHERE id LIKE 'c%'", [],
            )?;
            Ok(())
        }).unwrap();
        drain(&first);
        assert_eq!(place(&first), [1, 2_000]);
        // New ones came while the service was down.
        candidates(2_001..2_003);
        let again = restarted();
        assert_eq!(place(&again), [0, 2_000 - MEMORIES_AGAIN]);
        drain(&again);
        assert!(vector("c2001") && vector("c2002") && !vector("c2000"));
        assert_eq!(place(&again), [1, 2_002]);
        // Another database's file, or a place that is gone, starts over.
        state_file::write(&store, MEMORIES_FILE, json!({"node":"gone","version":1,"candidate":"gone"})).unwrap();
        assert_eq!(place(&restarted()), [0, 0]);
        std::fs::write(store.data_dir().join(MEMORIES_FILE), "{}").unwrap();
        assert_eq!(place(&restarted()), [0, 0]);
    }
    fn only_line(lines: &Mutex<Vec<String>>) -> (String, Value) {
        let lines = lines.lock().unwrap();
        assert_eq!(lines.len(), 1, "{lines:?}");
        (lines[0].clone(), serde_json::from_str(&lines[0]).unwrap())
    }
    fn sorted(mut names: Vec<&str>) -> Vec<&str> {
        names.sort_unstable();
        names
    }
    fn names(value: &Value) -> Vec<&str> {
        sorted(
            value
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect(),
        )
    }
    #[test]
    fn index_timing_aggregates_units_by_kind_with_every_stage_once_per_interval() {
        let (_dir, store, indexer) = timed();
        let lines = indexer.lines.clone();
        drain(&indexer);
        let (vectors, failures): (i64, i64) = store
            .read(|tx| {
                Ok(tx.sql().query_row(
                    "SELECT (SELECT count(*) FROM vector_items i JOIN vector_blobs b ON b.seq=i.seq),(SELECT \
                        count(*) FROM index_failures WHERE resolved=0)",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?)
            })
            .unwrap();
        assert_eq!((vectors, failures), (4, 1));
        // Five units and several idle polls inside one interval print nothing yet.
        assert!(lines.lock().unwrap().is_empty());
        let later = Instant::now() + TIMING_INTERVAL;
        indexer.flush(later, false);
        let (_, record) = only_line(&lines);
        assert_eq!(
            names(&record),
            [
                "busy_us",
                "counts",
                "event",
                "interval_us",
                "reason",
                "stages_us"
            ]
        );
        assert_eq!(
            (&record["event"], &record["reason"]),
            (&json!("index_timing"), &json!("interval"))
        );
        let counts = &record["counts"];
        assert_eq!(names(counts), sorted(COUNTS.to_vec()));
        for (name, expected) in [
            ("node", 1),
            ("candidate", 1),
            ("episode", 2),
            ("failures", 1),
            ("errors", 0),
            ("prepared_episodes", 3),
            ("prepared_chunks", 3),
        ] {
            assert_eq!(counts[name], expected, "{name}: {record}");
        }
        // Two encoded chunks were sliced from their whole hydrated messages.
        let bytes = |text: &str| text.len() as u64;
        let chunks = bytes("Original exact source for revision tests")
            + bytes("Wxyreplysentinel assistant passage");
        assert_eq!(
            counts["hydrated_bytes"],
            chunks + bytes("Qzvunencodable user passage")
        );
        assert_eq!(
            counts["encoded_bytes"],
            chunks
                + bytes("Qzvunencodable user passage")
                + bytes("Jkqnodesentinel assertion")
                + bytes("Vbncandidatesentinel fact")
        );
        assert!(counts["calls"].as_u64().unwrap() >= 6, "{record}");
        let stages = &record["stages_us"];
        assert_eq!(names(stages), sorted(STAGES.to_vec()));
        let measured: u64 = STAGES.iter().map(|s| stages[*s].as_u64().unwrap()).sum();
        let busy = record["busy_us"].as_u64().unwrap();
        assert!(measured > 0 && measured <= busy, "{record}");
        assert!(busy <= record["interval_us"].as_u64().unwrap(), "{record}");
        assert!(record["interval_us"].as_u64().unwrap() >= 60_000_000);
        // A following interval without work prints nothing, however often it is polled.
        drain(&indexer);
        indexer.flush(later + TIMING_INTERVAL, false);
        assert_eq!(lines.lock().unwrap().len(), 1);
    }
    #[test]
    fn index_timing_line_holds_only_fixed_labels_and_numbers() {
        let (_dir, store, indexer) = timed();
        let lines = indexer.lines.clone();
        drain(&indexer);
        indexer.flush(Instant::now() + TIMING_INTERVAL, false);
        let (line, record) = only_line(&lines);
        let ids = store
            .read(|tx| {
                let mut query = tx.sql().prepare(
                    "SELECT id FROM episodes UNION ALL SELECT id FROM episode_chunks UNION ALL SELECT id \
                        FROM node_versions UNION ALL SELECT id FROM candidates UNION ALL SELECT event_id \
                        FROM episodes",
                )?;
                Ok(query
                    .query_map([], |r| r.get::<_, String>(0))?
                    .collect::<std::result::Result<Vec<_>, _>>()?)
            })
            .unwrap();
        assert_eq!(ids.len(), 3 + 3 + 1 + 1 + 3);
        for secret in ids.iter().map(String::as_str).chain([
            "sentinel",
            UNENCODABLE,
            "Original",
            "assertion",
            "passage",
            "synthetic",
            "thread",
        ]) {
            assert!(!line.contains(secret), "{secret}: {line}");
        }
        for (key, value) in record.as_object().unwrap() {
            match key.as_str() {
                "event" => assert_eq!(value, "index_timing"),
                "reason" => assert_eq!(value, "interval"),
                "stages_us" | "counts" => {
                    assert!(value.as_object().unwrap().values().all(Value::is_u64))
                }
                _ => assert!(value.is_u64(), "{key}"),
            }
        }
    }
    #[test]
    fn index_timing_line_survives_a_closed_stderr() {
        const CHILD: &str = "MEMENTO_INDEX_TIMING_CLOSED_STDERR";
        if std::env::var_os(CHILD).is_some() {
            // Child: stderr is a pipe nobody reads. Neither the interval line (background
            // jobs thread) nor the shutdown line (Drop) may panic.
            let (_dir, _store, indexer) = timed();
            let lines = indexer.lines.clone();
            drain(&indexer);
            indexer.flush(Instant::now() + TIMING_INTERVAL, false);
            assert_eq!(lines.lock().unwrap().len(), 1);
            let (_dir, _store, indexer) = timed();
            let lines = indexer.lines.clone();
            drain(&indexer);
            drop(indexer);
            assert_eq!(lines.lock().unwrap().len(), 1);
            return;
        }
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        // Uncaptured, so the line really reaches the closed descriptor.
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "indexing::tests::index_timing_line_survives_a_closed_stderr",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .stdout(std::process::Stdio::null())
            .stderr(writer)
            .status()
            .unwrap();
        assert!(status.success(), "{status}");
    }
    #[test]
    fn a_signature_gets_no_vectors_and_the_thought_beside_it_does() {
        let (_dir, store, indexer) = timed();
        let code = |seed: u32| (0..6000u32).map(|n| char::from(b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnop"[(n * n + n * seed) as usize % 39])).collect::<String>();
        let capture = |event: &str, thought: &str, code: &str| {
            let text = json!([{"type":"thinking","thinking":thought,"signature":code}]).to_string();
            store.capture(serde_json::from_value(json!({
                "source":"native:synthetic:claude","event_id":event,"conversation_id":"thinking","kind":"assistant","text":text,"metadata":{}
            })).unwrap()).unwrap().id
        };
        let empty = capture("empty", "", &code(3));
        let thought = capture("thought", "The boiler needs a new valve before winter.", &code(5));
        drain(&indexer);
        let chunks = |id: &str| store.read(|tx| records::rows(tx.sql(), "SELECT x.start,x.end,b.seq FROM episode_chunks x JOIN vector_items i ON \
            i.target=x.id JOIN vector_blobs b ON b.seq=i.seq WHERE x.episode_id=? ORDER BY x.start", [id])).unwrap();
        // Not one for every piece of the signature.
        for id in [&empty, &thought] {
            let rows = chunks(id);
            assert!((1..=2).contains(&rows.len()), "{rows:?}");
        }
        let text = store.read(|tx| tx.original_text(&thought)).unwrap().unwrap();
        let first = &chunks(&thought)[0];
        let kept = CharSpan { start: first["start"].as_u64().unwrap() as usize, end: first["end"].as_u64().unwrap() as usize }.slice(&text).unwrap();
        assert!(kept.contains("new valve before winter"), "{kept}");
        // The blank piece of the message without a thought is in no index.
        indexer.projection.rebuild(Tier::Cold, &AtomicBool::new(false)).unwrap();
        let mut vector = [0f32; 768];
        vector[0] = 1.;
        let (hits, searched) = indexer.projection.search_archive(&vector, 50, Pool::RawFallback, Instant::now() + Duration::from_secs(5), Instant::now() + Duration::from_secs(5), Duration::from_secs(5)).finish();
        searched.unwrap();
        let of = |id: &str| chunks(id).iter().filter(|row| hits.iter().any(|hit| row["seq"] == hit.seq)).count();
        // The speech archive excludes private thinking even when the chunk is stored.
        assert_eq!((of(&empty), of(&thought) > 0), (0, !speech::enabled()));
    }
    #[test]
    fn prepared_counts_only_chunks_this_call_inserted() {
        let (_dir, store, indexer) = timed();
        let id: String = store
            .read(|tx| {
                Ok(tx.sql().query_row(
                    "SELECT id FROM episodes e WHERE NOT EXISTS(SELECT 1 FROM episode_chunks c WHERE \
                        c.episode_id=e.id) ORDER BY seq LIMIT 1",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        let chunks = || {
            store
                .read(|tx| {
                    Ok(tx.sql().query_row(
                        "SELECT count(*) FROM episode_chunks WHERE episode_id=?",
                        [&id],
                        |r| r.get::<_, u64>(0),
                    )?)
                })
                .unwrap()
        };
        let counted = |tally: &Tally| {
            (
                tally.counts[Count::PreparedEpisodes as usize].get(),
                tally.counts[Count::PreparedChunks as usize].get(),
            )
        };
        let tally = Tally::default();
        indexer.prepare(&id, &tally).unwrap();
        let inserted = chunks();
        assert!(inserted > 0);
        assert_eq!(counted(&tally), (1, inserted));
        // Chunked meanwhile (a concurrent chunking won): nothing inserted, nothing counted.
        let tally = Tally::default();
        indexer.prepare(&id, &tally).unwrap();
        assert_eq!(chunks(), inserted);
        assert_eq!(counted(&tally), (0, 0));
    }
    #[test]
    fn index_timing_flushes_once_at_shutdown_and_never_without_work() {
        // Stop seen by the next call: the open interval is printed, then nothing more.
        let (_dir, _store, indexer) = timed();
        let lines = indexer.lines.clone();
        drain(&indexer);
        indexer.stop.store(true, Ordering::Release);
        assert!(!indexer.run_once().unwrap());
        assert!(!indexer.run_once().unwrap());
        let (_, record) = only_line(&lines);
        assert_eq!(record["reason"], "shutdown");
        assert_eq!(
            (&record["counts"]["episode"], &record["counts"]["failures"]),
            (&json!(2), &json!(1))
        );
        drop(indexer);
        assert_eq!(lines.lock().unwrap().len(), 1);
        // The worker may exit without another call: dropping the indexer flushes.
        let (_dir, _store, indexer) = timed();
        let lines = indexer.lines.clone();
        drain(&indexer);
        drop(indexer);
        let (_, record) = only_line(&lines);
        assert_eq!(record["reason"], "shutdown");
        assert_eq!(record["counts"]["node"], 1);
        // A restart over indexed data repeats no finished retirement and encodes nothing.
        let (_dir, _store, first) = timed();
        drain(&first);
        let indexer = Indexer::with_encoder(
            first.store.clone(),
            first.projection.clone(),
            Encoder::Fixed(fixed),
            Arc::new(AtomicBool::new(false)),
        );
        let lines = indexer.lines.clone();
        drain(&indexer);
        let retired = indexer.timings.lock().unwrap().counts[Count::RetireBatches as usize];
        assert_eq!(retired, 0);
        indexer.flush(Instant::now() + TIMING_INTERVAL, false);
        drop(indexer);
        assert!(lines.lock().unwrap().is_empty());
        // An indexer that processed nothing stays silent at every exit.
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        let projection =
            Projection::open(store.clone(), memento_core::ModelSignature::pinned()).unwrap();
        projection
            .rebuild(Tier::Hot, &AtomicBool::new(false))
            .unwrap();
        let indexer = Indexer::with_encoder(
            store,
            projection,
            Encoder::Fixed(fixed),
            Arc::new(AtomicBool::new(false)),
        );
        let lines = indexer.lines.clone();
        drain(&indexer);
        indexer.flush(Instant::now() + TIMING_INTERVAL, false);
        drop(indexer);
        assert!(lines.lock().unwrap().is_empty());
    }
}

/// Exact current index-unit counts. Reads metadata/covering indexes, not source bodies.
pub fn status(
    db: &Connection,
    source: Option<&str>,
    error: bool,
    hot_ready: bool,
    cold_ready: bool,
) -> Result<Value> {
    // Source membership intentionally accepts evidence from any version. The
    // episode branch is qualified before chunk expansion, while segment source
    // membership belongs to its parent node. DISTINCT keeps unit counts exact.
    let prefix = if source.is_some() {
        "source_targets AS MATERIALIZED (SELECT DISTINCT g.target FROM episodes e INDEXED BY \
            episodes_status_cover_v1 CROSS JOIN graph_evidence g WHERE e.source=?1 AND \
            g.episode_id=e.id)"
    } else {
        "forgotten_episode_ids AS MATERIALIZED (SELECT DISTINCT e.id FROM forgotten_sources f CROSS \
            JOIN episodes e WHERE e.source=f.source AND e.event_id=f.event_id)"
    };
    let membership = |target: &str| {
        if source.is_some() {
            format!("{target} IN (SELECT target FROM source_targets)")
        } else {
            "1".to_owned()
        }
    };
    let (episode_index, episode_filter) = if source.is_some() {
        (
            "episodes_status_cover_v1",
            concat!(
                "e.source=?1 AND ",
                message!("e"),
                " AND NOT EXISTS(SELECT 1 FROM forgotten_sources f WHERE f.source=e.source AND \
                f.event_id=e.event_id)"
            ),
        )
    } else {
        (
            "episodes_status_indexable_v2",
            concat!(
                "?1 IS NULL AND ",
                message!("e"),
                " AND NOT EXISTS(SELECT 1 FROM forgotten_episode_ids f WHERE f.id=e.id)"
            ),
        )
    };
    // All three joined keys are unique. A no-chunk episode contributes only to
    // unprepared_episodes; absent/current=0 embeddings remain pending or failed.
    // No intermediate per-unit state table or repeated episode anti-join is needed.
    let sql = format!(
        "WITH {prefix},indexable AS (SELECT n.id,'node' AS kind,n.version,n.id AS rank_target FROM \
            node_versions n WHERE n.state='active' AND n.type<>'media' AND n.version=(SELECT \
            max(x.version) FROM node_versions x WHERE x.id=n.id) AND NOT EXISTS(SELECT 1 FROM \
            forgotten_targets f WHERE f.target=n.id) AND {nodes} UNION ALL SELECT \
            c.id,'candidate',1,c.id FROM candidates c WHERE {ACTIVE_CANDIDATE} AND {candidates} UNION \
            ALL SELECT x.id,'episode',1,x.id FROM episodes e INDEXED BY {episode_index} LEFT JOIN \
            episode_chunks x ON x.episode_id=e.id WHERE {episode_filter}{pieces} UNION ALL SELECT \
            s.id,'segment',1,n.id FROM segments s JOIN node_versions n ON n.id=s.node_id WHERE \
            n.state='active' AND n.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=n.id) \
            AND NOT EXISTS(SELECT 1 FROM forgotten_targets f WHERE f.target=n.id) AND {visible} AND \
            {nodes}) SELECT count(a.id) AS total,coalesce(sum(b.seq IS NOT NULL),0) AS \
            indexed,coalesce(sum(a.id IS NOT NULL AND b.seq IS NULL AND f.target IS NULL),0) AS \
            pending,coalesce(sum(a.id IS NOT NULL AND b.seq IS NULL AND f.target IS NOT NULL),0) AS \
            failed,coalesce(sum(a.id IS NULL),0) AS unprepared_episodes FROM indexable a LEFT JOIN \
            vector_items i ON i.target=a.id AND i.kind=a.kind AND i.version=a.version LEFT JOIN \
            vector_blobs b INDEXED BY vector_blobs_status_current_v1 ON b.seq=i.seq AND b.current=1 \
            LEFT JOIN index_failures f ON f.target=a.id AND f.version=a.version AND f.resolved=0",
        nodes = membership("n.id"),
        candidates = membership("c.id"),
        pieces = if speech_chunks() { " AND (x.id IS NULL OR x.start<x.end)" } else { "" },
        visible = memento_ann::eligibility::visible_sql("n.id")
    );
    let mut result = records::one(db, &sql, [source])?
        .ok_or(Error::Unavailable("Index counts are unavailable"))?;
    records::merge(&mut result, live_fields(error, hot_ready, cold_ready));
    Ok(result)
}
/// Newest records looked at for messages that wait for their vector.
const RECENT: i64 = 100_000;
/// Messages among the newest records that cannot be found by meaning yet, and since when the
/// oldest of them waits. The count of the whole store above takes minutes on a large one and
/// is hours old when it is read, so it did not show that new messages got no vectors.
pub fn waiting_messages(db: &Connection) -> Result<Value> {
    let sql = concat!(
        "SELECT coalesce(sum(NOT ",
        aside!("e"),
        "),0) AS waiting,CAST(round((julianday('now')-min(CASE WHEN NOT ",
        aside!("e"),
        " THEN julianday(e.captured_at) END))*86400) AS INTEGER) AS oldest_seconds,coalesce(sum(",
        aside!("e"),
        "),0) AS waiting_blocks_and_summaries,?1 AS among_newest_records FROM episodes e \
        WHERE e.seq>(SELECT coalesce(max(seq),0) FROM episodes)-?1 AND ",
        message!("e"),
        " AND NOT EXISTS(SELECT 1 FROM forgotten_sources f WHERE f.source=e.source AND f.event_id=e.event_id) \
        AND NOT EXISTS(SELECT 1 FROM episode_chunks x JOIN vector_items i ON i.target=x.id AND i.kind='episode' \
        AND i.version=1 JOIN vector_blobs b INDEXED BY vector_blobs_status_current_v1 ON b.seq=i.seq \
        AND b.current=1 WHERE x.episode_id=e.id) AND (?2=0 OR NOT EXISTS(SELECT 1 FROM episode_chunks x \
        WHERE x.episode_id=e.id AND x.start=x.end)) AND NOT EXISTS(SELECT 1 FROM episode_chunks x JOIN \
        index_failures f ON f.target=x.id AND f.version=1 AND f.resolved=0 WHERE x.episode_id=e.id)"
    );
    records::one(db, sql, params![RECENT, speech_chunks()])?.ok_or(Error::Unavailable("Index counts are unavailable"))
}
/// Live worker/search readiness, independent of the unit counts.
pub fn live_fields(error: bool, hot_ready: bool, cold_ready: bool) -> Value {
    json!({
        "available":true,
        "error":if error {Some("NativeIndexingError")}else{None},
        "search": {
            "engine":"qdrant-edge",
            "ready":hot_ready,
            "cold_ready":cold_ready,
            "error":if hot_ready {None}else{Some("not_ready")}
        }
    })
}
#[cfg(test)]
mod status_tests {
    use super::*;
    use memento_domain::Graph;
    #[test]
    fn index_status_counts_current_units_and_unprepared_sources_without_body_hydration() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        let graph = Graph::new(store.clone());
        let source = store
            .capture(
                serde_json::from_value(json!({
                    "source":"synthetic",
                    "event_id":"status",
                    "conversation_id":"thread",
                    "kind":"user",
                    "text":"Known source quote",
                    "metadata":{}
                }))
                .unwrap(),
            )
            .unwrap();
        let mut saved = Vec::new();
        for key in ["indexed", "pending"] {
            saved.push(
                graph
                    .remember(
                        serde_json::from_value(json!({
                            "command_id":key,
                            "actor":"owner",
                            "why":"Exact status fixture",
                            "type":"knowledge",
                            "text":format!("{key} source assertion"),
                            "scope":["personal"],
                            "evidence":[{"episode_id":source.id,"quote":"Known source quote"}]
                        }))
                        .unwrap(),
                    )
                    .unwrap(),
            );
        }
        let mut vector = [0f32; 768];
        vector[0] = 1.;
        commit_index(&store, &json!({"id":saved[0]["id"],"kind":"node","version":1,"text":"indexed source assertion"}), &vector, &[]).unwrap();
        store
            .read(|tx| {
                let actual = status(tx.sql(), Some("synthetic"), false, true, false)?;
                assert_eq!(actual["total"], 2);
                assert_eq!(actual["indexed"], 1);
                assert_eq!(actual["pending"], 1);
                assert_eq!(actual["failed"], 0);
                assert_eq!(actual["unprepared_episodes"], 1);
                assert_eq!(actual["search"]["ready"], true);
                assert_eq!(actual["search"]["cold_ready"], false);
                let other = status(tx.sql(), Some("other-source"), false, true, false)?;
                assert_eq!(other["total"], 0);
                assert_eq!(other["unprepared_episodes"], 0);
                Ok(())
            })
            .unwrap();
    }
    /// The next message, with as many slices as it takes.
    fn walked(store: &Store, walk: &mut Walk) -> Option<(i64, String, bool)> {
        loop {
            match store.read(|tx| walk.next(tx.sql(), Instant::now())).unwrap() {
                Next::Message(seq, id, chunked) => return Some((seq, id, chunked)),
                Next::Unfinished => {}
                Next::Nothing => return None,
            }
        }
    }
    #[test]
    fn a_finished_archive_is_checked_in_slices_that_let_new_messages_in_and_only_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        let capture = |event: &str| {
            store.capture(serde_json::from_value(json!({
                "source":"synthetic", "event_id":event, "conversation_id":"walk", "kind":"user", "text":event, "metadata":{}
            })).unwrap()).unwrap().id
        };
        // Stands in for a vector: nothing is left to do for this message.
        let finish = |id: &str| {
            store.write(|tx| {
                tx.sql().execute("INSERT INTO episode_chunks VALUES(?1,?1,0,1)", [id])?;
                tx.sql().execute("INSERT INTO index_failures VALUES(?,1,1,'Fixture',0,0)", [id])?;
                Ok(())
            }).unwrap();
        };
        let waits = capture("the oldest one waits");
        for n in 0..200 {
            finish(&capture(&format!("finished {n}")));
        }
        let mut walk = Walk::load(&store);
        let slice = |walk: &mut Walk| {
            let next = store.read(|tx| walk.next(tx.sql(), Instant::now())).unwrap();
            walk.keep(&store);
            next
        };
        for _ in 0..50 {
            assert!(matches!(slice(&mut walk), Next::Unfinished));
        }
        let arrival = capture("new");
        assert!(matches!(slice(&mut walk), Next::Message(_, id, false) if id == arrival));
        assert_eq!(walk.unchecked.len(), 152);
        // Not saved while the new one is under way: the archive would be checked again.
        walk.unsaved = WALK_SAVE;
        walk.keep(&store);
        assert_eq!(walk.unsaved, WALK_SAVE);
        finish(&arrival);
        assert!(matches!(slice(&mut walk), Next::Unfinished));
        assert_eq!(walk.unsaved, 0);
        // Stopped here, the next run goes on from the saved position.
        let mut walk = Walk::load(&store);
        assert!(matches!(slice(&mut walk), Next::Unfinished));
        assert_eq!(walk.unchecked.len(), 150);
        assert_eq!(walked(&store, &mut walk).unwrap().1, waits);
        finish(&waits);
        assert!(walked(&store, &mut walk).is_none());
        walk.keep(&store);
        // Checked to its end: a restart looks at newer records only.
        let mut walk = Walk::load(&store);
        assert!(matches!(slice(&mut walk), Next::Nothing));
        assert_eq!(walk.unsaved, 0);
        let later = capture("after the restart");
        assert!(matches!(slice(&mut walk), Next::Message(_, id, false) if id == later));
        assert_eq!(walk.unchecked.len(), 1);
    }
    #[test]
    fn what_was_said_gets_its_vector_before_thinking_blocks_and_summaries() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        let capture = |event: &str, kind: &str, text: &str| {
            store.capture(serde_json::from_value(json!({
                "source":"native:synthetic:claude", "event_id":event, "conversation_id":"walk", "kind":kind,
                "text":text, "metadata":{}
            })).unwrap()).unwrap().id
        };
        let said = capture("said", "user", "The kiln stays closed on Friday");
        let answer = capture("answer", "assistant", "Noted: closed on Friday");
        let thinking = capture("thinking", "assistant", r#"[{"type":"thinking","thinking":"","signature":"EqoBCkgIBRABGAIiQA"}]"#);
        let summary = capture("summary", "user", "This session is being continued from a previous conversation that ran out of context.");
        let waiting = || store.read(|tx| waiting_messages(tx.sql())).unwrap();
        assert_eq!((&waiting()["waiting"], &waiting()["waiting_blocks_and_summaries"]), (&json!(2), &json!(2)));
        let mut walk = Walk::default();
        let mut next = || {
            let found = walked(&store, &mut walk)?.1;
            // A row waiting for a retry is no longer served: stands in for its vector.
            store.write(|tx| {
                tx.sql().execute("INSERT INTO episode_chunks VALUES(?1,?1,0,1)", [&found])?;
                tx.sql().execute("INSERT INTO index_failures VALUES(?,1,1,'Fixture',0,0)", [&found])?;
                Ok(())
            }).unwrap();
            Some(found)
        };
        assert_eq!(next(), Some(answer));
        assert_eq!(next(), Some(said));
        assert_eq!(next(), Some(summary));
        // Said meanwhile: before the thinking that is still left.
        let arrival = capture("arrival", "user", "Open it on Monday");
        assert_eq!(next(), Some(arrival));
        assert_eq!(next(), Some(thinking));
        assert_eq!(next(), None);
        assert_eq!(waiting()["waiting"], 0);
    }
    #[test]
    fn episode_walk_serves_newest_first_and_arrivals_before_the_backlog() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        let capture = |event: &str, kind: &str, metadata: Value| {
            store
                .capture(
                    serde_json::from_value(json!({
                        "source":"synthetic",
                        "event_id":event,
                        "conversation_id":"thread",
                        "kind":kind,
                        "text":format!("Text {event}"),
                        "metadata":metadata
                    }))
                    .unwrap(),
                )
                .unwrap()
                .id
        };
        let old = capture("old", "user", json!({}));
        let mid = capture("mid", "assistant", json!({}));
        capture("tool", "tool", json!({"extraction_mode":"tool_output"}));
        let new = capture("new", "user", json!({}));
        let chunk = |episode: &str| {
            store
                .write(|tx| {
                    tx.sql().execute(
                        "INSERT INTO episode_chunks VALUES(?,?,0,4)",
                        params![format!("chunk-{episode}"), episode],
                    )?;
                    Ok(())
                })
                .unwrap()
        };
        let embed = |episode: &str| {
            let mut vector = [0f32; 768];
            vector[0] = 1.;
            store
                .write(|tx| {
                    let seq: i64 = tx.sql().query_row(
                        "SELECT coalesce(max(seq),0)+1 FROM vector_items",
                        [],
                        |r| r.get(0),
                    )?;
                    tx.put_vector(&VectorWrite {
                        seq,
                        target: format!("chunk-{episode}"),
                        kind: VectorKind::Episode,
                        version: 1,
                        current: true,
                        tier: Tier::Cold,
                        embedding: F32Blob::from_values(&vector)?,
                    })?;
                    Ok(())
                })
                .unwrap()
        };
        let mut walk = Walk::default();
        let mut next = || {
            walked(&store, &mut walk).map(|(_, id, chunked)| (id, chunked))
        };
        chunk(&old);
        chunk(&mid);
        // The newest message episode comes first, even before it has chunks.
        assert_eq!(next(), Some((new.clone(), false)));
        chunk(&new);
        assert_eq!(next(), Some((new.clone(), true)));
        embed(&new);
        assert_eq!(next(), Some((mid.clone(), true)));
        // A message captured meanwhile is served before the backlog resumes.
        let arrival = capture("arrival", "user", json!({}));
        assert_eq!(next(), Some((arrival.clone(), false)));
        chunk(&arrival);
        embed(&arrival);
        assert_eq!(next(), Some((mid.clone(), true)));
        // A chunk awaiting its failure retry does not hold the walk.
        store
            .write(|tx| {
                tx.sql().execute(
                    "INSERT INTO index_failures VALUES(?,1,1,'Fixture',0,0)",
                    [format!("chunk-{mid}")],
                )?;
                Ok(())
            })
            .unwrap();
        assert_eq!(next(), Some((old.clone(), true)));
        embed(&old);
        assert_eq!(next(), None);
        // The archive is listed from the message index alone.
        store
            .read(|tx| {
                let mut query = tx.sql().prepare(&format!("EXPLAIN QUERY PLAN {LISTED}"))?;
                let plan = query
                    .query_map([0, 100], |r| r.get::<_, String>(3))?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                assert!(plan[0].contains("USING INDEX episodes_status_indexable_v2"), "{plan:?}");
                Ok(())
            })
            .unwrap();
    }
    #[test]
    fn only_messages_are_raw_index_units_and_older_excluded_vectors_retire() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        let capture = |event: &str, kind: &str, text: &str, metadata: Value| {
            store
                .capture(
                    serde_json::from_value(json!({
                        "source":"synthetic",
                        "event_id":event,
                        "conversation_id":"thread",
                        "kind":kind,
                        "text":text,
                        "metadata":metadata
                    }))
                    .unwrap(),
                )
                .unwrap()
                .id
        };
        let episodes = [
            capture("user", "user", "Human message", json!({})),
            capture(
                "reply",
                "assistant",
                "Assistant reply",
                json!({"extraction_mode":"message"}),
            ),
            capture(
                "tool",
                "tool",
                "Tool output",
                json!({"extraction_mode":"tool_output"}),
            ),
            capture(
                "call",
                "assistant",
                "[{\"type\":\"toolCall\"}]",
                json!({"extraction_mode":"message","evidence_eligible":false}),
            ),
            capture(
                "hook",
                "user",
                "Hook context",
                json!({"extraction_mode":"skip"}),
            ),
        ];
        capture("unchunked", "user", "Waiting message", json!({}));
        capture(
            "unchunked-tool",
            "tool",
            "Waiting output",
            json!({"extraction_mode":"tool_output"}),
        );
        let mut vector = [0f32; 768];
        vector[0] = 1.;
        // Chunks and vectors written before the message-only rule.
        store
            .write(|tx| {
                for (seq, episode) in episodes.iter().enumerate() {
                    tx.sql().execute(
                        "INSERT INTO episode_chunks VALUES(?,?,0,4)",
                        params![format!("chunk-{seq}"), episode],
                    )?;
                    tx.put_vector(&VectorWrite {
                        seq: seq as i64,
                        target: format!("chunk-{seq}"),
                        kind: VectorKind::Episode,
                        version: 1,
                        current: true,
                        tier: Tier::Cold,
                        embedding: F32Blob::from_values(&vector)?,
                    })?;
                }
                Ok(())
            })
            .unwrap();
        let counts = |store: &Store| {
            store
                .read(|tx| {
                    let global = status(tx.sql(), None, false, true, false)?;
                    let source = status(tx.sql(), Some("synthetic"), false, true, false)?;
                    assert_eq!(global["total"], source["total"]);
                    assert_eq!(global["unprepared_episodes"], 1);
                    assert_eq!(source["unprepared_episodes"], 1);
                    let units = sources()[2].0.clone();
                    let mut query = tx
                        .sql()
                        .prepare(&format!("SELECT id FROM ({units}) ORDER BY id"))?;
                    let ids = query
                        .query_map([], |r| r.get::<_, String>(0))?
                        .collect::<std::result::Result<Vec<_>, _>>()?;
                    assert_eq!(ids, ["chunk-0", "chunk-1"]);
                    Ok((
                        global["total"].as_i64().unwrap(),
                        global["indexed"].as_i64().unwrap(),
                    ))
                })
                .unwrap()
        };
        assert_eq!(counts(&store), (2, 2));
        let events = |store: &Store| {
            store
                .read(|tx| {
                    Ok(tx
                        .sql()
                        .query_row("SELECT count(*) FROM projection_events", [], |r| {
                            r.get::<_, i64>(0)
                        })?)
                })
                .unwrap()
        };
        let before = events(&store);
        assert_eq!(retire_batch(&store, i64::MIN).unwrap(), (5, None));
        store
            .read(|tx| {
                let mut query = tx.sql().prepare("SELECT i.target FROM vector_items i JOIN vector_blobs b ON b.seq=i.seq ORDER BY i.target")?;
                let kept = query
                    .query_map([], |r| r.get::<_, String>(0))?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                assert_eq!(kept, ["chunk-0", "chunk-1"]);
                assert_eq!(
                    tx.sql()
                        .query_row("SELECT count(*) FROM vector_items", [], |r| r.get::<_, i64>(0))?,
                    2
                );
                assert_eq!(
                    tx.sql()
                        .query_row("SELECT count(*) FROM episode_chunks", [], |r| r.get::<_, i64>(0))?,
                    5
                );
                Ok(())
            })
            .unwrap();
        // Each removed seq notifies both tiers, so the projection drops its points.
        assert_eq!(events(&store) - before, 6);
        assert_eq!(counts(&store), (2, 2));
        assert_eq!(retire_batch(&store, i64::MIN).unwrap(), (2, None));
        assert_eq!(events(&store) - before, 6);
    }
    #[test]
    fn excluded_chunk_rows_retire_once_vectorless_keeping_cited_references() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        let capture = |event: &str, kind: &str, text: &str, metadata: Value| {
            store
                .capture(
                    serde_json::from_value(json!({
                        "source":"synthetic",
                        "event_id":event,
                        "conversation_id":"thread",
                        "kind":kind,
                        "text":text,
                        "metadata":metadata
                    }))
                    .unwrap(),
                )
                .unwrap()
                .id
        };
        let user = capture("user", "user", "Human message", json!({}));
        let tool = capture(
            "tool",
            "tool",
            "Tool output listing",
            json!({"extraction_mode":"tool_output"}),
        );
        let call = capture(
            "call",
            "assistant",
            "[{\"type\":\"toolCall\"}]",
            json!({"extraction_mode":"message","evidence_eligible":false}),
        );
        let hook = capture(
            "hook",
            "user",
            "Hook context",
            json!({"extraction_mode":"skip"}),
        );
        let (user, tool, call, hook) = (user.as_str(), tool.as_str(), call.as_str(), hook.as_str());
        let chunks: [(&str, &str, i64); 8] = [
            ("message", user, 0),
            ("tool", tool, 0),
            ("vector", tool, 4),
            ("cited", tool, 8),
            ("shown", tool, 12),
            ("call", call, 0),
            ("hook", hook, 0),
            ("orphan", "missing", 0),
        ];
        let mut vector = [0f32; 768];
        vector[0] = 1.;
        store
            .write(|tx| {
                for (name, episode, start) in chunks {
                    tx.sql().execute(
                        "INSERT INTO episode_chunks VALUES(?,?,?,?)",
                        params![format!("chunk-{name}"), episode, start, start + 4],
                    )?;
                }
                for (seq, name) in [(1, "message"), (2, "vector")] {
                    tx.put_vector(&VectorWrite {
                        seq,
                        target: format!("chunk-{name}"),
                        kind: VectorKind::Episode,
                        version: 1,
                        current: true,
                        tier: Tier::Cold,
                        embedding: F32Blob::from_values(&vector)?,
                    })?;
                }
                tx.sql().execute(
                    "INSERT INTO node_stats(node_id,access_count,last_cited_at) \
                    VALUES('chunk-cited',1,'2026-11-01T00:00:00+00:00')",
                    [],
                )?;
                tx.sql().execute(
                    "INSERT INTO query_feedback VALUES('query','chunk-shown',1,0)",
                    [],
                )?;
                tx.sql().execute(
                    "INSERT INTO index_failures VALUES('chunk-tool',1,1,'Fixture',0,0)",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        let remaining = |store: &Store| {
            store
                .read(|tx| {
                    let mut query = tx
                        .sql()
                        .prepare("SELECT id FROM episode_chunks ORDER BY id")?;
                    Ok(query
                        .query_map([], |r| r.get::<_, String>(0))?
                        .collect::<std::result::Result<Vec<_>, _>>()?)
                })
                .unwrap()
        };
        // Ordinary writes still cannot delete messages, vector-bearing or cited chunks.
        for id in ["chunk-message", "chunk-vector", "chunk-cited"] {
            let error = store
                .write(|tx| {
                    tx.sql()
                        .execute("DELETE FROM episode_chunks WHERE id=?", [id])?;
                    Ok(())
                })
                .unwrap_err();
            assert!(
                format!("{error:?}").contains("graph history is immutable"),
                "{error:?}"
            );
        }
        assert_eq!(remaining(&store).len(), 8);
        assert_eq!(retire_chunks(&store, i64::MIN).unwrap(), (8, None));
        assert_eq!(
            remaining(&store),
            [
                "chunk-cited",
                "chunk-message",
                "chunk-orphan",
                "chunk-shown",
                "chunk-vector"
            ]
        );
        store
            .read(|tx| {
                assert_eq!(
                    tx.sql()
                        .query_row("SELECT count(*) FROM index_failures", [], |r| r
                            .get::<_, i64>(0))?,
                    0
                );
                // A cited excluded chunk still resolves to its exact span.
                let cited = domain::history(tx.sql(), tx.data_dir(), "chunk-cited")?;
                assert_eq!(cited[0]["chunk_id"], "chunk-cited");
                assert_eq!(cited[0]["episode_id"], tool);
                assert_eq!(cited[0]["text"], "put ");
                // Literal hits on a removed chunk fall back to an episode span.
                let hit = records::matched_passage(tx, &tool, "Tool", false)?.unwrap();
                assert_eq!(hit["id"], tool);
                assert!(hit["chunk_id"].is_null());
                assert_eq!(
                    domain::history(tx.sql(), tx.data_dir(), &tool)?[0]["text"],
                    "Tool output listing"
                );
                Ok(())
            })
            .unwrap();
        // Repeating is a no-op; the vector pass must run first for a vector-bearing chunk.
        assert_eq!(retire_chunks(&store, i64::MIN).unwrap(), (5, None));
        assert_eq!(retire_batch(&store, i64::MIN).unwrap(), (2, None));
        assert_eq!(retire_chunks(&store, i64::MIN).unwrap(), (5, None));
        assert_eq!(
            remaining(&store),
            [
                "chunk-cited",
                "chunk-message",
                "chunk-orphan",
                "chunk-shown"
            ]
        );
    }
    #[test]
    fn chunk_retirement_takes_bounded_batches_and_resumes_by_rescanning() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        let tool = store
            .capture(
                serde_json::from_value(json!({
                    "source":"synthetic",
                    "event_id":"tool",
                    "conversation_id":"thread",
                    "kind":"tool",
                    "text":"x".repeat(700),
                    "metadata":{"extraction_mode":"tool_output"}
                }))
                .unwrap(),
            )
            .unwrap()
            .id;
        let total = RETIRE_BATCH + 100;
        store
            .write(|tx| {
                for start in 0..total {
                    tx.sql().execute(
                        "INSERT INTO episode_chunks VALUES(?,?,?,?)",
                        params![format!("chunk-{start}"), tool, start, start + 1],
                    )?;
                }
                Ok(())
            })
            .unwrap();
        let count = |store: &Store| {
            store
                .read(|tx| {
                    Ok(tx
                        .sql()
                        .query_row("SELECT count(*) FROM episode_chunks", [], |r| {
                            r.get::<_, i64>(0)
                        })?)
                })
                .unwrap()
        };
        // One write deletes at most one batch, then releases the writer.
        let (scanned, next) = retire_chunks(&store, i64::MIN).unwrap();
        assert_eq!(scanned, RETIRE_BATCH);
        assert_eq!(count(&store), 100);
        store
            .capture(
                serde_json::from_value(json!({
                    "source":"synthetic",
                    "event_id":"between",
                    "conversation_id":"thread",
                    "kind":"user",
                    "text":"Captured between batches",
                    "metadata":{}
                }))
                .unwrap(),
            )
            .unwrap();
        // An interruption restarts from the beginning; deleted rows are not revisited.
        assert_eq!(retire_chunks(&store, i64::MIN).unwrap(), (100, None));
        assert_eq!(count(&store), 0);
        assert!(next.is_some());
        assert_eq!(retire_chunks(&store, next.unwrap()).unwrap(), (0, None));
    }
}

// The ordinary worker alone resolves stale/already-complete failures. Metadata-only
// vectors remain due until their actual embedding is durably committed.
pub(crate) fn resolve_due_failures(store: &Store) -> Result<()> {
    let due = store.read(|tx| {
        let mut q = tx.sql().prepare("SELECT target,version FROM index_failures WHERE resolved=0 AND next_attempt<=? ORDER BY \
            next_attempt LIMIT 16")?;
        Ok(q.query_map([timestamp()], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?)
    })?;
    if due.is_empty() {
        return Ok(());
    }
    store.write(|tx| {
        for (target, version) in due {
            let mut eligible = false;
            for (source, _) in sources() {
                if tx
                    .sql()
                    .query_row(&format!("SELECT EXISTS(SELECT 1 FROM ({source}) a WHERE a.id=? AND a.version=?)"), params![target, version], |r| {
                        r.get::<_, bool>(0)
                    })?
                {
                    eligible = true;
                    break;
                }
            }
            let complete: bool =
                tx.sql()
                    .query_row("SELECT EXISTS(SELECT 1 FROM vector_items i JOIN vector_blobs b ON b.seq=i.seq WHERE \
                        i.target=? AND i.version=?)", params![target, version], |r| r.get(0))?;
            if !eligible || complete {
                tx.sql().execute("UPDATE index_failures SET resolved=1 WHERE target=? AND version=?", params![target, version])?;
            }
        }
        Ok(())
    })
}
