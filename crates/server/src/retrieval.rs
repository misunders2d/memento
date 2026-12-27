//! Relevance-first native recall. All index/payload/hydration reads share one authority cut.
mod long_prompt;
mod messages;
mod union;
use crate::{
    Recall, RecallRequest, anchors,
    period::{self, Eligible, Period},
    recall_timings::{Count, RecallTimings, Stage, failure_class},
    records,
    text_reranker::{MAX_CANDIDATES, TextReranker},
};
use chrono::{DateTime, Utc};
use memento_ann::{
    Pool, Projection, SearchHit, SearchView, SnapshotTiming,
    eligibility::{self, ACTIVE_CANDIDATE, HISTORICAL, RAW_FALLBACK, visible_sql},
};
use memento_core::{Error, F32Blob, ReadTxn, Result, Store, Tier, raw};
use memento_domain::{behavior, importance, unicode};
use memento_embedding::EmbeddingModel;
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
/// The most words a question may have to be read as one name.
const NAME_WORDS: usize = 4;
const TEXT_FLOOR: f64 = 0.685;
const AUTO_FLOOR: f64 = 0.66;
const AUDIO_FLOOR: f64 = 0.645;
// Conservative across modalities until the record has been read.
const MIN_FLOOR: f64 = AUDIO_FLOOR.min(AUTO_FLOOR).min(TEXT_FLOOR).min(0.67);
// Fixed narrow text-passage validation decision. Behavior/media/entity contexts
// are separate routes; this is not a universal semantic relevance probability.
const SEMANTIC_TEXT_LOGIT_FLOOR: f64 = -3.63973325;
// Automatic `full_text` stays within one native reminder budget, framing included.
const FULL_TEXT_BYTES: usize = 1500;
type TextScore<'a> = dyn Fn(&[&str], Instant) -> Result<Vec<f32>> + 'a;
// Owned per-request results only, never an index handle or persistent cache.
struct HotPreview {
    at: DateTime<Utc>,
    curated: Vec<SearchHit>,
    deep_raw: Vec<SearchHit>,
    parked: Option<Result<Vec<SearchHit>>>,
    // Requested stored-memory period and its eligible IDs/points from this snapshot.
    period: Option<(Period, Eligible)>,
}
// Read-only inputs shared by the phases of one recall pass.
#[derive(Clone, Copy)]
struct PassInputs<'a, 't, 's> {
    tx: &'a ReadTxn<'t>,
    db: &'a rusqlite::Connection,
    /// Answers for vectors the pass would otherwise read from the database.
    index: Option<&'a Projection>,
    request: &'a RecallRequest,
    scope: Option<&'a str>,
    period: &'a Option<(Period, Eligible)>,
    limit: usize,
    vector: &'a [f32; 768],
    archive: bool,
    at: DateTime<Utc>,
    deadline: Instant,
    score: Option<&'a TextScore<'s>>,
    timings: &'a RecallTimings,
    hydrated: &'a Hydrations<'a>,
}
/// Current rows of one read cut by hit identity (MEL-740). `hydrate` reads only the hit's
/// kind, target and version on one snapshot, so lexical discovery and admission share one
/// read per hit instead of repeating it; callers get their own copy to annotate.
struct Hydrations<'a> {
    timings: &'a RecallTimings,
    rows: std::cell::RefCell<HashMap<(String, String, i64), Option<Value>>>,
    parts: std::cell::RefCell<HashMap<String, Option<FilePart>>>,
}
/// Which file a stored file part belongs to.
#[derive(Clone)]
struct FilePart {
    memory: String,
    modality: String,
    sha256: String,
    /// A picture from a chat, as `captured_image` sees it in the row.
    captured_image: bool,
}
/// What a hit tells about its memory before the memory is read.
struct Hint {
    id: String,
    /// The least cosine that admits it without a keyword match.
    floor: f64,
    /// The file's hash, for a part of a file.
    file: Option<String>,
}
impl<'a> Hydrations<'a> {
    fn new(timings: &'a RecallTimings) -> Self {
        Self { timings, rows: Default::default(), parts: Default::default() }
    }
    fn current(&self, tx: &ReadTxn<'_>, hit: &SearchHit) -> Result<Option<Value>> {
        let key = (hit.kind.clone(), hit.target.clone(), hit.version);
        #[cfg(test)]
        if HYDRATION_MEMO_OFF.with(std::cell::Cell::get) {
            return hydrate(tx, hit, false);
        }
        if let Some(row) = self.rows.borrow().get(&key) {
            return Ok(row.clone());
        }
        self.timings.count(Count::Hydrated, 1);
        let row = hydrate(tx, hit, false)?;
        self.rows.borrow_mut().insert(key, row.clone());
        Ok(row)
    }
    /// Whether this row, not completed yet, is a `captured_image`.
    fn picture(&self, tx: &ReadTxn<'_>, row: &Value) -> Result<bool> {
        let Some(segment) = row["segment_id"].as_str() else { return Ok(false) };
        Ok(self.part(tx, segment)?.is_some_and(|part| part.captured_image))
    }
    fn part(&self, tx: &ReadTxn<'_>, segment: &str) -> Result<Option<FilePart>> {
        if let Some(part) = self.parts.borrow().get(segment) {
            return Ok(part.clone());
        }
        let part = tx
            .sql()
            .prepare_cached(
                "SELECT s.node_id,s.modality,f.sha256,s.modality='image' AND s.page IS NULL AND trim(s.text,char(9,10,13,32))='' AND \
                EXISTS(SELECT 1 FROM captured_media c WHERE c.node_id=s.node_id) FROM segments s JOIN media_files f ON f.node_id=s.node_id WHERE s.id=?",
            )?
            .query_row([segment], |r| {
                Ok(FilePart { memory: r.get(0)?, modality: r.get(1)?, sha256: r.get(2)?, captured_image: r.get(3)? })
            })
            .optional()?;
        self.parts.borrow_mut().insert(segment.to_owned(), part.clone());
        Ok(part)
    }
    /// The memory a hit stands for, without reading it where the hit already tells. The
    /// memory may have changed since it was indexed: only `current` decides that it is live.
    fn hint(&self, tx: &ReadTxn<'_>, hit: &SearchHit, automatic: bool) -> Result<Option<Hint>> {
        Ok(match hit.kind.as_str() {
            "node" | "candidate" if hit.memory_type.as_deref().is_some_and(|t| t != "media") => {
                Some(Hint { id: hit.target.clone(), floor: text_floor(automatic), file: None })
            }
            "segment" if hit.memory_type.as_deref() == Some("media") => {
                // A picture from a chat has no words: nobody who did not ask needs its file name.
                let shown = |part: &FilePart| !(automatic && part.captured_image);
                self.part(tx, &hit.target)?.filter(shown).map(|part| Hint {
                    id: part.memory,
                    floor: file_floor(Some(&part.modality)),
                    file: Some(part.sha256),
                })
            }
            _ => self.current(tx, hit)?.map(|row| Hint {
                id: key(&row).to_owned(),
                floor: floor(&row, automatic),
                file: None,
            }),
        })
    }
}
/// Pictures from chats in the answer to an ordinary question.
const PICTURES: i32 = 1;
/// Hits whose memories are read only if the result gets to them.
#[derive(Default)]
struct Waiting {
    /// Best last.
    hits: Vec<SearchHit>,
    /// Memories a better hit already admitted.
    admitted: HashSet<String>,
}

fn number(v: &Value, key: &str, default: f64) -> f64 {
    v[key].as_f64().unwrap_or(default)
}
fn key(v: &Value) -> &str {
    v["id"].as_str().unwrap_or("")
}
/// A picture taken from a chat, which nobody described. The page of a document is none, even when
/// it was read as a picture.
fn captured_image(row: &Value) -> bool {
    row["type"] == "media"
        && row["tier"] == "reference"
        && row["modality"] == "image"
        && row["page"].is_null()
        && row["match_text"].as_str().is_none_or(|words| words.trim().is_empty())
}
fn text_floor(automatic: bool) -> f64 {
    if automatic { AUTO_FLOOR } else { TEXT_FLOOR }
}
fn file_floor(modality: Option<&str>) -> f64 {
    match modality {
        Some("image") => 0.67,
        Some("audio") => AUDIO_FLOOR,
        Some("text") => TEXT_FLOOR,
        _ => 1.0,
    }
}
fn floor(v: &Value, automatic: bool) -> f64 {
    if v["type"] != "media" {
        return text_floor(automatic);
    }
    file_floor(v["modality"].as_str())
}
fn check(deadline: Instant) -> Result<()> {
    if Instant::now() >= deadline {
        Err(Error::Unavailable("Semantic search deadline expired"))
    } else {
        Ok(())
    }
}
fn literal(query: &str, or: bool) -> String {
    query
        .split_whitespace()
        .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(if or { " OR " } else { " " })
}
fn relevance(v: &Value) -> f64 {
    v["cosine"].as_f64().unwrap_or_else(|| {
        // The unboosted fallback is a prior, not measured cosine. The lexical
        // discovery bonus is not global semantic relevance; the unchanged
        // public score therefore need not be monotonic in returned order.
        number(v, "score", 0.)
            - if matches!(v["match"].as_str(), Some("keyword" | "hybrid")) {
                0.25
            } else {
                0.
            }
    })
}
// These two fields are final before source dates and other tie breakers load.
fn primary_order(a: &Value, b: &Value) -> std::cmp::Ordering {
    relevance(b)
        .total_cmp(&relevance(a))
        .then_with(|| number(b, "score", 0.).total_cmp(&number(a, "score", 0.)))
}
fn order(a: &Value, b: &Value) -> std::cmp::Ordering {
    primary_order(a, b)
        .then_with(|| number(b, "decay", 1.).total_cmp(&number(a, "decay", 1.)))
        .then_with(|| number(b, "importance", 0.5).total_cmp(&number(a, "importance", 0.5)))
        .then_with(|| number(b, "_feedback", 0.).total_cmp(&number(a, "_feedback", 0.)))
        .then_with(|| key(a).cmp(key(b)))
}
fn effective_query(request: &RecallRequest) -> String {
    if request.automatic {
        automatic_query(request.searched(), &request.context)
    } else {
        request.query.clone()
    }
}
fn text_passage(db: &rusqlite::Connection, row: &Value, or_only: bool) -> Result<bool> {
    let raw = row["tier"] == "raw" || row["type"] == "raw_episode";
    // Episode-level lexical discovery does not validate its selected passage.
    // This scorer is used by semantic recall, not literal raw-evidence APIs.
    if (row["match"] != "semantic" && !or_only && !raw)
        || row["type"] == "media"
        || row["category"] == "entity_context"
        || row["category"] == "behavioral_suggestion"
        || row.get("behavior").is_some_and(|v| !v.is_null())
    {
        return Ok(false);
    }
    if row["type"] == "experience"
        && row["tier"] != "candidate"
        && behavior(db, key(row))?.is_some()
    {
        return Ok(false);
    }
    Ok(true)
}
#[cfg(test)]
fn filter_text_passages(
    db: &rusqlite::Connection,
    found: &mut BTreeMap<String, Value>,
    limit: usize,
    deadline: Instant,
    score: Option<&TextScore<'_>>,
    or_only: &HashSet<String>,
) -> Result<()> {
    validate_text_passages(db, found, limit, deadline, score, or_only, false)
}
fn invalid_logits() -> Error {
    Error::Unavailable("Text passage scoring returned invalid logits")
}
/// How many passages the scorer reads, best cosine first.
fn shortlist(limit: usize) -> usize {
    limit.max(MAX_CANDIDATES).min(100)
}
// `explain` only keeps each passing logit on its row; selection is identical.
fn validate_text_passages(
    db: &rusqlite::Connection,
    found: &mut BTreeMap<String, Value>,
    limit: usize,
    deadline: Instant,
    score: Option<&TextScore<'_>>,
    or_only: &HashSet<String>,
    explain: bool,
) -> Result<()> {
    let Some(score) = score else { return Ok(()) };
    let mut passages = Vec::new();
    let mut rejected = Vec::new();
    for (id, row) in found.iter() {
        check(deadline)?;
        if text_passage(db, row, or_only.contains(id))? {
            if row["text"]
                .as_str()
                .is_none_or(|text| text.trim().is_empty())
            {
                rejected.push(id.clone());
            } else {
                passages.push((id.clone(), row));
            }
        }
    }
    passages.sort_by(|a, b| order(a.1, b.1));
    // Keep the existing semantic shortlist. Newly validated raw lexical rows
    // retain all already-discovered FTS coverage, in batches of at most ten.
    // This can add bounded scoring work; the existing deadline still applies.
    let maximum = shortlist(limit);
    let mut ids = Vec::new();
    let mut semantic = 0;
    for (id, row) in &passages {
        let raw_lexical = (row["tier"] == "raw" || row["type"] == "raw_episode")
            && matches!(row["match"].as_str(), Some("keyword" | "hybrid"));
        if raw_lexical || semantic < maximum {
            ids.push(id.clone());
            if !raw_lexical {
                semantic += 1;
            }
        } else {
            rejected.push(id.clone());
        }
    }
    drop(passages);
    for batch in ids.chunks(MAX_CANDIDATES) {
        check(deadline)?;
        let documents: Vec<&str> = batch
            .iter()
            .map(|id| found[id]["text"].as_str().unwrap_or(""))
            .collect();
        let logits = score(&documents, deadline)?;
        if logits.len() != batch.len() || logits.iter().any(|v| !v.is_finite()) {
            return Err(invalid_logits());
        }
        for (id, logit) in batch.iter().zip(logits) {
            if f64::from(logit) < SEMANTIC_TEXT_LOGIT_FLOOR {
                rejected.push(id.clone());
            } else if explain {
                found.get_mut(id).unwrap()["_logit"] = json!(logit);
            }
        }
    }
    check(deadline)?;
    for id in rejected {
        found.remove(&id);
    }
    Ok(())
}
/// Passage logits already computed in one recall request, by exact passage text.
/// One request scores against one query, so the text is the whole key. Owned by a
/// single `passes` call: never shared between requests and bounded by what that
/// request scores. Only complete, finite scorer results are stored.
#[derive(Default)]
struct ScoreMemo(RefCell<HashMap<String, f32>>);
impl ScoreMemo {
    /// Logits for `documents` in input order. `scorer` runs once, in input order, on the
    /// distinct passages not scored yet; `reused` receives how many of `documents` were not
    /// sent to it: passages scored earlier in this request plus repeats within `documents`.
    fn score(
        &self,
        documents: &[&str],
        until: Instant,
        scorer: &TextScore<'_>,
        reused: &mut usize,
    ) -> Result<Vec<f32>> {
        // An expired deadline (or an empty batch) takes the scorer's own path and
        // error: a stored score never answers after the deadline, and nothing is stored.
        if documents.is_empty() || Instant::now() >= until {
            return scorer(documents, until);
        }
        let mut memo = self.0.borrow_mut();
        let mut missing = Vec::<&str>::new();
        for document in documents {
            if !memo.contains_key(*document) && !missing.contains(document) {
                missing.push(*document);
            }
        }
        if !missing.is_empty() {
            // A failed, expired or malformed call stores nothing.
            let logits = scorer(&missing, until)?;
            if logits.len() != missing.len() || logits.iter().any(|v| !v.is_finite()) {
                return Err(invalid_logits());
            }
            for (document, logit) in missing.iter().zip(logits) {
                memo.insert((*document).to_owned(), logit);
            }
        }
        *reused = documents.len() - missing.len();
        Ok(documents.iter().map(|document| memo[*document]).collect())
    }
}
fn ranked(db: &rusqlite::Connection, record: &mut Value, at: DateTime<Utc>) -> Result<()> {
    let authority = record["authority"].as_str().map(str::to_owned);
    let overridden = record
        .as_object_mut()
        .unwrap()
        .remove("_source_occurred_at");
    let fields = importance::query_recency_at(
        db,
        record,
        authority.as_deref(),
        overridden.as_ref().map(|v| v.as_str()),
        at,
    )?;
    record.as_object_mut().unwrap().remove("_last_cited_at");
    records::merge(record, fields);
    Ok(())
}
const QUERY_VECTOR_CACHE_CAPACITY: usize = 512;

#[derive(Default)]
struct QueryVectorCache {
    tick: u64,
    entries: HashMap<String, (u64, usize, [f32; 768])>,
}

impl QueryVectorCache {
    fn get(&mut self, query: &str) -> Option<(usize, [f32; 768])> {
        let entry = self.entries.get_mut(query)?;
        self.tick = self.tick.wrapping_add(1);
        entry.0 = self.tick;
        Some((entry.1, entry.2))
    }
    fn put(&mut self, query: String, tokens: usize, vector: [f32; 768]) {
        if self.entries.len() >= QUERY_VECTOR_CACHE_CAPACITY && !self.entries.contains_key(&query) {
            if let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, (used, _, _))| *used)
                .map(|(k, _)| k.clone())
            {
                self.entries.remove(&oldest);
            }
        }
        self.tick = self.tick.wrapping_add(1);
        self.entries.insert(query, (self.tick, tokens, vector));
    }
}

/// One pinned scorer. Reuse only the pure inference on the entire ordered
/// input, never selected rows or a decision. In particular, a different
/// neighbour can change a passage's padding and invalidates the whole batch.
#[derive(Default)]
struct BatchScores(Mutex<VecDeque<([u8; 32], Vec<f32>)>>);

impl BatchScores {
    fn score(
        &self,
        query: &str,
        documents: &[&str],
        deadline: Instant,
        timings: &RecallTimings,
        run: impl FnOnce() -> Result<Vec<f32>>,
    ) -> Result<Vec<f32>> {
        use sha2::{Digest, Sha256};
        if documents.is_empty() || Instant::now() >= deadline {
            return run();
        }
        // Length prefixes distinguish ["ab", "c"] from ["a", "bc"].
        let mut hash = Sha256::new();
        for text in std::iter::once(query).chain(documents.iter().copied()) {
            hash.update(text.len().to_le_bytes());
            hash.update(text.as_bytes());
        }
        let key: [u8; 32] = hash.finalize().into();
        if let Ok(cache) = self.0.lock()
            && let Some((_, scores)) = cache.iter().find(|(k, _)| *k == key)
        {
            check(deadline)?;
            timings.count(Count::ScorerBatchHits, scores.len());
            return Ok(scores.clone());
        }
        let scores = run()?;
        if scores.len() == documents.len()
            && scores.iter().all(|s| s.is_finite())
            && Instant::now() < deadline
            && let Ok(mut cache) = self.0.lock()
        {
            if cache.len() == 128 {
                cache.pop_front();
            }
            cache.push_back((key, scores.clone()));
        }
        Ok(scores)
    }
}

pub struct Retrieval {
    pub store: Arc<Store>,
    pub projection: Arc<Projection>,
    pub model: EmbeddingModel,
    pub text_reranker: Arc<TextReranker>,
    query_cache: std::sync::Mutex<QueryVectorCache>,
    batch_scores: BatchScores,
}
impl Retrieval {
    pub fn new(
        store: Arc<Store>,
        projection: Arc<Projection>,
        model: EmbeddingModel,
        text_reranker: Arc<TextReranker>,
    ) -> Self {
        Self {
            store,
            projection,
            model,
            text_reranker,
            query_cache: std::sync::Mutex::new(QueryVectorCache::default()),
            batch_scores: BatchScores::default(),
        }
    }
    fn cached_query(&self, text: &str) -> Option<(usize, [f32; 768])> {
        self.query_cache.lock().ok()?.get(text)
    }
    fn cache_query(&self, text: &str, tokens: usize, vector: [f32; 768]) {
        if let Ok(mut cache) = self.query_cache.lock() {
            cache.put(text.to_owned(), tokens, vector);
        }
    }
    /// EmbeddingGemma query encoding precedes the search lock/SQLite snapshot. Returns the
    /// vector and the text it encodes; the passage scorer reads the same text.
    fn encode(
        &self,
        request: &RecallRequest,
        deadline: Instant,
        timings: &RecallTimings,
    ) -> Result<([f32; 768], String)> {
        let text = effective_query(request);
        let mut timing = memento_embedding::QueryTiming::default();
        // Check bounded in-memory query embedding cache before acquiring an ORT lane.
        // Always enforce the deadline first so expired requests still fail closed.
        let try_cached = |candidate: &str, limit: Instant| -> Option<Result<([f32; 768], String)>> {
            if Instant::now() >= limit {
                return Some(Err(Error::Unavailable("Native query encoding deadline expired")));
            }
            let (tokens, vector) = self.cached_query(candidate)?;
            let mut hit = memento_embedding::QueryTiming::default();
            hit.tokens = tokens;
            timings.embedding(&hit);
            Some(Ok((vector, candidate.to_owned())))
        };
        // A busy foreground lane is waited for only until the request deadline.
        let vector = if request.automatic && !request.early {
            if let Some(hit) = try_cached(&text, deadline) {
                return hit;
            }
            // J1 adaptive: today's text whenever it can be encoded in time; a bounded query
            // only when the full encode cannot finish before the reserve.
            let fallback = || {
                bounded_automatic_query(&self.model, request.searched(), &request.context, AUTO_QUERY_TOKENS)
            };
            self.model
                .foreground()
                .encode_query_within(&text, &fallback, deadline, AUTO_ENCODE_RESERVE, &mut timing)
                .map(|(vector, bounded)| (vector, bounded.unwrap_or(text)))
        } else {
            if let Some(hit) = try_cached(&text, deadline) {
                return hit;
            }
            self.model
                .encode_query_until(&text, Some(deadline), &mut timing)
                .map(|vector| (vector, text))
        };
        timings.embedding(&timing);
        match vector {
            Ok((vector, encoded_text)) => {
                self.cache_query(&encoded_text, timing.tokens, vector);
                Ok((vector, encoded_text))
            }
            Err(memento_embedding::Error::Deadline) => {
                Err(Error::Unavailable("Native query encoding deadline expired"))
            }
            Err(_) => Err(Error::Unavailable("Native query encoding failed")),
        }
    }
    /// `query` is the text the vector encodes; the passage scorer reads the same text.
    fn recall_vector(
        &self,
        request: &RecallRequest,
        query: &str,
        vector: &[f32; 768],
        keywords: Option<KeywordRows>,
        deadline: Instant,
        timings: &RecallTimings,
    ) -> Result<Vec<Value>> {
        let score = |documents: &[&str], until: Instant| {
            let run = || {
                let mut waited = Duration::ZERO;
                let logits = self.text_reranker.score(query, documents, until, &mut waited);
                timings.add(Stage::ScorerLockWait, waited);
                logits
            };
            if request.automatic {
                self.batch_scores.score(query, documents, until, timings, run)
            } else {
                run()
            }
        };
        Self::passes_with(&self.projection, request, vector, keywords, deadline, &score, timings)
    }
    #[cfg(test)]
    fn passes(
        projection: &Arc<Projection>,
        request: &RecallRequest,
        vector: &[f32; 768],
        deadline: Instant,
        scorer: &TextScore<'_>,
        timings: &RecallTimings,
    ) -> Result<Vec<Value>> {
        Self::passes_with(projection, request, vector, None, deadline, scorer, timings)
    }
    fn passes_with(
        projection: &Arc<Projection>,
        request: &RecallRequest,
        vector: &[f32; 768],
        keywords: Option<KeywordRows>,
        deadline: Instant,
        scorer: &TextScore<'_>,
        timings: &RecallTimings,
    ) -> Result<Vec<Value>> {
        // Read ahead for the first cut only; an archive cut reads its own.
        let keywords = std::cell::Cell::new(keywords);
        // Every scorer call on either cut and the passages sent with it. A call past its
        // deadline (expired already, or while waiting for the scorer) returns before
        // inference but is still counted.
        let run = |documents: &[&str], until: Instant| {
            let at = Instant::now();
            let logits = scorer(documents, until);
            timings.lap(Stage::Scorer, at);
            timings.count(Count::ScorerCalls, 1);
            timings.count(Count::ScoredPassages, documents.len());
            logits
        };
        // The archive cut repeats the hot cut's shortlist; a passage is scored once.
        let memo = ScoreMemo::default();
        let score = |documents: &[&str], until: Instant| {
            let mut reused = 0;
            let logits = memo.score(documents, until, &run, &mut reused);
            timings.count(Count::ScorerMemoHits, reused);
            logits
        };
        // A stored-memory period never reads raw history, so it never searches the archive.
        let deep = request.effort == "deep"
            && !request.automatic
            && request.scope.is_none()
            && Period::of(request)?.is_none();
        let cut = |archive: bool, deadline: Instant, label: &'static str| {
            let (at, mut wait) = (Instant::now(), SnapshotTiming::default());
            // A lagging cut still checks every hit live and is labelled below.
            let value = projection.snapshot_hot_timed(
                deadline,
                true,
                &mut wait,
                |tx, view| {
                    let at = Instant::now();
                    let period = Self::period(tx, request);
                    timings.lap(Stage::Period, at);
                    Self::hot_preview(view, request, vector, archive, period?, timings)
                },
                |tx, hot| {
                    // The archive is searched beside the work on Hot rows. The rest of its part
                    // is for reading and scoring what it found, for a deep question more of it.
                    // An ordinary question stops searching after half of it if it found something.
                    // Whatever keeps it from finishing costs its rows, never this result.
                    let now = Instant::now();
                    let left = deadline.saturating_duration_since(now);
                    let search = if archive {
                        let (n, pool) = Self::archive_ask(request);
                        let part = left.min(messages::archive_part(request));
                        let most = if deep { part * 2 / 3 } else { part * 4 / 5 };
                        let enough = now + if deep { most } else { part / 2 };
                        let share = if deep { most } else { messages::ARCHIVE_SHARE };
                        Some(projection.search_archive(vector, n, pool, now + most, enough, share))
                    } else {
                        Self::asks_messages(request, hot.period.is_some()).then(|| {
                            let until = now + messages::GLANCE.min(left / 3);
                            projection.glance_archive(vector, MAX_CANDIDATES, Pool::RawFallback, until)
                        })
                    };
                    Self::current_owned_scored(
                        tx,
                        Some(projection),
                        hot,
                        || {
                            let Some(search) = search else { return Ok(Vec::new()) };
                            let (hits, searched) = search.finish();
                            if let Err(error) = searched {
                                timings.archive_incomplete(failure_class(&error));
                            }
                            Ok(hits)
                        },
                        request,
                        vector,
                        keywords.take(),
                        archive,
                        deadline,
                        Some(&score),
                        timings,
                    )
                },
            );
            timings.index(&wait);
            timings.cut(label, at.elapsed(), &wait, value.is_ok());
            timings.count(Count::Passes, 1);
            (value, at)
        };
        let (value, at) = cut(deep, deadline, if deep { "archive" } else { "hot" });
        timings.lap(Stage::FirstPass, at);
        timings.pass(if deep { "archive" } else { "hot" });
        let (mut results, need_archive) = value?;
        if need_archive && !deep && !request.automatic {
            // Explicit recall falls back to Cold raw history only when curated Hot memory was
            // insufficient, on a new cut.
            let (value, at) = cut(true, deadline, "archive");
            timings.lap(Stage::ArchivePass, at);
            timings.pass("archive");
            results = value?.0;
        }
        // OD2 (owner decision): indexed hits from a lagging index plus the live SQLite
        // keyword/name rows are delivered, labelled partial, never as complete recall.
        if timings.behind() {
            if !request.automatic {
                timings.hot_behind();
            } else if timings.failed_part().is_none() {
                timings.incomplete("index_behind", "index_lag");
            }
        }
        Ok(results)
    }
    #[cfg(test)]
    fn current(
        tx: &ReadTxn<'_>,
        view: &SearchView<'_>,
        request: &RecallRequest,
        vector: &[f32; 768],
        archive: bool,
        deadline: Instant,
    ) -> Result<(Vec<Value>, bool)> {
        Self::current_scored(tx, view, request, vector, archive, deadline, None)
    }
    fn period(tx: &ReadTxn<'_>, request: &RecallRequest) -> Result<Option<(Period, Eligible)>> {
        Period::of(request)?
            .map(|p| Ok((p, period::eligible(tx, &p, request.scope.as_deref())?)))
            .transpose()
    }
    fn hot_preview(
        view: &SearchView<'_>,
        request: &RecallRequest,
        vector: &[f32; 768],
        archive: bool,
        period: Option<(Period, Eligible)>,
        timings: &RecallTimings,
    ) -> Result<HotPreview> {
        let at = Utc::now();
        let limit = if request.automatic {
            request.limit.min(6)
        } else {
            request.limit
        };
        let n = if request.automatic {
            (limit * 20).clamp(24, 120)
        } else {
            (limit * 20).min(1000)
        };
        let pool = if request.automatic {
            Pool::Automatic
        } else {
            Pool::Ordinary
        };
        // Eligibility precedes the top-n cut: out-of-period neighbours never take slots.
        let points = period.as_ref().map(|(_, eligible)| &eligible.points);
        let mut curated = Vec::new();
        for (i, (kind, stage)) in [
            ("node", Stage::SearchNode),
            ("candidate", Stage::SearchCandidate),
            ("segment", Stage::SearchSegment),
        ]
        .into_iter()
        .enumerate()
        {
            let started = Instant::now();
            let hits = view.search_within(
                Tier::Hot,
                vector,
                n,
                kind,
                pool,
                request.scope.as_deref(),
                None,
                points.map(|points| points[i].as_slice()),
            );
            timings.lap(stage, started);
            curated.extend(hits?);
        }
        timings.count(Count::AnnHits, curated.len());
        let started = Instant::now();
        let deep_raw = if request.effort == "deep"
            && !request.automatic
            && request.scope.is_none()
            && period.is_none()
        {
            view.search(Tier::Hot, vector, n, "episode", Pool::Ordinary, None, None)?
        } else {
            Vec::new()
        };
        let started = timings.lap(Stage::SearchDeepRaw, started);
        // A bounded preview may be unused if the archive cut has enough curated
        // results. Preserve its error until this optional pool is actually used.
        let parked = if archive && request.automatic && request.scope.is_none() && limit > 0 {
            Some(view.search(
                Tier::Hot,
                vector,
                4,
                "candidate",
                Pool::ParkedCandidate,
                None,
                None,
            ))
        } else {
            None
        };
        timings.lap(Stage::SearchParked, started);
        Ok(HotPreview {
            at,
            curated,
            deep_raw,
            parked,
            period,
        })
    }
    #[cfg(test)]
    fn current_scored(
        tx: &ReadTxn<'_>,
        view: &SearchView<'_>,
        request: &RecallRequest,
        vector: &[f32; 768],
        archive: bool,
        deadline: Instant,
        score: Option<&TextScore<'_>>,
    ) -> Result<(Vec<Value>, bool)> {
        let timings = RecallTimings::default();
        let hot = Self::hot_preview(
            view,
            request,
            vector,
            archive,
            Self::period(tx, request)?,
            &timings,
        )?;
        Self::current_owned_scored(
            tx,
            None,
            hot,
            || {
                let (n, pool) = Self::archive_ask(request);
                let hits = view.search(Tier::Cold, vector, n, "episode", pool, None, None);
                // As in a real request, a quick look that finds no archive finds nothing.
                if archive { hits } else { Ok(hits.unwrap_or_default()) }
            },
            request,
            vector,
            None,
            archive,
            deadline,
            score,
            &timings,
        )
    }
    /// What the archive is asked for: how many of its nearest passages, and which kind.
    fn archive_ask(request: &RecallRequest) -> (usize, Pool) {
        if request.effort == "deep" {
            ((request.limit * 20).min(1000), Pool::Ordinary)
        } else {
            ((Self::fallback_limit(request) * 4).max(8), Pool::RawFallback)
        }
    }
    fn fallback_limit(request: &RecallRequest) -> usize {
        if request.automatic { 1 } else { request.limit }
    }
    fn current_owned_scored(
        tx: &ReadTxn<'_>,
        index: Option<&Projection>,
        hot: HotPreview,
        // The archive's passages for `archive_ask`; waits for them.
        archived: impl FnOnce() -> Result<Vec<SearchHit>>,
        request: &RecallRequest,
        vector: &[f32; 768],
        keywords: Option<KeywordRows>,
        archive: bool,
        deadline: Instant,
        score: Option<&TextScore<'_>>,
        timings: &RecallTimings,
    ) -> Result<(Vec<Value>, bool)> {
        let db = tx.sql();
        let scope = request.scope.as_deref();
        let HotPreview {
            at,
            curated,
            deep_raw,
            parked: parked_preview,
            period,
        } = hot;
        let allowed = period
            .as_ref()
            .map(|(_, eligible)| eligible.ids_json.as_str());
        let limit = if request.automatic {
            request.limit.min(6)
        } else {
            request.limit
        };
        // Entity anchors/connections are recall context, not period-ranked memories.
        // Nested SQL-family clocks of this thread belong to this cut from here on.
        timings.absorb_notes(true);
        let mut clock = Instant::now();
        let archive_end = clock + messages::archive_part(request);
        // Each stage's time is recorded before its error propagates.
        // Main's name selection, unchanged; whole-prompt names are offered only afterwards.
        let named = if period.is_some() {
            Ok(anchors::Legacy::default())
        } else {
            anchors::legacy_until(db, &request.query, limit, scope, request.automatic, deadline)
        };
        clock = timings.lap(Stage::NameAnchors, clock);
        timings.absorb_notes(false);
        let anchors::Legacy { anchors: named, parked, gate, found, common, mut population } = named?;
        timings.count(Count::Named, named.len() + usize::from(parked.is_some()));
        let mut matches = BTreeMap::<String, Value>::new();
        let mut keyword_targets = HashSet::new();
        let mut hits = curated;
        let hydrations = Hydrations::new(timings);
        let inputs = PassInputs {
            tx,
            db,
            index,
            request,
            scope,
            period: &period,
            limit,
            vector,
            archive,
            at,
            deadline,
            score,
            timings,
            hydrated: &hydrations,
        };
        let curated_map: HashMap<(String, String, i64), SearchHit> = hits
            .iter()
            .map(|h| ((h.kind.clone(), h.target.clone(), h.version), h.clone()))
            .collect();
        take_keyword_sql();
        let lexical = Self::lexical_discovery(
            &inputs,
            allowed,
            keywords,
            &curated_map,
            &mut matches,
            &mut keyword_targets,
        );
        clock = timings.lap(Stage::Lexical, clock);
        // P0: the FTS keyword SQL inside `lexical`.
        timings.add(Stage::KeywordSql, take_keyword_sql());
        let (and_targets, or_only, discoveries, cached_or) = lexical?;
        timings.count(Count::LexicalHits, and_targets.len());
        timings.count(Count::Discovered, discoveries.len());
        hits.extend(discoveries);
        hits.sort_by(|a, b| {
            b.cosine
                .total_cmp(&a.cosine)
                .then_with(|| a.target.cmp(&b.target))
        });
        let admitted = Self::admit_hits(&inputs, hits, &keyword_targets, &or_only, &mut matches);
        clock = timings.lap(Stage::Hydration, clock);
        let mut waiting = admitted?;
        timings.count(Count::Admitted, matches.len());
        let validated = validate_text_passages(
            db,
            &mut matches,
            limit,
            deadline,
            score,
            &or_only,
            request.explain,
        );
        if validated.is_err() {
            timings.lap(Stage::Validation, clock);
        }
        validated?;
        timings.count(Count::Validated, matches.len());
        // Automatic recall stays on curated Hot memory only (no Cold raw-history fallback);
        // explicit non-deep recall still falls back to Cold raw passages when Hot is insufficient.
        let mut need_archive = false;
        if !request.automatic && scope.is_none() && period.is_none() && request.effort != "deep" {
            let meaningful = |matches: &BTreeMap<String, Value>| {
                matches
                    .values()
                    .try_fold(false, |yes, v| Ok::<_, Error>(yes || records::meaningful(db, v)?))
            };
            if !meaningful(&matches)? {
                // What the archive must add depends on every row Hot has, until they are enough
                // without it. Those not read then are read below if the result gets to them. A
                // short name is looked for in all of them (`lead`).
                let name = messages::short_name(&request.query);
                let mut enough = false;
                while !enough && let Some(hit) = waiting.hits.pop() {
                    if let Some((id, row)) =
                        Self::admit_waiting(&inputs, &hit, &keyword_targets, &or_only, &mut waiting.admitted, None)?
                    {
                        enough = !name && records::meaningful(db, &row)?;
                        matches.insert(id, row);
                        enough |= !name && matches.len() + gate >= limit;
                    }
                }
                need_archive = !meaningful(&matches)? && matches.len() + gate < limit;
            }
        }
        clock = timings.lap(Stage::Validation, clock);
        let deep = request.effort == "deep"
            && !request.automatic
            && scope.is_none()
            && period.is_none();
        // The nearest messages also stand on their own below, beside the memories.
        let near = RefCell::new(Vec::new());
        let archived = || {
            let hits = archived()?;
            near.borrow_mut().extend(hits.iter().take(MAX_CANDIDATES).cloned());
            Ok(hits)
        };
        if deep || (need_archive && archive) {
            // Raw passages only add to the rows above. Their own earlier time limit keeps
            // enough to deliver those when reading or scoring passages takes too long.
            let left = deadline.saturating_duration_since(Instant::now());
            let soft = deadline.checked_sub(left / 8).unwrap_or(deadline).min(archive_end);
            if deep {
                Self::add_deep_raw(&inputs, soft, archived, deep_raw, &mut clock, &mut matches)
            } else {
                Self::add_archive_fallback(&inputs, soft, archived, parked_preview, &mut clock, &mut matches)
            }?;
            clock = timings.lap(Stage::Fallback, clock);
        } else if !archive && !need_archive && Self::asks_messages(request, period.is_some()) {
            archived()?;
            clock = timings.lap(Stage::SearchCold, clock);
        } else {
            drop(archived);
        }
        // Messages themselves keep some of the last places. A name only half known here ("Pi"
        // for "Pi Roam") is no answer, so messages holding the whole name come before it.
        let (said, whole) =
            if need_archive && !archive { (Vec::new(), 0) } else { Self::messages(&inputs, near.take())? };
        clock = timings.lap(Stage::Messages, clock);
        timings.count(Count::Messages, said.len());
        let asked = unicode::name_tokens(&request.query);
        let known = |row: &&Value| {
            if row["tier"] == "raw" {
                return false;
            }
            let words = unicode::name_tokens(row["text"].as_str().unwrap_or(""));
            asked.iter().all(|word| words.contains(word))
        };
        let lead = if whole > 0 && !named.iter().chain(matches.values()).any(|row| known(&row)) {
            whole.min(limit.div_ceil(2))
        } else {
            0
        };
        let kept = lead + Self::message_places(limit, said.len() - lead);
        let mut emit = Emitter::new(named);
        let emitted = Self::finish_and_emit(
            &inputs, &mut emit, matches, waiting, &keyword_targets, &and_targets, &or_only, clock,
        );
        clock = Instant::now();
        timings.absorb_notes(false);
        emitted?;
        if period.is_none() {
            let before = emit.output.len();
            // A narrow given-name ask the one current person answers needs no partial-name
            // lookup (its rarity scan counts the whole population): the same row the early
            // pass offers, found under its own short bound. Anything else about the word, or
            // an answer that cannot be placed or finished in time, takes the partial route.
            let named = if request.automatic && contexts(&emit.output) < 2.min(limit) {
                Self::first_name(&inputs, &emit.facts, &mut emit.output)
            } else {
                Ok(false)
            };
            let partials = named.and_then(|named| {
                if named {
                    return Ok(());
                }
                anchors::add_partials(
                    db,
                    &request.query,
                    vector,
                    scope,
                    TEXT_FLOOR,
                    &emit.facts,
                    &mut emit.output,
                    limit,
                    &mut population,
                    request.automatic,
                )
            });
            if partials.is_err() {
                timings.lap(Stage::PartialAnchors, clock);
                timings.absorb_notes(false);
            }
            partials?;
            timings.count(Count::PartialAnchors, emit.output.len().saturating_sub(before));
            // Placement writes `output` directly; the emitter's id set follows it (review B F1)
            // so no later stage can deliver a placed partial entity a second time.
            emit.emitted_ids.extend(emit.output.iter().map(|r| key(r).to_owned()));
        }
        // Debate 2 item 4b: common-word exact names take a context only now, after the facts,
        // their recorded connections and partial names. Deduplicated at insertion against
        // what is delivered (a partial placement may already carry the same canonical id).
        for anchor in common {
            if contexts(&emit.output) >= 2 || emit.output.len() >= limit {
                break;
            }
            let id = key(&anchor);
            if emit.output.iter().any(|r| key(r) == id) {
                continue;
            }
            if emit.emitted_ids.insert(id.to_owned()) {
                emit.output.push(anchor);
            }
        }
        clock = timings.lap(Stage::PartialAnchors, clock);
        timings.absorb_notes(false);
        // The legacy offer is final here. A held parked anchor that may still be placed (no
        // current offer yet) keeps its slot and context reserved from the additions.
        let held = parked.filter(|_| request.automatic);
        let reserve = match &held {
            Some(_) => usize::from(!current_offer(db, &emit.output)?),
            None => 0,
        };
        // A Hot result the archive cut replaces gets no additions (they would only spend the
        // archive cut's time).
        if additive_enabled() && !(need_archive && !archive) {
            Self::additive(&inputs, allowed, &mut emit, (&found, &population), &or_only, cached_or.as_deref(), reserve);
            timings.lap(Stage::Additive, clock);
            timings.absorb_notes(false);
        }
        // J11 parked policy over every rendered row, legacy and additive alike, with the held
        // fallback chosen only now that all current offers are known.
        if request.automatic {
            cap_parked(db, &mut emit.output, held, limit)?;
        }
        let (mut output, mut pictures) = (emit.output, emit.pictures);
        if !said.is_empty() {
            output.truncate(limit);
            let mut messages = Emitter::new(Vec::new());
            let rows = Self::finish_rows(&inputs, said)?;
            Self::emit_rows(&inputs, &mut messages, rows, &and_targets, &or_only)?;
            let mut first = messages.output;
            let rest = first.split_off(lead.min(first.len()));
            let mut older = Vec::new();
            for row in output.extract_if(.., |row| row["type"] == "raw_episode") {
                if !messages::just_asked(tx, &request.query, &row)? {
                    older.push(row);
                }
            }
            output = Self::beside_messages(output, first, rest, older, limit, limit - kept);
        }
        // Words first: a picture that kept its place is still shown after them.
        output.sort_by_key(captured_image);
        if !request.automatic && !pictures.is_empty() && output.len() < limit {
            pictures.sort_by(primary_order);
            let mut last = Emitter::new(output);
            last.media = last.output.iter().filter(|row| captured_image(row)).count() as i32;
            for picture in pictures {
                if last.output.len() >= limit || last.media >= PICTURES {
                    break;
                }
                let records = Self::finish_rows(&inputs, [picture])?;
                Self::emit_rows(&inputs, &mut last, records, &and_targets, &or_only)?;
            }
            output = last.output;
        }
        if request.explain {
            Self::explain_positional(&mut output, archive);
        }
        Ok((output, need_archive && !archive))
    }
    /// The first-name identity row for a narrow given-name ask, placed into the result; true
    /// when it is now delivered. The probe runs under its own short soft bound (SQL, lock waits
    /// and the name index alike), restored to the cut's bounds on every path. Reaching that bound
    /// is a decline, never a failure: the result keeps every row it has and the partial route
    /// runs as before. Only an expired cut deadline or a real storage error propagates.
    fn first_name(inputs: &PassInputs<'_, '_, '_>, facts: &[Value], output: &mut Vec<Value>) -> Result<bool> {
        let PassInputs { db, request, scope, limit, deadline, .. } = *inputs;
        // Decided from the text and the result alone, before any database or index work: not a
        // narrow ask, or a bare or topic ask (which only fills a free slot) that has none.
        match anchors::first_name_ask(&request.query) {
            None => return Ok(false),
            Some(false) if output.len() >= limit => return Ok(false),
            Some(_) => {}
        }
        let now = Instant::now();
        let soft = now + (deadline.saturating_duration_since(now) / 2).min(FIRST_NAME_BUDGET);
        let found = bounded(db, soft, deadline, || {
            anchors::first_name_identity(db, &request.query, scope, soft)
        });
        match found {
            Ok(Some(found)) => Ok(anchors::place_first_name(output, found, limit, facts)),
            Ok(None) => Ok(false),
            Err(error) if soft_bound(&error) && Instant::now() < deadline => Ok(false),
            Err(error) => Err(error),
        }
    }
    /// Additive phase (recheck-B #1/#2): after the legacy offer is final, new discoveries
    /// only fill what it left — result slots still empty and the shared two-context budget,
    /// counting every final `entity_context` row. J3 rows are eligible lexical targets
    /// beyond main's window, admitted and scored in their own batch; J2 rows are whole-prompt
    /// names (and main's own names left over its budget). Nothing here changes a legacy row,
    /// its order or the archive decision. It runs until half of the remaining time (its SQL
    /// is interrupted there), and any failure keeps the legacy offer and status.
    fn additive(
        inputs: &PassInputs<'_, '_, '_>,
        allowed: Option<&str>,
        emit: &mut Emitter,
        found: anchors::PreviousNames<'_>,
        or_only: &HashSet<String>,
        cached_or: Option<&[(String, String, i64)]>,
        reserve: usize,
    ) {
        let PassInputs { db, deadline, timings, .. } = *inputs;
        let now = Instant::now();
        let soft = now + deadline.saturating_duration_since(now) / 2;
        let outcome = bounded(db, soft, deadline, || {
            Self::additive_rows(inputs, allowed, emit, found, or_only, cached_or, soft, reserve)
        });
        if let Err(error) = outcome {
            timings.additive_failed(failure_class(&error));
        }
    }
    fn additive_rows(
        inputs: &PassInputs<'_, '_, '_>,
        allowed: Option<&str>,
        emit: &mut Emitter,
        found: anchors::PreviousNames<'_>,
        or_only: &HashSet<String>,
        cached_or: Option<&[(String, String, i64)]>,
        soft: Instant,
        reserve: usize,
    ) -> Result<()> {
        let PassInputs { db, request, scope, period, timings, .. } = *inputs;
        // `reserve`: a slot and a context kept for the held parked fallback.
        let limit = inputs.limit.saturating_sub(reserve);
        let inputs = PassInputs { deadline: soft, limit, ..*inputs };
        emit.additive = true;
        // Not for a shortened prompt: a second scorer batch as long as the first, which on
        // real ones added a row in 6 of 54 cases.
        if request.automatic && request.searched.is_none() && emit.output.len() < limit {
            let free = limit - emit.output.len();
            let mut extras = Self::lexical_extras(&inputs, allowed, &emit.emitted_ids, cached_or, free)?;
            let mut or_extra = or_only.clone();
            or_extra.extend(extras.keys().cloned());
            validate_text_passages(
                db,
                &mut extras,
                free,
                soft,
                inputs.score,
                &or_extra,
                request.explain,
            )?;
            // The index said these may be offered; only the live answer lets one through.
            let mut offered = Vec::new();
            for row in extras.into_values() {
                if automatic_allowed(db, &row)? {
                    offered.push(row);
                }
            }
            let mut records = Self::finish_rows(&inputs, offered)?;
            records.sort_by(order);
            let before = emit.output.len();
            emit.contexts = contexts(&emit.output) + reserve;
            Self::emit_rows(&inputs, emit, records, &HashSet::new(), &or_extra)?;
            timings.count(Count::AdditiveRows, emit.output.len() - before);
        }
        if period.is_some() {
            return Ok(());
        }
        let free = 2usize
            .saturating_sub(contexts(&emit.output) + reserve)
            .min(limit.saturating_sub(emit.output.len()));
        // No slot or context left: no name resolution at all.
        if free == 0 {
            return Ok(());
        }
        let delivered = emit.output.iter().map(|r| key(r).to_owned()).collect::<HashSet<_>>();
        let (names, lookup) = anchors::fill(db, &request.query, scope, Some(found), &delivered, free, soft, request.automatic)?;
        if let Some(coverage) = lookup.coverage() {
            timings.name_coverage(coverage);
        }
        for anchor in names {
            if contexts(&emit.output) + reserve >= 2 || emit.output.len() >= limit {
                break;
            }
            emit.emitted_ids.insert(key(&anchor).to_owned());
            emit.output.push(anchor);
            timings.count(Count::AdditiveNames, 1);
        }
        Ok(())
    }
    /// J3 (additive): eligible automatic lexical targets main's OR window (k per source)
    /// could not reach because ineligible rows filled it. The rows after that window, in bm25
    /// order up to `AUTOMATIC_LEXICAL_SCAN` per source, each scored by its best current
    /// automatic vector; a row counts toward the k per source only once it passes the
    /// automatic cosine floor and live eligibility and was not already delivered (recheck2-B
    /// #2), so sub-floor or ineligible rows never spend the quota. Also counts sources whose
    /// scan ended at the bound short of k admitted targets (`lexical_scan_capped`). The scorer
    /// picks from the nearest passages for `free` slots and drops the rest, so the rest is not
    /// read.
    fn lexical_extras(
        inputs: &PassInputs<'_, '_, '_>,
        allowed: Option<&str>,
        skip: &HashSet<String>,
        cached_or: Option<&[KeywordRow]>,
        free: usize,
    ) -> Result<BTreeMap<String, Value>> {
        #[cfg(test)]
        if READ_EVERY_HIT.with(std::cell::Cell::get) {
            return tests::extras_reading_every_row(inputs, allowed, skip, cached_or);
        }
        let PassInputs { tx, db, request, scope, limit, deadline, score, timings, .. } = *inputs;
        let owned;
        let rows = match cached_or {
            Some(rows) => rows,
            None => {
                let scan = AUTOMATIC_LEXICAL_SCAN.max((limit * 4).min(100));
                let read = keyword_ids(tx, &literal(&request.query, true), scan, scope, allowed);
                timings.add(Stage::KeywordSql, take_keyword_sql());
                owned = read?;
                &owned
            }
        };
        let (mut hits, capped) = Self::discover_beyond(inputs, rows, skip)?;
        timings.count(Count::LexicalScanCapped, capped);
        hits.sort_by(|a, b| b.cosine.total_cmp(&a.cosine));
        let wanted = score.map_or(usize::MAX, |_| shortlist(free));
        let (mut passages, mut last) = (0, 0f32);
        let mut extras = BTreeMap::new();
        for hit in hits {
            check(deadline)?;
            // An experience can be a behavioral lesson, which is no passage.
            let passage = hit.kind != "segment" && hit.memory_type.as_deref() != Some("experience");
            if passage && passages >= wanted && hit.cosine < last {
                continue;
            }
            let Some(mut record) = hydrate(tx, &hit, false)? else { continue };
            let (cosine, semantic) = (hit.cosine, f64::from(hit.cosine) >= floor(&record, false));
            records::merge(
                &mut record,
                json!({"cosine":cosine,"score":f64::from(cosine)+0.25,"match":if semantic {"hybrid"} else {"keyword"}}),
            );
            if record["text"].as_str().is_some_and(|text| !text.trim().is_empty())
                && text_passage(db, &record, true)?
            {
                passages += 1;
                last = cosine;
            }
            extras.insert(key(&record).to_owned(), record);
        }
        Ok(extras)
    }
    /// The first k eligible rows of each source past main's window, as hits, and how many
    /// sources ran out of rows before that.
    fn discover_beyond(
        inputs: &PassInputs<'_, '_, '_>,
        rows: &[KeywordRow],
        skip: &HashSet<String>,
    ) -> Result<(Vec<SearchHit>, usize)> {
        let PassInputs { tx, index, limit, vector, deadline, hydrated, .. } = *inputs;
        let k = (limit * 4).min(100);
        let scan = AUTOMATIC_LEXICAL_SCAN.max(k);
        let (mut out, mut chosen, mut capped) = (Vec::new(), HashSet::new(), 0);
        for rows in rows.chunk_by(|a, b| a.0 == b.0) {
            let mut kept = 0;
            // Main's window: discovered (or found ineligible) by the legacy pass already.
            let beyond = rows.get(k..).unwrap_or_default();
            'source: for rows in beyond.chunks(k.max(1)) {
                check(deadline)?;
                // A node or candidate row is keyed by its own id: one already delivered is no
                // addition.
                let rows = rows.iter().filter(|row| !skip.contains(&row.1));
                for hit in measured(tx, index, rows, vector, true, deadline)? {
                    let Some(hint) = hydrated.hint(tx, &hit, true)? else { continue };
                    if f64::from(hit.cosine) < hint.floor || skip.contains(&hint.id) || !chosen.insert(hint.id) {
                        continue;
                    }
                    out.push(hit);
                    kept += 1;
                    if kept == k {
                        break 'source;
                    }
                }
            }
            capped += usize::from(rows.len() >= scan && kept < k);
        }
        Ok((out, capped))
    }
    // All-term literal admission, then OR discovery:
    // (AND targets, OR-only targets, discovered hits, optional cached OR scan for additive J3).
    fn lexical_discovery(
        inputs: &PassInputs<'_, '_, '_>,
        allowed: Option<&str>,
        keywords: Option<KeywordRows>,
        curated_map: &HashMap<(String, String, i64), SearchHit>,
        matches: &mut BTreeMap<String, Value>,
        keyword_targets: &mut HashSet<String>,
    ) -> Result<(
        HashSet<String>,
        HashSet<String>,
        Vec<SearchHit>,
        Option<Vec<(String, String, i64)>>,
    )> {
        #[cfg(test)]
        if READ_EVERY_HIT.with(std::cell::Cell::get) {
            return tests::lexical_reading_every_hit(inputs, allowed, keywords, curated_map, matches, keyword_targets);
        }
        let PassInputs {
            tx,
            index,
            request,
            limit,
            vector,
            deadline,
            ..
        } = *inputs;
        let k = (limit * 4).min(100);
        let KeywordRows { or_rows, and_rows, .. } = match keywords {
            Some(rows) => rows,
            None => KeywordRows::read(tx, request, limit, allowed, deadline)?,
        };
        let first_k = |rows: &[KeywordRow]| -> Vec<KeywordRow> {
            let mut counts = HashMap::<&str, usize>::new();
            rows.iter()
                .filter(|(kind, _, _)| {
                    let count = counts.entry(kind.as_str()).or_default();
                    *count += 1;
                    *count <= k
                })
                .cloned()
                .collect()
        };
        let or_window = first_k(&or_rows);
        // One word: the all-word and any-word searches are the same.
        let and_rows = and_rows.unwrap_or_else(|| or_window.clone());
        if !request.automatic {
            // Existing all-term literal admission stays unchanged. Semantic-only OR discovery
            // below requires native cosine admission; a shared name token is not an identity anchor.
            Self::keywords_from_rows(tx, and_rows.clone(), matches, keyword_targets)?;
        }
        // Public hybrid scores combine literal and OR discovery provenance.
        // Preserve that wire shape, but only actual all-term FTS admission is
        // exempt from passage scoring. Automatic lookup records provenance only.
        let mut and_targets = keyword_targets.clone();
        if request.automatic {
            // Names only: a memory that is gone is dropped when it is read.
            for (kind, target, _) in and_rows {
                if kind != "segment" {
                    and_targets.insert(target);
                } else if let Some(part) = inputs.hydrated.part(tx, &target)? {
                    and_targets.insert(part.memory);
                }
            }
        }
        let mut or_only = HashSet::new();
        let (found, unmeasured): (Vec<_>, Vec<_>) =
            or_window.iter().partition(|row| curated_map.contains_key(*row));
        let mut discoveries: Vec<SearchHit> =
            found.into_iter().map(|row| curated_map[row].clone()).collect();
        discoveries.extend(measured(tx, index, unmeasured, vector, request.automatic, deadline)?);
        for hit in &discoveries {
            // Keep the hit for the later keyword exception, but it cannot add provenance.
            if f64::from(hit.cosine) < MIN_FLOOR {
                continue;
            }
            if let Some(hint) = inputs.hydrated.hint(tx, hit, request.automatic)? {
                if f64::from(hit.cosine) >= hint.floor {
                    if !and_targets.contains(&hint.id) {
                        or_only.insert(hint.id.clone());
                    }
                    keyword_targets.insert(hint.id);
                }
            }
        }
        let cached_or = (request.automatic && additive_enabled()).then_some(or_rows);
        Ok((and_targets, or_only, discoveries, cached_or))
    }
    /// Reads and admits into `matches` the hits the passage scorer picks from, and returns the
    /// rest for `finish_and_emit`, which reads one only when the result gets to it. Hits come
    /// best first: once the shortlist is full, with every tie of its last passage, a later
    /// passage could only be cut from it and is not read at all. File parts and all-word
    /// matches never go to the scorer. Deliveries are those of reading every hit.
    fn admit_hits(
        inputs: &PassInputs<'_, '_, '_>,
        hits: Vec<SearchHit>,
        keyword_targets: &HashSet<String>,
        or_only: &HashSet<String>,
        matches: &mut BTreeMap<String, Value>,
    ) -> Result<Waiting> {
        #[cfg(test)]
        if READ_EVERY_HIT.with(std::cell::Cell::get) {
            tests::admit_every_hit(inputs, hits, keyword_targets, matches)?;
            return Ok(Waiting::default());
        }
        let PassInputs { tx, db, request, limit, deadline, score, hydrated, .. } = *inputs;
        // Without a scorer every passage stays.
        let shortlist = score.map_or(usize::MAX, |_| shortlist(limit));
        // Explicit recall already holds its all-word rows, not yet measured: a hit gives such a
        // row its place in the order, so it is read now.
        let unmeasured: HashSet<String> = matches
            .iter()
            .filter(|(_, row)| row["cosine"].is_null())
            .map(|(id, _)| id.clone())
            .collect();
        let mut waiting = Vec::new();
        let (mut passages, mut last) = (0, 0f32);
        for hit in hits {
            check(deadline)?;
            let kind = hit.memory_type.as_deref();
            let full = passages == shortlist && hit.cosine < last;
            // A node or candidate is its own target, a part of a file belongs to the file.
            let mut waits = false;
            if hit.kind != "segment" && !unmeasured.contains(&hit.target) {
                let keyword = keyword_targets.contains(&hit.target);
                let all_words = keyword && !or_only.contains(&hit.target);
                let text = kind.is_some_and(|kind| kind != "media");
                let least = if text { text_floor(request.automatic) } else { MIN_FLOOR };
                if f64::from(hit.cosine) < least && !keyword {
                    continue;
                }
                // An experience can be a behavioral lesson, which is no passage.
                if full && text && !all_words && kind != Some("experience") {
                    continue;
                }
                waits = full || all_words;
            } else if hit.kind == "segment" && kind == Some("media") {
                waits = unmeasured.is_empty()
                    || hydrated.part(tx, &hit.target)?.is_none_or(|p| !unmeasured.contains(&p.memory));
            }
            if waits {
                waiting.push(hit);
                continue;
            }
            let Some((id, record)) = Self::admit(inputs, &hit, keyword_targets)? else {
                continue;
            };
            let old = matches.get(&id);
            if old.is_none()
                && record["text"].as_str().is_some_and(|text| !text.trim().is_empty())
                && text_passage(db, &record, or_only.contains(&id))?
                && passages < shortlist
            {
                passages += 1;
                last = hit.cosine;
            }
            if old.is_none_or(|old| {
                old["cosine"].is_null() || number(&record, "score", 0.) > number(old, "score", 0.)
            }) {
                matches.insert(id, record);
            }
        }
        waiting.reverse();
        Ok(Waiting { hits: waiting, admitted: matches.keys().cloned().collect() })
    }
    /// The live row of one hit, scored, unless its floor or its content keeps it out.
    fn admit(
        inputs: &PassInputs<'_, '_, '_>,
        hit: &SearchHit,
        keyword_targets: &HashSet<String>,
    ) -> Result<Option<(String, Value)>> {
        let PassInputs { tx, db, request, hydrated, .. } = *inputs;
        let Some(mut record) = hydrated.current(tx, hit)? else {
            return Ok(None);
        };
        // A file's scope can change while its segment vectors stay current.
        if let Some(scope) = request.scope.as_deref() {
            records::scope(&mut record)?;
            if !record["scope"].as_array().is_some_and(|scopes| scopes.iter().any(|s| s == scope)) {
                return Ok(None);
            }
        }
        let id = key(&record).to_owned();
        let keyword = keyword_targets.contains(&id);
        let cosine = hit.cosine as f64;
        if cosine < floor(&record, request.automatic) && !keyword {
            return Ok(None);
        }
        if request.automatic && !automatic_allowed(db, &record)? {
            return Ok(None);
        }
        let keyword_semantic = keyword && cosine >= floor(&record, false);
        records::merge(
            &mut record,
            json!({
                "cosine":cosine,
                "score":cosine+if keyword {0.25}else{0.0},
                "match":if keyword_semantic{"hybrid"}else if keyword {"keyword"}else{"semantic"}
            }),
        );
        Ok(Some((id, record)))
    }
    /// The row of a hit `admit_hits` left waiting, if it is still wanted. `emitted` is the
    /// result so far: automatic recall delivers one file, so parts of other files are passed
    /// over by their hash alone.
    fn admit_waiting(
        inputs: &PassInputs<'_, '_, '_>,
        hit: &SearchHit,
        keyword_targets: &HashSet<String>,
        or_only: &HashSet<String>,
        admitted: &mut HashSet<String>,
        emitted: Option<&Emitter>,
    ) -> Result<Option<(String, Value)>> {
        let PassInputs { tx, db, request, deadline, score, hydrated, .. } = *inputs;
        check(deadline)?;
        let Some(hint) = hydrated.hint(tx, hit, request.automatic)? else {
            return Ok(None);
        };
        if admitted.contains(&hint.id)
            || (f64::from(hit.cosine) < hint.floor && !keyword_targets.contains(&hint.id))
            || (hint.file.as_deref())
                .is_some_and(|sha| emitted.is_some_and(|e| e.other_file(request.automatic, sha)))
        {
            return Ok(None);
        }
        // Nearly every hit that waits is an experience past the scorer's shortlist. Reading each
        // one to find that out took seconds for a question no memory answers.
        if score.is_some()
            && hit.memory_type.as_deref() == Some("experience")
            && (!keyword_targets.contains(&hint.id) || or_only.contains(&hint.id))
            && (hit.kind == "candidate" || (hit.kind == "node" && behavior(db, &hint.id)?.is_none()))
        {
            admitted.insert(hint.id);
            return Ok(None);
        }
        let Some((id, record)) = Self::admit(inputs, hit, keyword_targets)? else {
            return Ok(None);
        };
        admitted.insert(id.clone());
        // A passage found here is past the scorer's shortlist.
        if score.is_some() && text_passage(db, &record, or_only.contains(&id))? {
            return Ok(None);
        }
        Ok(Some((id, record)))
    }
    // Deep recall: Hot and Cold raw passages plus episode FTS, validated before joining `matches`.
    fn add_deep_raw(
        inputs: &PassInputs<'_, '_, '_>,
        soft: Instant,
        archived: impl FnOnce() -> Result<Vec<SearchHit>>,
        deep_raw: Vec<SearchHit>,
        clock: &mut Instant,
        matches: &mut BTreeMap<String, Value>,
    ) -> Result<()> {
        #[cfg(test)]
        if READ_EVERY_HIT.with(std::cell::Cell::get) {
            return tests::deep_raw_reading_every_hit(inputs, archived, deep_raw, matches);
        }
        let rows = Self::raw_passages(inputs, soft, archived, deep_raw, inputs.limit, clock, |_| Ok(Some(false)))?;
        for (id, row) in rows {
            matches.entry(id).or_insert(row);
        }
        Ok(())
    }
    // Raw passages by words and by meaning that the scorer accepts. `historical` says whether a
    // message may be shown, and whether as an old one. Reading and scoring end at `soft`: what
    // was read by then is scored, what was scored by then is returned.
    fn raw_passages(
        inputs: &PassInputs<'_, '_, '_>,
        soft: Instant,
        archived: impl FnOnce() -> Result<Vec<SearchHit>>,
        mut hits: Vec<SearchHit>,
        limit: usize,
        clock: &mut Instant,
        historical: impl Fn(&str) -> Result<Option<bool>>,
    ) -> Result<BTreeMap<String, Value>> {
        let PassInputs { tx, db, request, deadline, score, timings, .. } = *inputs;
        // The last part of the time left stays for the step after.
        let until = |keep: u32| {
            let now = Instant::now();
            (now + soft.saturating_duration_since(now) * (keep - 1) / keep).min(soft)
        };
        let in_time = |end: Instant, read: &mut dyn FnMut() -> Result<()>| match bounded(db, end, deadline, read) {
            Err(error) if soft_bound(&error) && Instant::now() < deadline => {
                timings.archive_incomplete("deadline");
                Ok(())
            }
            read => read,
        };
        // Read while the archive is still being searched. These are scored last, so an ordinary
        // question leaves half of its time to what the search finds.
        let mut passages = Vec::new();
        let end = until(if request.effort == "deep" { 4 } else { 2 });
        in_time(end, &mut || {
            for id in raw_keyword_ids(tx, &request.query, (limit * 4).min(100))? {
                next_read(end)?;
                if let Some(historical) = historical(&id)? {
                    passages.extend(records::matched_passage(tx, &id, &request.query, historical)?);
                }
            }
            Ok(())
        })?;
        *clock = timings.lap(Stage::Fallback, *clock);
        let cold = archived()?;
        timings.count(Count::ColdHits, cold.len());
        *clock = timings.lap(Stage::SearchCold, *clock);
        hits.extend(cold);
        hits.retain(|hit| f64::from(hit.cosine) >= TEXT_FLOOR);
        let mut cosines = HashMap::<String, Value>::new();
        for hit in &hits {
            cosines.entry(hit.target.clone()).or_insert_with(|| json!(hit.cosine));
        }
        let mut found = BTreeMap::new();
        for mut row in passages {
            // The value a semantic row shows, so that equal distances keep their order.
            let cosine = cosines.remove(key(&row)).and_then(|v| v.as_f64());
            records::merge(
                &mut row,
                json!({
                    "score":cosine.unwrap_or(TEXT_FLOOR)+0.25,
                    "cosine":cosine,
                    "match":if cosine.is_some(){"hybrid"}else{"keyword"}
                }),
            );
            found.insert(key(&row).to_owned(), row);
        }
        // Passages without the words, nearest first. The scorer takes only so many of them
        // and the rest is dropped, so the rest is not read.
        hits.retain(|hit| cosines.remove(&hit.target).is_some());
        hits.sort_by(|a, b| b.cosine.total_cmp(&a.cosine).then_with(|| a.target.cmp(&b.target)));
        let wanted = if score.is_some() { shortlist(limit) } else { usize::MAX };
        let end = until(2);
        in_time(end, &mut || {
            let mut read = 0;
            for hit in &hits {
                if read == wanted {
                    break;
                }
                next_read(end)?;
                let episode: Option<String> = db
                    .query_row("SELECT episode_id FROM episode_chunks WHERE id=?", [&hit.target], |r| r.get(0))
                    .optional()?;
                let Some(historical) = episode.map_or(Ok(None), |id| historical(&id))? else { continue };
                let Some(mut row) = hydrate(tx, hit, historical)? else { continue };
                records::merge(
                    &mut row,
                    json!({"cosine":hit.cosine,"score":hit.cosine,"match":"semantic"}),
                );
                // The scorer passes over a blank passage.
                read += usize::from(row["text"].as_str().is_some_and(|t| !t.trim().is_empty()));
                found.insert(key(&row).to_owned(), row);
            }
            Ok(())
        })?;
        // The scorer stops a little after its time; that must not cost what it scored before.
        let over = std::cell::Cell::new(false);
        let scored = |documents: &[&str], _: Instant| {
            let logits = match score {
                Some(score) if !over.get() => score(documents, soft),
                _ => return Ok(vec![f32::MIN; documents.len()]),
            };
            match logits {
                Err(error) if soft_bound(&error) => {
                    timings.archive_incomplete("deadline");
                    over.set(true);
                    Ok(vec![f32::MIN; documents.len()])
                }
                logits => logits,
            }
        };
        let scored: Option<&TextScore<'_>> = if score.is_some() { Some(&scored) } else { None };
        validate_text_passages(db, &mut found, limit, deadline, scored, &HashSet::new(), request.explain)?;
        Ok(found)
    }
    // Archive cut: raw fallback passages and, for automatic recall, at most one parked candidate.
    fn add_archive_fallback(
        inputs: &PassInputs<'_, '_, '_>,
        soft: Instant,
        archived: impl FnOnce() -> Result<Vec<SearchHit>>,
        parked_preview: Option<Result<Vec<SearchHit>>>,
        clock: &mut Instant,
        matches: &mut BTreeMap<String, Value>,
    ) -> Result<()> {
        let PassInputs {
            tx,
            db,
            request,
            limit,
            at,
            deadline,
            score,
            timings,
            ..
        } = *inputs;
        let fallback_limit = Self::fallback_limit(request);
        #[cfg(not(test))]
        let every_hit = request.automatic;
        #[cfg(test)]
        let every_hit = request.automatic || READ_EVERY_HIT.with(std::cell::Cell::get);
        let mut fallback = if every_hit {
            let fallback_hits = archived()?;
            timings.count(Count::ColdHits, fallback_hits.len());
            *clock = timings.lap(Stage::SearchCold, *clock);
            Self::raw_fallback_scored(
                tx,
                fallback_hits,
                &request.query,
                fallback_limit,
                !request.automatic,
                at,
                deadline,
                score,
                request.explain,
            )?
        } else {
            let state = |episode: &str| Self::raw_fallback_state(tx, episode);
            let rows = Self::raw_passages(inputs, soft, archived, Vec::new(), fallback_limit, clock, state)?;
            let mut rows: Vec<Value> = rows.into_values().collect();
            for row in &mut rows {
                ranked(db, row, at)?;
                row["related"] = json!([]);
            }
            rows.sort_by(order);
            rows.truncate(fallback_limit);
            rows
        };
        if request.automatic {
            let mut parked = Vec::new();
            for hit in parked_preview.ok_or(Error::Unavailable(
                "Parked candidate preview is unavailable",
            ))?? {
                if (hit.cosine as f64) < AUTO_FLOOR {
                    continue;
                }
                if let Some(mut row) = records::candidate(db, &hit.target)? {
                    if !automatic_allowed(db, &row)? {
                        continue;
                    }
                    finish(db, &mut row, at)?;
                    records::merge(
                        &mut row,
                        json!({
                            "category":"memory",
                            "cosine":hit.cosine,
                            "score":hit.cosine,
                            "match":"semantic",
                            "related":[],
                            "duplicate_ids":[]
                        }),
                    );
                    let label = source_label(&row);
                    if let Some(full) = row["_full_text"].as_str() {
                        row["_full_render"] =
                            json!(format!("Unverified historical candidate{label}: {full}"));
                    }
                    row["text"] = json!(format!(
                        "Unverified historical candidate{label}: {}",
                        row["text"].as_str().unwrap_or("")
                    ));
                    parked.push(row);
                }
            }
            parked.sort_by(order);
            let mut eligible: BTreeMap<String, Value> = parked
                .into_iter()
                .map(|row| (key(&row).to_owned(), row))
                .collect();
            validate_text_passages(
                db,
                &mut eligible,
                limit,
                deadline,
                score,
                &HashSet::new(),
                request.explain,
            )?;
            let mut parked: Vec<Value> = eligible.into_values().collect();
            parked.sort_by(order);
            if let Some(row) = parked.into_iter().next() {
                fallback.push(row);
            }
        }
        for row in fallback {
            matches.entry(key(&row).into()).or_insert(row);
        }
        Ok(())
    }
    /// Whether this row waits until all words have their places: a picture from a chat has to be
    /// opened before it says anything. One whose name was asked for keeps its place, and so do
    /// all with `effort=deep`, where passages would leave them none.
    fn set_aside(inputs: &PassInputs<'_, '_, '_>, row: &Value, and_targets: &HashSet<String>) -> Result<bool> {
        let request = &inputs.request;
        let named = || row["text"].as_str().is_some_and(|name| !name.is_empty() && request.query.contains(name));
        Ok(request.effort != "deep" && !and_targets.contains(key(row)) && inputs.hydrated.picture(inputs.tx, row)? && !named())
    }
    // The emitter stops at limit. Complete all rows tied on the two primary
    // keys, including the last tie, before ordering by decay and feedback.
    // A hidden row, duplicate or full category never consumes an output slot.
    fn finish_and_emit(
        inputs: &PassInputs<'_, '_, '_>,
        emit: &mut Emitter,
        matches: BTreeMap<String, Value>,
        mut waiting: Waiting,
        keyword_targets: &HashSet<String>,
        and_targets: &HashSet<String>,
        or_only: &HashSet<String>,
        mut clock: Instant,
    ) -> Result<()> {
        let mut pending = Vec::new();
        for row in matches.into_values() {
            if Self::set_aside(inputs, &row, and_targets)? { &mut emit.pictures } else { &mut pending }.push(row);
        }
        // Best last so draining a tie doesn't shift the remaining rows.
        pending.sort_by(|a, b| primary_order(b, a));
        while emit.output.len() < inputs.limit {
            // Read every waiting hit that ranks with the best row in hand or above it.
            while let Some(hit) = waiting.hits.pop_if(|hit| {
                pending.last().is_none_or(|best| relevance(best) <= f64::from(hit.cosine))
            }) {
                let row = Self::admit_waiting(
                    inputs, &hit, keyword_targets, or_only, &mut waiting.admitted, Some(emit),
                )?;
                if let Some((_, row)) = row {
                    if Self::set_aside(inputs, &row, and_targets)? {
                        emit.pictures.push(row);
                        continue;
                    }
                    let at = pending.partition_point(|old| primary_order(old, &row).is_gt());
                    pending.insert(at, row);
                }
            }
            clock = inputs.timings.lap(Stage::Hydration, clock);
            let Some(best) = pending.last() else { break };
            let start = pending.partition_point(|row| primary_order(row, best).is_gt());
            let group = pending.drain(start..).filter(|row| {
                row["type"] != "media"
                    || !emit.other_file(inputs.request.automatic, row["sha256"].as_str().unwrap_or(""))
            });
            let mut records = Self::finish_rows(inputs, group)?;
            records.sort_by(order);
            inputs.timings.count(Count::Finished, records.len());
            clock = inputs.timings.lap(Stage::Finish, clock);
            let result = Self::emit_rows(inputs, emit, records, and_targets, or_only);
            clock = inputs.timings.lap(Stage::Rows, clock);
            result?;
        }
        Ok(())
    }
    // Completes admitted rows: media sources, ranking fields, period gate and query feedback.
    fn finish_rows(
        inputs: &PassInputs<'_, '_, '_>,
        matches: impl IntoIterator<Item = Value>,
    ) -> Result<Vec<Value>> {
        let PassInputs {
            db,
            request,
            period,
            at,
            ..
        } = *inputs;
        let qkey = (!request.automatic).then(|| importance::query_key(&request.query));
        let mut records = Vec::new();
        for mut row in matches {
            if !records::media_sources(db, &mut row)? || (request.automatic && captured_image(&row)) {
                continue;
            }
            finish(db, &mut row, at)?;
            // Exact half-open gate on the reported original source time.
            if period
                .as_ref()
                .is_some_and(|(period, _)| !period.contains(&row["source_occurred_at"]))
            {
                continue;
            }
            if request.automatic && row["type"] == "media" {
                records::media_pointer(db, &mut row)?;
            }
            if request.automatic && row["category"] == "media_reference" {
                // A file pointer is complete; the stored body length does not apply to it.
                row.as_object_mut().unwrap().remove("text_truncated");
            }
            if let Some(qkey) = qkey.as_deref() {
                let mut stmt = db.prepare_cached(
                    "SELECT shown,cited FROM query_feedback WHERE query_key=? AND target=?",
                )?;
                let feedback: Option<(i64, i64)> = stmt
                    .query_row(params![qkey, key(&row)], |r| Ok((r.get(0)?, r.get(1)?)))
                    .optional()?;
                let f = feedback
                    .map(|(shown, cited)| {
                        ((2 * cited - shown) as f64 / (shown.max(1) as f64)).clamp(-1., 1.)
                    })
                    .unwrap_or(0.);
                row["_feedback"] = json!(if row.get("behavior").is_some_and(|v| !v.is_null()) {
                    f.max(0.)
                } else {
                    f
                });
            }
            records.push(row);
        }
        Ok(records)
    }
    // Emits ranked rows after what `emit` holds (the name anchors first); records the
    // meaningful facts. The additive phase continues the same state.
    fn emit_rows(
        inputs: &PassInputs<'_, '_, '_>,
        emit: &mut Emitter,
        records: Vec<Value>,
        and_targets: &HashSet<String>,
        or_only: &HashSet<String>,
    ) -> Result<()> {
        let PassInputs {
            db,
            request,
            scope,
            period,
            limit,
            ..
        } = *inputs;
        let Emitter {
            output,
            facts,
            emitted_ids,
            contexts,
            grouped,
            suggestions,
            media,
            additive,
            connection_aliases,
            ..
        } = emit;
        for mut row in records {
            if output.len() >= limit {
                break;
            }
            if emitted_ids.contains(key(&row)) {
                continue;
            }
            // Automatic only: the same framing applied to the complete stored assertion.
            let mut full: Option<String> = None;
            if request.automatic {
                if !Self::frame_automatic(&mut row, &mut full, output, grouped, suggestions, media, !*additive) {
                    continue;
                }
            } else if Self::repeats(&row, output, grouped, media, request.effort == "deep") {
                continue;
            } else if request.effort != "cheap" && row["tier"] == "durable" {
                row["related"] = json!(records::related(
                    db,
                    key(&row),
                    if request.effort == "deep" { 2 } else { 1 },
                    scope
                )?);
            }
            let mut connections = Vec::new();
            let related = Instant::now();
            if row["tier"] == "durable" && period.is_none() && records::meaningful(db, &row)? {
                for endpoint in records::related(db, key(&row), 1, scope)? {
                    if !records::entity_type(db, endpoint["type"].as_str().unwrap_or(""))? {
                        continue;
                    }
                    let Some(base) = records::one(
                        db,
                        &format!(
                            "SELECT {},n.text AS name FROM node_versions n WHERE n.id=? AND n.state='active' AND \
                            n.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=n.id)",
                            records::NODE_SUMMARY
                        ),
                        [key(&endpoint)],
                    )?
                    else {
                        continue;
                    };
                    if eligibility::legacy_only(db, key(&base), base["version"].as_i64().unwrap())?
                    {
                        continue;
                    }
                    connections.push((endpoint, base));
                }
            }
            crate::recall_timings::note(Stage::ConnectionRelated, related);
            if request.automatic {
                Self::render_automatic(db, &mut row, full, &connections)?;
            }
            if records::meaningful(db, &row)? {
                facts.push(row.clone());
            }
            if request.explain {
                Self::explain_ranked(inputs, &mut row, and_targets, or_only);
            }
            row.as_object_mut().unwrap().remove("_full_text");
            row.as_object_mut().unwrap().remove("_feedback");
            emitted_ids.insert(key(&row).to_owned());
            let basis = row.clone();
            // Retain the admitted fact before spending any shared slot on its connections.
            output.push(row);
            for (_, base) in connections {
                if *contexts >= 2 || output.len() >= limit {
                    break;
                }
                if emitted_ids.contains(key(&base))
                    || !anchors::connection_name_matches(db, &base, &request.query, request.automatic, connection_aliases)?
                {
                    continue;
                }
                let mut rendered = base.clone();
                rendered.as_object_mut().unwrap().remove("name");
                let at = Instant::now();
                let anchor = anchors::from_connection(db, &rendered, scope, request.automatic.then_some(request.query.as_str()));
                crate::recall_timings::note(Stage::ConnectionRender, at);
                if let Some(mut anchor) = anchor? {
                    anchor["match"] = json!("recorded_connection");
                    anchor["basis_memory_id"] = basis["id"].clone();
                    anchor["score"] = basis["score"].clone();
                    anchor["cosine"] = basis["cosine"].clone();
                    emitted_ids.insert(key(&anchor).to_owned());
                    *contexts += 1;
                    output.push(anchor);
                }
            }
        }
        Ok(())
    }
    /// Explicit recall: whether this row gives its place to the next one. A memory with the words of
    /// one already shown leaves its id there. Of the pictures taken from chats, which say nothing
    /// but a file name, an ordinary question gets the nearest few.
    fn repeats(
        row: &Value,
        output: &mut [Value],
        grouped: &mut BTreeMap<String, String>,
        media: &mut i32,
        deep: bool,
    ) -> bool {
        if captured_image(row) {
            *media += 1;
            return *media > PICTURES && !deep;
        }
        if row["type"] == "media" || row["type"] == "raw_episode" {
            return false;
        }
        let words = row["_full_text"].as_str().or(row["text"].as_str()).unwrap_or("");
        let words = unicode::casefold(words).split_whitespace().collect::<Vec<_>>().join(" ");
        let signature = format!("{}\0{}\0{}\0{words}", row["category"], row["type"], row["scope"]);
        let Some(first) = grouped.get(&signature).and_then(|id| output.iter_mut().find(|r| key(r) == id)) else {
            grouped.insert(signature, key(row).to_owned());
            return false;
        };
        match first["duplicate_ids"].as_array_mut() {
            Some(ids) => ids.push(row["id"].clone()),
            None => first["duplicate_ids"] = json!([row["id"]]),
        }
        true
    }
    // Automatic framing of one row. False skips it: folded into a duplicate or out of category
    // slots. Without `fold` (additive rows) a duplicate of an emitted row is skipped and the
    // emitted row is left exactly as it was.
    #[allow(clippy::too_many_arguments)]
    fn frame_automatic(
        row: &mut Value,
        full: &mut Option<String>,
        output: &mut [Value],
        grouped: &mut BTreeMap<String, String>,
        suggestions: &mut i32,
        media: &mut i32,
        fold: bool,
    ) -> bool {
        let signature = format!(
            "{}\0{}\0{}\0{}",
            row["category"],
            row["authority"],
            row["scope"],
            if row["type"] == "media" {
                row["sha256"].as_str().unwrap_or("").to_owned()
            } else {
                unicode::casefold(
                    row["_full_text"]
                        .as_str()
                        .unwrap_or(row["text"].as_str().unwrap_or("")),
                )
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .trim_end_matches(['.', '!'])
                .to_owned()
            }
        );
        // Duplicates fold into the emitted row with the same signature, found by id (rows
        // can be removed or reordered between the legacy and additive emissions).
        if let Some(index) = grouped
            .get(&signature)
            .and_then(|id| output.iter().position(|r| key(r) == id))
        {
            if !fold {
                return false;
            }
            let previous = &mut output[index];
            previous["duplicate_ids"]
                .as_array_mut()
                .unwrap()
                .push(row["id"].clone());
            for evidence in row["evidence"].as_array().into_iter().flatten() {
                if !previous["evidence"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|r| {
                        r["episode_id"] == evidence["episode_id"]
                            && r["start"] == evidence["start"]
                            && r["end"] == evidence["end"]
                    })
                {
                    previous["evidence"]
                        .as_array_mut()
                        .unwrap()
                        .push(evidence.clone());
                }
            }
            return false;
        }
        if row["category"] == "behavioral_suggestion" {
            if *suggestions == 2 {
                return false;
            }
            *suggestions += 1;
        }
        if row["category"] == "media_reference" {
            if *media == 1 {
                return false;
            }
            *media += 1;
        }
        grouped.insert(signature, key(row).to_owned());
        row["duplicate_ids"] = json!([]);
        *full = row
            .as_object_mut()
            .unwrap()
            .remove("_full_render")
            .or_else(|| row.get("_full_text").cloned())
            .and_then(|v| v.as_str().map(str::to_owned));
        if let Some(date) = row["source_occurred_at"].as_str() {
            let prefix = format!("Source {}: ", &date[..10.min(date.len())]);
            if let Some(full) = full.as_mut() {
                *full = format!("{prefix}{full}");
            }
            row["text"] = json!(format!("{prefix}{}", row["text"].as_str().unwrap_or("")));
            if row["behavior"].is_object() {
                row["behavior"]["applicability"] = json!(format!(
                    "{prefix}{}",
                    row["behavior"]["applicability"].as_str().unwrap_or("")
                ));
            }
        }
        true
    }
    // Automatic connection provenance suffix and the additive complete `full_text` rendering.
    fn render_automatic(
        db: &rusqlite::Connection,
        row: &mut Value,
        mut full: Option<String>,
        connections: &[(Value, Value)],
    ) -> Result<()> {
        // Role-only requests retain recorded names without inventing standalone subjects.
        // Keep related=[] and never alter the stored assertion or behavioral applicability.
        let mut provenance = Vec::new();
        for (endpoint, base) in connections {
            let name = base["name"].as_str().unwrap();
            if anchors::contains_name(name, row["text"].as_str().unwrap_or("")) {
                continue;
            }
            let clean = name
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(160)
                .collect::<String>();
            provenance.push(format!(
                "{clean} [{}; {} {}; edge {}]",
                base["type"].as_str().unwrap(),
                endpoint["relation"].as_str().unwrap(),
                endpoint["direction"].as_str().unwrap(),
                endpoint["edge_id"].as_str().unwrap()
            ));
            if provenance.len() == 2 {
                break;
            }
        }
        if !provenance.is_empty() {
            // Same suffix for both renderings; `text` decides it, so legacy output is unchanged.
            if let Some(full) = full.as_mut() {
                *full = format!("{full} (Connected: {})", provenance.join("; "));
            }
            row["text"] = json!(format!(
                "{} (Connected: {})",
                row["text"].as_str().unwrap_or(""),
                provenance.join("; ")
            ));
        }
        // Additive complete rendering for current-fact rows only; legacy `text` keeps
        // its summary for old bridges. Long bodies travel whole when the rendering
        // fits one reminder (owner decision 2026-11-02); sensitive types stay withheld.
        if let Some(full) = full {
            if row["category"] == "memory"
                && row["type"] != "media"
                && row["behavior"].is_null()
                && full.len() <= FULL_TEXT_BYTES
                && !sensitive_type(db, row["type"].as_str().unwrap_or(""))?
            {
                row["full_text"] = json!(full);
            }
        }
        Ok(())
    }
    fn explain_ranked(
        inputs: &PassInputs<'_, '_, '_>,
        row: &mut Value,
        and_targets: &HashSet<String>,
        or_only: &HashSet<String>,
    ) {
        let PassInputs {
            request,
            scope,
            period,
            archive,
            score,
            ..
        } = *inputs;
        // Facts the pipeline already computed for this returned row; no extra search or clock.
        let raw = row["tier"] == "raw" || row["type"] == "raw_episode";
        let deep =
            request.effort == "deep" && !request.automatic && scope.is_none() && period.is_none();
        let (route, gate) = if raw {
            (if deep { "deep_raw" } else { "raw_fallback" }, TEXT_FLOOR)
        } else if row["tier"] == "candidate" && row["historical"] == true {
            ("parked_fallback", AUTO_FLOOR)
        } else {
            ("ranked", floor(row, request.automatic))
        };
        let logit = row.as_object_mut().unwrap().remove("_logit");
        row["explain"] = json!({
            "route": route,
            "pass": if archive { "archive" } else { "hot" },
            "ann": {"cosine": row["cosine"], "floor": gate},
            "lexical": {
                "and_literal": and_targets.contains(key(row)),
                "or_discovery": or_only.contains(key(row)),
                "episode_fts": raw && matches!(row["match"].as_str(), Some("keyword" | "hybrid")),
            },
            "passage_validation": match logit {
                Some(logit) => json!({"status":"passed","logit":logit,"floor":SEMANTIC_TEXT_LOGIT_FLOOR}),
                None => json!({
                    "status":"not_run",
                    "reason":if score.is_none() {"no_scorer"} else {"route_exempt"}
                }),
            },
            // Ranked rows only; anchors and connections are positional.
            "ordering": "sort_key",
            "sort_key": [relevance(row), number(row, "score", 0.), number(row, "decay", 1.), number(row, "importance", 0.5), number(row, "_feedback", 0.), key(row)],
        });
    }
    fn explain_positional(output: &mut [Value], archive: bool) {
        for row in output.iter_mut().filter(|r| r.get("explain").is_none()) {
            let route = match row["match"].as_str() {
                Some("entity_name") => "anchor",
                Some("partial_entity_name") => "partial_anchor",
                Some("recorded_connection") => "recorded_connection",
                _ => "positional",
            };
            row["explain"] = json!({
                "route":route,
                "pass":if archive { "archive" } else { "hot" },
                "ordering":"positional",
                "sort_key":null,
                "passage_validation":{"status":"not_run","reason":"positional"}
            });
        }
    }
    fn keywords_from_rows(
        tx: &ReadTxn<'_>,
        rows: Vec<(String, String, i64)>,
        found: &mut BTreeMap<String, Value>,
        targets: &mut HashSet<String>,
    ) -> Result<()> {
        for (kind, id, version) in rows {
            let hit = SearchHit {
                seq: 0,
                target: id,
                kind,
                version,
                cosine: 0.,
                memory_type: None,
            };
            if let Some(mut row) = hydrate(tx, &hit, false)? {
                records::merge(&mut row, json!({"score":TEXT_FLOOR+0.25,"match":"keyword"}));
                targets.insert(key(&row).into());
                found.entry(key(&row).into()).or_insert(row);
            }
        }
        Ok(())
    }
    #[cfg(test)]
    fn discover(
        tx: &ReadTxn<'_>,
        query: &str,
        limit: usize,
        scope: Option<&str>,
        allowed: Option<&str>,
        vector: &[f32; 768],
        automatic: bool,
        hits: &mut Vec<SearchHit>,
    ) -> Result<()> {
        let rows = keyword_ids(tx, query, (limit * 4).min(100), scope, allowed)?;
        hits.extend(measured(tx, None, &rows, vector, automatic, Instant::now() + Duration::from_secs(60))?);
        Ok(())
    }
    fn raw_fallback_state(tx: &ReadTxn<'_>, episode_id: &str) -> Result<Option<bool>> {
        let state = tx
            .sql()
            .query_row(&format!("SELECT e.source,e.kind,e.text,e.metadata,({RAW_FALLBACK}),({HISTORICAL}) FROM episodes e \
                WHERE e.id=?"), [episode_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, bool>(4)?,
                    r.get::<_, bool>(5)?,
                ))
            })
            .optional()?;
        let Some((source, kind, text, metadata, allowed, historical)) = state else {
            return Ok(None);
        };
        let metadata: Value = serde_json::from_str(&metadata)?;
        Ok((allowed
            && !raw::legacy_native_context(&source, &kind, text.as_deref(), Some(&metadata)))
        .then_some(historical))
    }
    #[cfg(test)]
    fn raw_fallback(
        tx: &ReadTxn<'_>,
        view: &SearchView<'_>,
        query: &str,
        vector: &[f32; 768],
        limit: usize,
        keywords: bool,
        at: DateTime<Utc>,
    ) -> Result<Vec<Value>> {
        Self::raw_fallback_scored(
            tx,
            view.search(
                Tier::Cold,
                vector,
                (limit * 4).max(8),
                "episode",
                Pool::RawFallback,
                None,
                None,
            )?,
            query,
            limit,
            keywords,
            at,
            Instant::now() + std::time::Duration::from_secs(5),
            None,
            false,
        )
    }
    fn raw_fallback_scored(
        tx: &ReadTxn<'_>,
        hits: Vec<SearchHit>,
        query: &str,
        limit: usize,
        keywords: bool,
        at: DateTime<Utc>,
        deadline: Instant,
        score: Option<&TextScore<'_>>,
        explain: bool,
    ) -> Result<Vec<Value>> {
        let mut found = BTreeMap::new();
        for hit in hits {
            if (hit.cosine as f64) < TEXT_FLOOR {
                continue;
            }
            let episode_id: String = tx.sql().query_row(
                "SELECT episode_id FROM episode_chunks WHERE id=?",
                [&hit.target],
                |r| r.get(0),
            )?;
            let Some(historical) = Self::raw_fallback_state(tx, &episode_id)? else {
                continue;
            };
            if let Some(mut row) = hydrate(tx, &hit, historical)? {
                records::merge(
                    &mut row,
                    json!({"cosine":hit.cosine,"score":hit.cosine,"match":"semantic"}),
                );
                found.entry(key(&row).to_owned()).or_insert(row);
            }
        }
        if keywords {
            for id in raw_keyword_ids(tx, query, (limit * 4).min(100))? {
                let Some(historical) = Self::raw_fallback_state(tx, &id)? else {
                    continue;
                };
                if let Some(mut passage) = records::matched_passage(tx, &id, query, historical)? {
                    let cosine = found.get(key(&passage)).and_then(|v| v["cosine"].as_f64());
                    records::merge(
                        &mut passage,
                        json!({
                            "score":cosine.unwrap_or(TEXT_FLOOR)+0.25,
                            "cosine":cosine,
                            "match":if cosine.is_some(){"hybrid"}else{"keyword"}
                        }),
                    );
                    found.insert(key(&passage).into(), passage);
                }
            }
        }
        validate_text_passages(
            tx.sql(),
            &mut found,
            limit,
            deadline,
            score,
            &HashSet::new(),
            explain,
        )?;
        let mut result = Vec::new();
        for (_, mut row) in found {
            ranked(tx.sql(), &mut row, at)?;
            row["related"] = json!([]);
            if !keywords {
                if !eligibility::automatic_content(row["text"].as_str().unwrap_or("")) {
                    continue;
                }
                let date = source_label(&row);
                let historical = row["historical"] == true;
                row["text"] = json!(format!(
                    "Unverified {}raw passage{date}: {}",
                    if historical { "historical " } else { "" },
                    row["text"]
                        .as_str()
                        .unwrap_or("")
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                ));
                if historical {
                    row["category"] = json!("historical_raw");
                }
                row["importance"] = json!(0.5);
                row["archived"] = json!(0);
            }
            result.push(row);
        }
        result.sort_by(order);
        result.truncate(limit);
        Ok(result)
    }
}
impl Retrieval {
    // Exact names occupy the first two slots before any ranked row. If they
    // fill an ordinary explicit request, scoring cannot change its result.
    // Keep the normal Hot checkpoint/lag checks and read names after releasing
    // the index lock. A miss falls through to a new, self-contained read.
    fn explicit_names(
        projection: &Projection,
        request: &RecallRequest,
        deadline: Instant,
        timings: &RecallTimings,
    ) -> Result<Option<Vec<Value>>> {
        if request.automatic || !(1..=2).contains(&request.limit) || request.effort == "deep"
            || request.since.is_some() || request.source.is_some() || Period::of(request)?.is_some()
        {
            return Ok(None);
        }
        let at = Instant::now();
        let mut wait = SnapshotTiming::default();
        let result = projection.snapshot_hot_timed(
            deadline, true, &mut wait,
            |_, _| Ok(()),
            |tx, ()| {
                timings.absorb_notes(true);
                let start = Instant::now();
                let named = anchors::legacy_until(
                    tx.sql(), &request.query, request.limit, request.scope.as_deref(), false, deadline,
                );
                timings.lap(Stage::NameAnchors, start);
                timings.absorb_notes(false);
                let mut rows = named?.anchors;
                // "Pi" does not answer "Pi Roam": the full search may know the whole name.
                let asked = unicode::name_tokens(&request.query);
                let whole = rows.iter().any(|row| {
                    let words = unicode::name_tokens(row["text"].as_str().unwrap_or(""));
                    asked.iter().all(|word| words.contains(word))
                });
                if rows.len() != request.limit || !whole && asked.len() <= NAME_WORDS {
                    return Ok(None);
                }
                if request.explain {
                    Self::explain_positional(&mut rows, false);
                }
                Ok(Some(rows))
            },
        );
        if wait.behind && matches!(result, Ok(Some(_))) {
            timings.hot_behind();
        }
        timings.index(&wait);
        if !matches!(result, Ok(None)) {
            timings.cut("hot", at.elapsed(), &wait, result.is_ok());
            timings.lap(Stage::FirstPass, at);
            timings.pass("hot");
            timings.count(Count::Passes, 1);
            if result.is_ok() {
                timings.count(Count::Named, request.limit);
            }
        }
        result
    }

    /// Names-first early pass: the exact-name contexts the whole-prompt name index finds
    /// on a fresh read, returned before any embedding or broad SQL. `None` (the early pass
    /// then runs as before) when the request is not an automatic early request, a period
    /// or raw-history filter applies, the index is not ready, nothing is named, or the
    /// read missed its own 750 ms budget. Rows come from the same live visibility, scope,
    /// forgetting, merge and parked-candidate rules as the full request's name rows; the
    /// response is labelled `semantic_pending` (never complete) and the client's full
    /// request of the same demand follows.
    pub(crate) fn early_names(
        store: &Store,
        request: &RecallRequest,
        early_deadline: Instant,
        timings: &RecallTimings,
    ) -> Result<Option<Vec<Value>>> {
        if !(request.automatic && request.early)
            || request.since.is_some()
            || request.source.is_some()
            || Period::of(request)?.is_some()
        {
            return Ok(None);
        }
        let at = Instant::now();
        let names_deadline = early_deadline.min(at + EARLY_NAMES_DEADLINE);
        // T3 adds sender attribution to agent-authored prompts. Leave it in the
        // captured prompt and full search, but it cannot name an early match.
        let raw = request.query.as_str();
        let query = raw
            .split_once("\n\n")
            .filter(|(header, _)| {
                !header.contains('\n')
                    && header.starts_with("[T3 Code: the agent in T3 thread ")
                    && header.ends_with(" sent this message, not the user.]")
            })
            .map_or(raw, |(_, body)| body);
        let read = store.read_until(names_deadline, |tx| {
            let mut rows = anchors::early_context(
                tx.sql(),
                query,
                request.scope.as_deref(),
                request.limit,
                names_deadline,
            )?;
            // One explicit identity question may be part of a longer prompt. Use only
            // that sentence for the provisional name match; the full search keeps its
            // original text and the same full-result priority.
            if rows.is_empty() && request.limit > 0 {
                rows.extend(anchors::early_identity(
                    tx.sql(), query, request.scope.as_deref(), names_deadline,
                )?);
            }
            // Same parked-candidate policy as the full request's final rows.
            cap_parked(tx.sql(), &mut rows, None, request.limit)?;
            rows.retain(has_recorded_connection);
            Ok(rows)
        });
        timings.lap(Stage::NameAnchors, at);
        match read {
            Ok(mut rows) if !rows.is_empty() && Instant::now() < names_deadline => {
                timings.early();
                timings.pass("hot");
                timings.count(Count::Named, rows.len());
                if request.explain {
                    Self::explain_positional(&mut rows, false);
                }
                Ok(Some(rows))
            }
            _ => Ok(None),
        }
    }
}
impl Retrieval {
    /// A prompt longer than the bounded query cannot be searched inside the client's
    /// three-second wait (2026-12: 5 of 167 such early searches delivered anything, the
    /// others only delayed the full request by three seconds). Its early pass is the name
    /// lookup alone; the full request that follows does the search.
    fn too_long_for_early(&self, request: &RecallRequest) -> bool {
        bounded_automatic_query(&self.model, &request.query, &request.context, AUTO_QUERY_TOKENS)
            .is_ok_and(|bounded| bounded != effective_query(request))
    }
}
impl Recall for Retrieval {
    fn recall(&self, request: &RecallRequest, deadline: Instant) -> Result<Vec<Value>> {
        self.recall_timed(request, deadline, &RecallTimings::default())
    }
    fn recall_timed(
        &self,
        request: &RecallRequest,
        deadline: Instant,
        timings: &RecallTimings,
    ) -> Result<Vec<Value>> {
        // Indexing and attachments start nothing new until this answer is out.
        let _live = self.model.live();
        if let Some(rows) = Self::early_names(&self.store, request, deadline, timings)? {
            return Ok(rows);
        }
        if let Some(rows) = Self::explicit_names(&self.projection, request, deadline, timings)? {
            return Ok(rows);
        }
        if request.automatic && request.early && self.too_long_for_early(request) {
            timings.early();
            return Ok(Vec::new());
        }
        let tokens = |text: &str| {
            self.model.tokens(text).map_err(|_| Error::Unavailable("Native query encoding failed"))
        };
        let short = long_prompt::shorten(&self.store, request, &tokens, deadline)?;
        let request = short.as_ref().unwrap_or(request);
        let ahead = request.automatic
            && request.since.is_none()
            && request.source.is_none()
            && Period::of(request)?.is_none();
        let (encoded, keywords) = std::thread::scope(|scope| {
            let keywords = ahead
                .then(|| {
                    std::thread::Builder::new()
                        .spawn_scoped(scope, || KeywordRows::ahead(&self.store, request, deadline))
                        .ok()
                })
                .flatten();
            let at = Instant::now();
            let encoded = self.encode(request, deadline, timings);
            let at = timings.lap(Stage::Embedding, at);
            let keywords = keywords.and_then(|search| search.join().ok().flatten());
            timings.lap(Stage::Lexical, at);
            (encoded, keywords)
        });
        if let Some(rows) = &keywords {
            timings.add(Stage::KeywordSql, rows.took);
        }
        let (vector, query) = encoded?;
        check(deadline)?;
        self.recall_vector(request, &query, &vector, keywords, deadline, timings)
    }
    fn ready(&self) -> bool {
        self.projection.ready(Tier::Hot)
    }
}
/// Automatic delivery holds at most one parked (unverified historical) candidate, labelled,
/// and only when no current fact or lesson matched; this covers exact and partial name
/// anchors and rendered connections, not only the semantic parked fallback. Explicit
/// recall and citation-triggered extraction are unchanged.
/// `held` is the one exact parked anchor set aside before slots were allocated: it is
/// placed first only when nothing current matched, then the output is cut to `limit`.
/// An unconfirmed name-match hint (`possibly_same_as`) is not a current connection.
fn cap_parked(
    db: &rusqlite::Connection,
    output: &mut Vec<Value>,
    held: Option<Value>,
    limit: usize,
) -> Result<()> {
    for row in output.iter_mut() {
        if row["category"] == "entity_context" {
            anchors::drop_parked_connections(db, row)?;
        }
    }
    let current = current_offer(db, output)?;
    if let Some(mut held) = held.filter(|_| !current) {
        anchors::drop_parked_connections(db, &mut held)?;
        output.insert(0, held);
        output.truncate(limit);
    }
    let mut kept = current;
    output.retain_mut(|row| {
        if row["historical"] != true {
            return true;
        }
        if kept {
            return false;
        }
        kept = true;
        let text = row["text"].as_str().unwrap_or("");
        if !text.starts_with("Unverified historical") {
            row["text"] = json!(format!("Unverified historical candidate{}: {text}", source_label(row)));
        }
        true
    });
    Ok(())
}
/// A current offer blocks the parked fallback: a current fact or lesson, a recorded (non-
/// hint) connection, or a current (not parked) raw passage. An unconfirmed name hint does not.
fn current_offer(db: &rusqlite::Connection, output: &[Value]) -> Result<bool> {
    for row in output {
        if row["historical"] != true
            && (records::meaningful(db, row)?
                || row["tier"] == "raw"
                || has_recorded_connection(row))
        {
            return Ok(true);
        }
    }
    Ok(false)
}
fn has_recorded_connection(row: &Value) -> bool {
    anchors::has_recorded_connection(row)
}

// Emission state shared by the legacy rows and, after them, the additive rows: the same
// slot, two-context, category and duplicate-folding budgets.
struct Emitter {
    output: Vec<Value>,
    facts: Vec<Value>,
    emitted_ids: HashSet<String>,
    contexts: usize,
    // Signature -> id of the emitted row its duplicates fold into.
    grouped: BTreeMap<String, String>,
    suggestions: i32,
    media: i32,
    // Pictures from chats, set aside for places that stay empty (`set_aside`).
    pictures: Vec<Value>,
    // Set for the additive phase: rows only fill, never fold into or change an emitted row.
    additive: bool,
    // Recorded-connection targets with matching aliases, resolved once per cut on first need.
    connection_aliases: Option<anchors::ConnectionAliases>,
}
impl Emitter {
    // Exact full-name/alias T1 anchors keep their existing priority and budget.
    fn new(named: Vec<Value>) -> Self {
        Self {
            emitted_ids: named.iter().map(|v| key(v).to_owned()).collect(),
            contexts: named.len(),
            output: named,
            facts: Vec::new(),
            grouped: BTreeMap::new(),
            suggestions: 0,
            media: 0,
            pictures: Vec::new(),
            additive: false,
            connection_aliases: None,
        }
    }
    /// Automatic recall emits one file. A different blob can no longer be emitted or
    /// contribute duplicate evidence.
    fn other_file(&self, automatic: bool, sha256: &str) -> bool {
        automatic
            && self.media != 0
            && !self.output.iter().any(|v| {
                v["category"] == "media_reference" && v["sha256"].as_str().unwrap_or("") == sha256
            })
    }
}
fn contexts(rows: &[Value]) -> usize {
    rows.iter().filter(|r| r["category"] == "entity_context").count()
}
fn cosine(blob: &F32Blob, vector: &[f32; 768]) -> Option<f32> {
    let values = blob.values();
    let dot = values.iter().zip(vector).map(|(a, b)| *a as f64 * *b as f64).sum::<f64>();
    let norm = values.iter().map(|v| (*v as f64).powi(2)).sum::<f64>().sqrt()
        * vector.iter().map(|v| (*v as f64).powi(2)).sum::<f64>().sqrt();
    (norm > 0.).then(|| (dot / norm).clamp(-1., 1.) as f32)
}
// Test-only switch for the differential harness: off = main's selection alone.
#[cfg(test)]
thread_local! {
    static ADDITIVE_OFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
fn additive_enabled() -> bool {
    #[cfg(test)]
    {
        !ADDITIVE_OFF.with(std::cell::Cell::get)
    }
    #[cfg(not(test))]
    {
        true
    }
}
fn source_label(row: &Value) -> String {
    row["source_occurred_at"]
        .as_str()
        .map(|s| format!(" (source {})", &s[..s.len().min(10)]))
        .unwrap_or_default()
}
// A short or referring automatic message that needs its preceding turn to mean anything.
fn follows_up(query: &str, context: &str) -> bool {
    static FOLLOW: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)^(?:and\b|what about\b|how about\b|continue\b|go on\b|а\b|как насчет\b|что насчет\b)|^(?:what|how|why|when|where|which)\b.{0,100}\b(?:it|that|this|those|them|same)\b|^(?:does|do|can|could|would|should|is|are|will)\s+(?:it|that|this|those|they|them)\b|^(?:please )?(?:do|use|apply|repeat) (?:it|that|this|the same)\b").unwrap()
    });
    !context.trim().is_empty() && (query.split_whitespace().count() <= 2 || FOLLOW.is_match(query))
}
/// Runs one phase of a cut under its own earlier time limit, `soft`: SQL and lock waits of this
/// connection stop there. Afterwards the cut's own limit holds again.
fn bounded<T>(
    db: &rusqlite::Connection,
    soft: Instant,
    deadline: Instant,
    phase: impl FnOnce() -> T,
) -> T {
    db.progress_handler(1000, Some(move || Instant::now() >= soft));
    let outer = memento_core::store::wait_deadline(Some(soft));
    let value = phase();
    memento_core::store::wait_deadline(outer);
    db.progress_handler(1000, Some(move || Instant::now() >= deadline));
    value
}
/// J1: EmbeddingGemma tokens of the bounded fallback query (task prefix excluded).
const AUTO_QUERY_TOKENS: usize = 96;
/// Exact names have their own small budget so a miss leaves time for ranking.
const EARLY_NAMES_DEADLINE: Duration = Duration::from_millis(750);
/// The most time the full request gives the first-name probe, and half of what is left of its
/// deadline if that is less.
const FIRST_NAME_BUDGET: Duration = Duration::from_millis(200);
/// Asked before each row of a loop of small reads. Every one of them is too short for the
/// progress handler to stop, however long the disk takes for it.
fn next_read(end: Instant) -> Result<()> {
    #[cfg(test)]
    std::thread::sleep(READ_PAUSE.with(std::cell::Cell::get));
    check(end)
}
/// A bounded phase ran into its own limit: the read-deadline mapping, an interrupt of its SQL
/// by the phase's progress handler, or a lock still held when its wait ended.
fn soft_bound(error: &Error) -> bool {
    match error {
        Error::Unavailable(_) => failure_class(error) == "deadline",
        Error::Storage(error) => matches!(
            error.sqlite_error_code(),
            Some(rusqlite::ErrorCode::OperationInterrupted | rusqlite::ErrorCode::DatabaseBusy)
        ),
        _ => false,
    }
}
/// J1: the most recent context tokens a follow-up keeps as its antecedent.
const ANTECEDENT_TOKENS: usize = 16;
/// J1 adaptive: request time an automatic full-text encode must leave for the bounded
/// fallback encode and both recall cuts. A budget split of the 15-second automatic
/// deadline, not a machine cost: the full encode simply runs until it is reached.
const AUTO_ENCODE_RESERVE: Duration = Duration::from_secs(2);
/// J1: the bounded automatic query, used only when today's text cannot be encoded in time.
/// The message keeps its first quarter and last three quarters of `cap` tokens (the tail
/// usually carries the intent); a follow-up's previous message keeps the budget the
/// message leaves, at least `ANTECEDENT_TOKENS`. A long prompt was shortened before
/// (`long_prompt`); names still read all of it.
fn bounded_automatic_query(
    model: &EmbeddingModel,
    query: &str,
    context: &str,
    cap: usize,
) -> memento_embedding::Result<String> {
    let legacy = automatic_query(query, context);
    let fitted = model.bounded(&legacy, cap / 4, cap - cap / 4)?;
    if fitted == legacy || !follows_up(query, context) {
        return Ok(fitted);
    }
    let budget = cap.saturating_sub(ANTECEDENT_TOKENS).max(1);
    let message = model.bounded(query, budget / 4, budget - budget / 4)?;
    let left = cap.saturating_sub(model.tokens(&message)?).max(ANTECEDENT_TOKENS);
    let antecedent = model.bounded(context.trim(), left / 4, left - left / 4)?;
    Ok(format!("{message}\nRecent conversation:\n{antecedent}"))
}
fn automatic_query(query: &str, context: &str) -> String {
    if follows_up(query, context) {
        format!("{query}\nRecent conversation:\n{}", context.trim())
            .chars()
            .take(4096)
            .collect()
    } else {
        query.into()
    }
}
fn automatic_allowed(db: &rusqlite::Connection, row: &Value) -> Result<bool> {
    if !eligibility::automatic_content(row["text"].as_str().unwrap_or("")) && row["type"] != "media"
    {
        return Ok(false);
    }
    if eligibility::legacy_only(db, key(row), row["version"].as_i64().unwrap_or(1))? {
        return Ok(false);
    }
    if row["type"] == "experience"
        && row["tier"] != "candidate"
        && behavior(db, key(row))?.is_none()
    {
        return Ok(false);
    }
    Ok(true)
}
pub(crate) fn finish(db: &rusqlite::Connection, row: &mut Value, at: DateTime<Utc>) -> Result<()> {
    records::scope(row)?;
    if row["tier"] == "candidate" {
        records::merge(row, records::candidate_details(db, key(row))?);
    } else if row["tier"] != "raw" && row["tier"] != "reference" {
        records::merge(
            row,
            records::details(db, key(row), row["version"].as_i64().unwrap())?,
        );
        row["tier"] = json!("durable");
        row["confirmed"] = json!(true);
    }
    if row["type"] == "media" && row["blob_url"].is_null() {
        if let Some(v) = records::one(
            db,
            "SELECT sha256 FROM media_files WHERE node_id=?",
            [key(row)],
        )? {
            row["blob_url"] = json!(format!("/blobs/{}", v["sha256"].as_str().unwrap()));
        }
    }
    if row["category"].is_null() {
        row["category"] = json!("memory");
    }
    if row["related"].is_null() {
        row["related"] = json!([]);
    }
    ranked(db, row, at)?;
    let table = if row["tier"] == "candidate" {
        "candidates"
    } else {
        "node_versions"
    };
    if row["tier"] != "raw" {
        // `text` is `substr(stored, 1, 240)` (character count). Only summaries of length >= 240
        // can possibly be truncated; shorter ones already carry the complete stored assertion.
        let summary_len = row["text"].as_str().map(|s| s.chars().count());
        if summary_len.is_some_and(|n| n < 240) {
            row["_full_text"] = row["text"].clone();
            row["text_truncated"] = json!(false);
        } else {
            let full = if table == "candidates" {
                let mut stmt = db.prepare_cached("SELECT text FROM candidates WHERE id=?1")?;
                stmt.query_row([key(row)], |r| r.get::<_, String>(0)).optional()?
            } else {
                let mut stmt = db.prepare_cached(
                    "SELECT text FROM node_versions WHERE id=?1 AND version=?2",
                )?;
                stmt.query_row(params![key(row), row["version"].as_i64()], |r| {
                    r.get::<_, String>(0)
                })
                .optional()?
            };
            row["_full_text"] = full.map(Value::String).unwrap_or(Value::Null);
            let truncated = row["_full_text"]
                .as_str()
                .map(|full| full.chars().count() > 240);
            if let Some(truncated) = truncated {
                row["text_truncated"] = json!(truncated);
            }
        }
    }
    Ok(())
}
fn sensitive_type(db: &rusqlite::Connection, kind: &str) -> Result<bool> {
    Ok(records::one(
        db,
        "SELECT 1 FROM memory_types WHERE name=? AND sensitive=1",
        [kind],
    )?
    .is_some())
}
#[cfg(test)]
thread_local! {
    // Test-only: bypass the per-cut hydration memo, and count hydration reads.
    static HYDRATION_MEMO_OFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    // Test-only: the previous row loading, which read every hit (`waiting_rows_tests`).
    static READ_EVERY_HIT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static HYDRATE_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    // Test-only: a disk that takes this long for each raw passage.
    static READ_PAUSE: std::cell::Cell<Duration> = const { std::cell::Cell::new(Duration::ZERO) };
    // Keyword rows whose vector the search index could not give.
    static STORED_VECTORS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
fn hydrate(tx: &ReadTxn<'_>, hit: &SearchHit, historical: bool) -> Result<Option<Value>> {
    #[cfg(test)]
    HYDRATE_CALLS.with(|n| n.set(n.get() + 1));
    match hit.kind.as_str() {
        "node" => records::node(tx.sql(), &hit.target, hit.version),
        "candidate" => records::candidate(tx.sql(), &hit.target),
        "segment" => records::segment(tx.sql(), &hit.target),
        "episode" => {
            let Some(chunk) = records::one(
                tx.sql(),
                "SELECT episode_id,start,end FROM episode_chunks WHERE id=?",
                [&hit.target],
            )?
            else {
                return Ok(None);
            };
            records::episode(
                tx,
                chunk["episode_id"].as_str().unwrap(),
                chunk["start"].as_u64().unwrap() as usize,
                Some(chunk["end"].as_u64().unwrap() as usize),
                Some(&hit.target),
                historical,
                None,
            )
        }
        _ => Ok(None),
    }
}
/// Most bm25-ordered lexical rows one automatic source read examines for eligibility
/// (J3): the existing posting maximum of an ordinary lexical read, so the bound per
/// request is no larger than an ordinary request already reads.
const AUTOMATIC_LEXICAL_SCAN: usize = 100;
/// How long a pass waits for a busy search index before it reads vectors from the database.
const INDEX_WAIT: Duration = Duration::from_millis(100);
/// A keyword match: kind, target and version.
type KeywordRow = (String, String, i64);
/// The eligible hits among keyword rows, in their order, each measured by its current vector.
/// The search index holds vector and eligibility in memory. The database, where they take a
/// disk read or more each, answers only for what the index cannot: an index that has moved on
/// since this cut still has its vectors. Automatic recall delivers nothing under every floor,
/// whatever words it has: such a row is no hit there.
fn measured<'r>(
    tx: &ReadTxn<'_>,
    index: Option<&Projection>,
    rows: impl IntoIterator<Item = &'r KeywordRow>,
    vector: &[f32; 768],
    automatic: bool,
    deadline: Instant,
) -> Result<Vec<SearchHit>> {
    let mut lookup = tx
        .sql()
        .prepare_cached("SELECT seq FROM vector_items WHERE target=? AND kind=? AND version=?")?;
    let (mut found, mut seqs) = (Vec::new(), Vec::new());
    for row in rows {
        if let Some(seq) = lookup.query_row(params![row.1, row.0, row.2], |r| r.get(0)).optional()? {
            found.push(row);
            seqs.push(seq);
        }
    }
    if seqs.is_empty() {
        return Ok(Vec::new());
    }
    #[cfg(test)]
    tests::index_moves(&seqs);
    let indexed = index
        .and_then(|index| index.indexed(tx, &seqs, deadline.min(Instant::now() + INDEX_WAIT)))
        .unwrap_or_default();
    let mut hits = Vec::new();
    for ((kind, target, version), seq) in found.into_iter().zip(seqs) {
        let point = (indexed.points.get(&seq))
            .filter(|p| p.row.kind == *kind && p.row.target == *target && p.row.version == *version);
        let stored = match point {
            Some(_) => None,
            None => stored_vector(tx, kind, target, *version, seq)?,
        };
        let Some(row) = point.map(|p| &p.row).or(stored.as_ref()) else { continue };
        let Some(cosine) = cosine(&row.embedding, vector) else { continue };
        if automatic && f64::from(cosine) < MIN_FLOOR {
            continue;
        }
        let (eligible, memory_type) = match point.filter(|_| indexed.exact) {
            Some(p) => (if automatic { p.automatic } else { p.ordinary }, p.memory_type.clone()),
            None => {
                let flags = eligibility::payload(tx.sql(), row)?;
                let eligible = flags[if automatic { "automatic" } else { "ordinary" }] == true;
                (eligible, flags["type"].as_str().filter(|v| !v.is_empty()).map(str::to_owned))
            }
        };
        if eligible {
            let (target, kind) = (target.clone(), kind.clone());
            hits.push(SearchHit { seq, target, kind, version: *version, cosine, memory_type });
        }
    }
    Ok(hits)
}
fn stored_vector(
    tx: &ReadTxn<'_>,
    kind: &str,
    target: &str,
    version: i64,
    seq: i64,
) -> Result<Option<memento_ann::ProjectionRow>> {
    #[cfg(test)]
    STORED_VECTORS.with(|n| n.set(n.get() + 1));
    let row = tx
        .sql()
        .prepare_cached("SELECT embedding,generation FROM vector_blobs WHERE seq=? AND current=1")?
        .query_row([seq], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    row.map(|(bytes, generation)| {
        Ok(memento_ann::ProjectionRow {
            seq,
            target: target.to_owned(),
            kind: kind.to_owned(),
            version,
            embedding: F32Blob::from_bytes(bytes)?,
            current: true,
            generation,
        })
    })
    .transpose()
}
// Discovery needs only IDs. Reuse the same BM25 boundary as the other FTS
// tables, without joining every hit or making snippets that recall discards.
fn raw_keyword_ids(tx: &ReadTxn<'_>, query: &str, limit: usize) -> Result<Vec<String>> {
    if !(1..=100).contains(&limit)
        || query.trim().is_empty()
        || query.contains('\0')
        || query.chars().count() > 4096
    {
        // Preserve the history endpoint's validation and empty-query order.
        return Ok(tx
            .search_episodes(Some(query), limit, None, None, None)?
            .iter()
            .map(|v| key(v).to_owned())
            .collect());
    }
    let mut statement = tx.sql().prepare_cached(
        "SELECT e.id,1,episodes_fts.rank FROM episodes_fts CROSS JOIN episodes e ON \
         e.seq=episodes_fts.rowid WHERE episodes_fts MATCH ? AND NOT EXISTS(SELECT 1 FROM \
         forgotten_sources f WHERE f.source=e.source AND f.event_id=e.event_id) \
         ORDER BY episodes_fts.rank",
    )?;
    let rows = statement.query([literal(query, false)])?;
    Ok(ranked_fts_rows(rows, limit)?.into_iter().map(|(_, id, _)| id).collect())
}

// Equal scores can straddle any fixed window. Consume the entire boundary
// tie in ID order, retaining at most limit eligible rows.
fn keep_ranked(
    kept: &mut Vec<(f64, String, i64)>,
    limit: usize,
    rank: f64,
    row: &rusqlite::Row<'_>,
) -> Result<f64> {
    let id = row.get::<_, String>(0)?;
    let pos = kept.partition_point(|(r, k, _)| *r < rank || (*r == rank && k <= &id));
    if pos < limit {
        kept.insert(pos, (rank, id, row.get(1)?));
        kept.truncate(limit);
    }
    Ok(kept.get(limit - 1).map_or(f64::INFINITY, |x| x.0))
}

fn ranked_fts_rows(mut rows: rusqlite::Rows<'_>, limit: usize) -> Result<Vec<(f64, String, i64)>> {
    let mut kept = Vec::new();
    let mut cutoff = f64::INFINITY;
    while let Some(row) = rows.next()? {
        let rank = row.get::<_, f64>(2)?;
        if rank > cutoff {
            break;
        }
        cutoff = keep_ranked(&mut kept, limit, rank, row)?;
    }
    Ok(kept)
}

fn keyword_ids(
    tx: &ReadTxn<'_>,
    query: &str,
    limit: usize,
    scope: Option<&str>,
    allowed: Option<&str>,
) -> Result<Vec<(String, String, i64)>> {
    keyword_rows(tx, query, limit, scope, allowed, None)
}
thread_local! {
    // FTS keyword SQL time on this request thread since the last `take_keyword_sql`.
    static KEYWORD_SQL: std::cell::Cell<Duration> = const { std::cell::Cell::new(Duration::ZERO) };
}
fn take_keyword_sql() -> Duration {
    KEYWORD_SQL.with(|t| t.replace(Duration::ZERO))
}
/// The keyword search of one request, read inside its cut or ahead of it.
struct KeywordRows {
    /// Any-word rows by bm25; past the first `k` per kind they only feed the additive phase.
    or_rows: Vec<(String, String, i64)>,
    /// All-word rows, `None` when that is the same search.
    and_rows: Option<Vec<(String, String, i64)>>,
    took: Duration,
}
impl KeywordRows {
    fn read(
        tx: &ReadTxn<'_>,
        request: &RecallRequest,
        limit: usize,
        allowed: Option<&str>,
        deadline: Instant,
    ) -> Result<Self> {
        let scope = request.scope.as_deref();
        let k = (limit * 4).min(100);
        let and_query = literal(request.keywords(), false);
        let or_query = literal(request.keywords(), true);
        // For automatic recall with additive enabled, fetch up to AUTOMATIC_LEXICAL_SCAN (100)
        // once so J3's `discover_beyond` reuses the exact same OR FTS scan without re-running it.
        let or_limit = if request.automatic && additive_enabled() {
            AUTOMATIC_LEXICAL_SCAN.max(k)
        } else {
            k
        };
        let until = request.automatic.then_some(deadline);
        let or_rows = keyword_rows(tx, &or_query, or_limit, scope, allowed, until)?;
        let and_rows = (and_query != or_query)
            .then(|| keyword_ids(tx, &and_query, k, scope, allowed))
            .transpose()?;
        Ok(Self { or_rows, and_rows, took: Duration::ZERO })
    }
    /// Reads ahead in its own snapshot while the query is encoded, for the plain automatic
    /// request. The rows are only names of what to look at: the cut reads each one's current
    /// version, visibility and decisions live, so a row changed in between is dropped there.
    /// `None` leaves the search to the cut.
    fn ahead(store: &Store, request: &RecallRequest, deadline: Instant) -> Option<Self> {
        let limit = request.limit.min(6);
        take_keyword_sql();
        let rows = store.read_until(deadline, |tx| Self::read(tx, request, limit, None, deadline));
        let took = take_keyword_sql();
        rows.ok().map(|rows| Self { took, ..rows })
    }
}
fn keyword_rows(
    tx: &ReadTxn<'_>,
    query: &str,
    limit: usize,
    scope: Option<&str>,
    allowed: Option<&str>,
    automatic_or: Option<Instant>,
) -> Result<Vec<(String, String, i64)>> {
    if limit == 0 || query.is_empty() {
        return Ok(Vec::new());
    }
    let at = Instant::now();
    let union = automatic_or.and_then(|until| union::phrases(query).map(|parts| (parts, until)));
    let within = |column: &str| {
        allowed.map(|_| format!(" AND {column} IN (SELECT value FROM json_each(?3))"))
            .unwrap_or_default()
    };
    // FTS5 supplies the default bm25 order. Keep it outermost so SQLite
    // checks live eligibility only until the last admitted rank changes.
    // Sorting by both rank and ID in SQL forces all matches through the joins.
    let mut out = Vec::new();
    let mut collect = |kind: &str, columns: &str, joins: &str, filters: String| -> Result<()> {
        let table = format!("{kind}_fts");
        let ranked = match &union {
            Some((phrases, until)) => union::ranked(tx.sql(), &table, phrases, *until)?,
            None => None,
        };
        let sql = if ranked.is_some() {
            format!("SELECT {columns} FROM {table} {joins} WHERE {table}.rowid=?1 AND {filters}")
        } else {
            format!("SELECT {columns},{table}.rank FROM {table} {joins} WHERE {table} MATCH ?1 AND {filters} ORDER BY {table}.rank")
        };
        let mut statement = tx.sql().prepare_cached(&sql)?;
        let kept = if let Some(ranked) = ranked {
            let mut kept = Vec::new();
            let mut cutoff = f64::INFINITY;
            for (rowid, rank) in ranked {
                if rank > cutoff {
                    break;
                }
                let mut rows = match allowed {
                    Some(ids) => statement.query(params![rowid, scope, ids])?,
                    None => statement.query(params![rowid, scope])?,
                };
                if let Some(row) = rows.next()? {
                    cutoff = keep_ranked(&mut kept, limit, rank, row)?;
                }
            }
            kept
        } else {
            let rows = match allowed {
                Some(ids) => statement.query(params![query, scope, ids])?,
                None => statement.query(params![query, scope])?,
            };
            ranked_fts_rows(rows, limit)?
        };
        out.extend(kept.into_iter().map(|(_, id, version)| (kind.to_owned(), id, version)));
        Ok(())
    };
    let result = (|| {
        collect(
            "node",
            "n.id,n.version",
            "CROSS JOIN node_versions n ON n.id=node_fts.id AND n.version=node_fts.version",
            format!(
                "n.state IS 'active' AND n.version=(SELECT max(x.version) FROM node_versions x WHERE \
                x.id=n.id) AND NOT EXISTS(SELECT 1 FROM forgotten_targets f WHERE f.target=n.id) \
                AND {} AND (?2 IS NULL OR EXISTS(SELECT 1 FROM json_each(n.scope) WHERE value=?2)){}",
                visible_sql("n.id"), within("n.id")
            ),
        )?;
        collect(
            "candidate",
            "c.id,1",
            "CROSS JOIN candidates c ON c.id=candidate_fts.id",
            format!(
                "{ACTIVE_CANDIDATE} AND (?2 IS NULL OR EXISTS(SELECT 1 FROM json_each(c.scope) \
                WHERE value=?2)){}",
                within("c.id")
            ),
        )?;
        collect(
            "segment",
            "s.id,n.version",
            "CROSS JOIN segments s ON s.id=segment_fts.id CROSS JOIN media_files f ON \
            f.node_id=s.node_id CROSS JOIN node_versions n ON n.id=s.node_id",
            format!(
                "n.state IS 'active' AND n.version=(SELECT max(x.version) FROM node_versions x WHERE \
                x.id=n.id) AND NOT EXISTS(SELECT 1 FROM forgotten_targets f WHERE f.target=n.id) \
                AND {} AND (?2 IS NULL OR EXISTS(SELECT 1 FROM json_each(n.scope) WHERE value=?2)){}",
                visible_sql("n.id"), within("n.id")
            ),
        )
    })();
    KEYWORD_SQL.with(|t| t.set(t.get() + at.elapsed()));
    result?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use memento_core::{ModelSignature, VectorKind, VectorWrite};
    use memento_domain::Graph;
    use std::sync::atomic::AtomicBool;
    include!("raw_pool_tests.rs");
    include!("text_routing_tests.rs");
    include!("retrieval_snapshot_tests.rs");
    include!("revision_tests.rs");
    include!("period_tests.rs");
    include!("full_text_tests.rs");
    include!("explain_tests.rs");
    include!("recall_timing_tests.rs");
    include!("score_memo_tests.rs");
    include!("goal_fixture_tests.rs");
    include!("lexical_eligibility_tests.rs");
    include!("fix_pass_tests.rs");
    include!("differential_cases.rs");
    include!("fix_pass2_tests.rs");
    include!("j1_deadline_tests.rs");
    include!("replica_tests.rs");
    include!("review_b_tests.rs");
    include!("connected_recall_tests.rs");
    include!("first_name_recall_tests.rs");
    include!("recall_scale_tests.rs");
    include!("waiting_rows_tests.rs");
    include!("noise_tests.rs");
    include!("archive_part_tests.rs");
    include!("long_prompt_tests.rs");
    struct Fixture {
        _dir: tempfile::TempDir,
        store: Arc<Store>,
        graph: Graph,
        projection: Arc<Projection>,
        seq: i64,
    }
    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::open(dir.path().join("data")).unwrap();
            let graph = Graph::new(store.clone());
            let projection = Projection::open(store.clone(), ModelSignature::pinned()).unwrap();
            Self {
                _dir: dir,
                store,
                graph,
                projection,
                seq: 0,
            }
        }
        fn add(
            &mut self,
            text: &str,
            kind: &str,
            date: &str,
            importance: f64,
            cosine: f32,
            scope: &str,
        ) -> String {
            let mut vector = [0f32; 768];
            vector[0] = cosine;
            vector[1] = (1. - cosine * cosine).sqrt();
            self.add_vector(text, kind, date, importance, &vector, scope)
        }
        // `add` with an explicit (e.g. real-encoder) vector.
        fn add_vector(
            &mut self,
            text: &str,
            kind: &str,
            date: &str,
            importance: f64,
            vector: &[f32; 768],
            scope: &str,
        ) -> String {
            self.seq += 1;
            let event = format!("s{}", self.seq);
            let episode = self
                .store
                .capture(
                    serde_json::from_value(json!({
                        "source":"synthetic",
                        "event_id":event,
                        "conversation_id":event,
                        "kind":"user",
                        "text":text,
                        "occurred_at":date,
                        "metadata":{}
                    }))
                    .unwrap(),
                )
                .unwrap();
            let node = self
                .graph
                .remember(
                    serde_json::from_value(json!({
                        "command_id":event,
                        "actor":"owner",
                        "why":"Exact synthetic evidence",
                        "type":kind,
                        "text":text,
                        "scope":[scope],
                        "evidence":[{"episode_id":episode.id,"quote":text}]
                    }))
                    .unwrap(),
                )
                .unwrap();
            let id = key(&node).to_owned();
            let seq = self.seq;
            self.store
                .write(|tx| {
                    tx.sql().execute("INSERT INTO node_stats(node_id,importance) VALUES(?,?) ON CONFLICT(node_id) DO UPDATE SET \
                        importance=excluded.importance", params![id, importance])?;
                    tx.put_vector(&VectorWrite {
                        seq,
                        target: id.clone(),
                        kind: VectorKind::Node,
                        version: 1,
                        embedding: F32Blob::from_values(vector)?,
                        current: true,
                        tier: Tier::Hot,
                    })?;
                    Ok(())
                })
                .unwrap();
            id
        }
        fn connect(&self, a: &str, b: &str) {
            let id = format!("edge-{a}-{b}");
            let text = "Recorded source directly connects the two fixture records";
            let source = self
                .store
                .capture(
                    serde_json::from_value(json!({
                        "source":"synthetic",
                        "event_id":id,
                        "conversation_id":"edges",
                        "kind":"user",
                        "text":text,
                        "metadata":{}
                    }))
                    .unwrap(),
                )
                .unwrap();
            self.graph
                .link(
                    serde_json::from_value(json!({
                        "command_id":id,
                        "actor":"owner",
                        "why":"Exact recorded fixture connection",
                        "a":a,
                        "b":b,
                        "rel":"related_to",
                        "evidence":[{"episode_id":source.id,"quote":text}]
                    }))
                    .unwrap(),
                )
                .unwrap();
        }
        fn recall(
            &self,
            query: &str,
            limit: usize,
            automatic: bool,
            scope: Option<&str>,
        ) -> Vec<Value> {
            self.projection
                .rebuild(Tier::Hot, &AtomicBool::new(false))
                .unwrap();
            let mut vector = [0f32; 768];
            vector[0] = 1.;
            let r = RecallRequest {
                query: query.into(),
                limit,
                automatic,
                scope: scope.map(str::to_owned),
                ..Default::default()
            };
            self.projection
                .snapshot_until(
                    true,
                    false,
                    Instant::now() + std::time::Duration::from_secs(5),
                    |tx, view| {
                        Retrieval::current(
                            tx,
                            view,
                            &r,
                            &vector,
                            false,
                            Instant::now() + std::time::Duration::from_secs(5),
                        )
                    },
                )
                .unwrap()
                .0
        }
    }
    #[test]
    fn relevance_first_keeps_public_scores_and_uses_age_only_after_measured_relevance() {
        let mut f = Fixture::new();
        let strong = f.add(
            "Longstanding precise contextual assertion",
            "knowledge",
            "2020-01-01T00:00:00Z",
            0.1,
            0.9,
            "personal",
        );
        let lexical = f.add(
            "Quartz routine describes a broader association",
            "knowledge",
            "2026-10-26T00:00:00Z",
            1.,
            0.72,
            "personal",
        );
        for automatic in [false, true] {
            let rows = f.recall("quartz", 2, automatic, Some("personal"));
            assert_eq!(rows[0]["id"], strong);
            assert_eq!(rows[1]["id"], lexical);
            assert_eq!(rows[1]["match"], "hybrid");
            assert!((number(&rows[0], "score", 0.) - 0.9).abs() < 1e-6);
            assert!((number(&rows[1], "score", 0.) - 0.97).abs() < 1e-6);
            assert!((number(&rows[1], "cosine", 0.) - 0.72).abs() < 1e-6);
            assert!(number(&rows[0], "decay", 1.) < number(&rows[1], "decay", 1.));
        }
    }
    #[test]
    fn ranked_keywords_keep_the_full_boundary_tie_and_filter_before_limit() {
        let f = Fixture::new();
        f.store.write(|tx| {
            tx.sql().execute_batch(r#"
                WITH RECURSIVE k(i) AS (VALUES(400) UNION ALL SELECT i-1 FROM k WHERE i>1)
                INSERT INTO node_versions
                SELECT printf('row%03d',i),1,'fixture','knowledge',
                    CASE WHEN i=399 THEN 'brass brass' ELSE 'brass hinge' END,
                    CASE WHEN i=1 THEN 'retired' ELSE 'active' END,NULL,NULL,NULL,0,
                    CASE WHEN i%2=0 THEN '["personal"]' ELSE '["professional"]' END FROM k;
                INSERT INTO forgotten_targets VALUES('row002','fixture','node');
            "#)?;
            Ok(())
        }).unwrap();
        f.store.read(|tx| {
            let ids = |scope: Option<&str>, allowed: Option<&str>| -> Result<Vec<String>> {
                Ok(keyword_rows(tx, "brass", 2, scope, allowed, None)?
                    .into_iter().map(|(_, id, _)| id).collect())
            };
            assert_eq!(ids(None, None)?, ["row399", "row003"]);
            assert_eq!(ids(Some("personal"), None)?, ["row004", "row006"]);
            assert_eq!(ids(None, Some(r#"["row002","row042","row045"]"#))?, ["row042", "row045"]);
            Ok(())
        }).unwrap();
    }
    #[test]
    fn explicit_names_only_shortcut_when_they_fill_the_requested_slots() {
        let mut f = Fixture::new();
        f.add("Relay Studio", "project", "2020-01-01T00:00:00Z", 0.1, 0.2, "personal");
        f.add("The relay uses brass hinges", "knowledge", "2026-10-26T00:00:00Z", 1., 0.99, "personal");
        f.projection.rebuild(Tier::Hot, &AtomicBool::new(false)).unwrap();
        let mut request = RecallRequest {
            query: "Relay Studio".into(), limit: 1, effort: "normal".into(), explain: true,
            ..Default::default()
        };
        let run = |r: &RecallRequest| {
            Retrieval::explicit_names(&f.projection, r, Instant::now() + Duration::from_secs(5),
                                      &RecallTimings::default()).unwrap()
        };
        let reference = TimedRecall(f.projection.clone()).recall(
            &request, Instant::now() + Duration::from_secs(5),
        ).unwrap();
        assert_eq!(reference[0]["match"], "entity_name");
        assert_eq!(run(&request).unwrap(), reference);
        od2_lag(&f);
        let timings = RecallTimings::default();
        let named = Retrieval::explicit_names(&f.projection, &request, Instant::now() + SECOND, &timings).unwrap();
        assert_eq!(named.unwrap(), reference);
        assert_eq!((timings.status(), timings.incomplete_class()), ("index_behind", Some("index_lag")));
        request.scope = Some("professional".into());
        assert!(run(&request).is_none());
        request.scope = None;
        request.limit = 2;
        assert!(run(&request).is_none());
        request.limit = 1;
        request.automatic = true;
        assert!(run(&request).is_none());
        request.automatic = false;
        request.effort = "deep".into();
        assert!(run(&request).is_none());
    }
    #[test]
    fn relevance_first_preserves_exact_anchor_priority_over_stronger_semantic_rows() {
        let mut f = Fixture::new();
        let person = f.add(
            "Alex Frame",
            "person",
            "2020-01-01T00:00:00Z",
            0.1,
            0.2,
            "personal",
        );
        f.add(
            "A different strongly related semantic assertion",
            "knowledge",
            "2026-10-26T00:00:00Z",
            1.,
            0.99,
            "personal",
        );
        for automatic in [false, true] {
            let rows = f.recall("Tell me about Alex Frame", 1, automatic, Some("personal"));
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["id"], person);
            assert_eq!(rows[0]["category"], "entity_context");
        }
    }
    #[test]
    fn stronger_query_relevance_beats_fresh_importance_and_opposed_feedback_in_normal_and_automatic()
     {
        for reversed in [false, true] {
            let mut f = Fixture::new();
            let (old, new) = if reversed {
                ("2026-10-26T00:00:00Z", "2020-01-01T00:00:00Z")
            } else {
                ("2020-01-01T00:00:00Z", "2026-10-26T00:00:00Z")
            };
            let strong = f.add(
                "Durable source fact has precise applicability",
                "knowledge",
                old,
                0.1,
                0.95,
                "personal",
            );
            let weak = f.add(
                "A broadly associated semantic hub fact",
                "knowledge",
                new,
                1.,
                0.75,
                "personal",
            );
            f.store
                .write(|tx| {
                    for (id, cited) in [(&strong, 0), (&weak, 10)] {
                        tx.sql().execute(
                            "INSERT INTO query_feedback VALUES(?,?,10,?)",
                            params![importance::query_key("unseen retrieval request"), id, cited],
                        )?;
                    }
                    Ok(())
                })
                .unwrap();
            for automatic in [false, true] {
                let result = f.recall("unseen retrieval request", 1, automatic, Some("personal"));
                assert_eq!(result[0]["id"], strong);
                assert!((number(&result[0], "score", 0.) - 0.95).abs() < 1e-6);
                assert_eq!(
                    result[0]["source_occurred_at"],
                    if reversed {
                        "2026-10-26T00:00:00+00:00"
                    } else {
                        "2020-01-01T00:00:00+00:00"
                    }
                );
            }
        }
    }
    #[test]
    fn exact_relevance_ties_use_age_then_importance_and_preserve_citation_metadata() {
        let mut f = Fixture::new();
        let old = f.add(
            "Earlier comparable assertion source",
            "knowledge",
            "2020-01-01T00:00:00Z",
            1.,
            0.8,
            "personal",
        );
        let recent = f.add(
            "Recent comparable assertion source",
            "knowledge",
            "2026-10-25T00:00:00Z",
            0.1,
            0.8,
            "personal",
        );
        assert_eq!(
            f.recall("unseen request", 1, false, Some("personal"))[0]["id"],
            recent
        );
        f.store
            .write(|tx| {
                tx.sql().execute("UPDATE node_stats SET last_cited_at='2026-10-26T00:00:00+00:00' WHERE node_id IN (?,?)", params![old, recent])?;
                Ok(())
            })
            .unwrap();
        let row = f.recall("unseen request", 1, false, Some("personal"));
        assert_eq!(row[0]["id"], old);
        assert_eq!(row[0]["ranking_anchor"], "2026-10-26T00:00:00+00:00");
        assert_eq!(row[0]["source_occurred_at"], "2020-01-01T00:00:00+00:00");
        assert_eq!(row[0]["evidence"].as_array().unwrap().len(), 1);
    }
    #[test]
    fn or_discovery_is_semantically_admitted_and_does_not_anchor_partial_names() {
        let mut f = Fixture::new();
        let will = f.add(
            "Will Smith",
            "person",
            "2026-10-25T00:00:00Z",
            1.,
            0.2,
            "personal",
        );
        let weather = f.add(
            "Tomorrow heavy rain is forecast for the garden",
            "knowledge",
            "2020-01-01T00:00:00Z",
            0.1,
            0.8,
            "personal",
        );
        for automatic in [false, true] {
            let rows = f.recall("Will it rain tomorrow", 3, automatic, Some("personal"));
            assert!(rows.iter().any(|r| r["id"] == weather));
            assert!(rows.iter().all(|r| r["id"] != will));
        }
        let mark = f.add(
            "Mark Petrov",
            "person",
            "2026-10-25T00:00:00Z",
            1.,
            0.2,
            "personal",
        );
        assert!(
            f.recall("Mark checklist done", 3, false, Some("personal"))
                .iter()
                .all(|r| r["id"] != mark)
        );
    }
    #[test]
    fn exact_same_names_remain_separate_and_scope_filtered() {
        let mut f = Fixture::new();
        let one = f.add(
            "Leonid Demchenko",
            "person",
            "2026-10-25T00:00:00Z",
            0.5,
            0.8,
            "personal",
        );
        let two = f.add(
            "Leonid Demchenko",
            "person",
            "2026-10-25T00:00:00Z",
            0.5,
            0.8,
            "personal",
        );
        let secret = f.add(
            "Leonid Demchenko",
            "person",
            "2026-10-25T00:00:00Z",
            1.,
            0.9,
            "professional",
        );
        let rows = f.recall("Who is Leonid Demchenko?", 2, true, Some("personal"));
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().any(|r| r["id"] == one));
        assert!(rows.iter().any(|r| r["id"] == two));
        assert!(
            rows.iter()
                .all(|r| r["id"] != secret && r["same_name_count"] == 2)
        );
    }
    #[test]
    fn admitted_fact_lifts_only_recorded_scope_eligible_entity_connections() {
        let mut f = Fixture::new();
        let person = f.add(
            "Nadia Orlov",
            "person",
            "2020-01-01T00:00:00Z",
            0.1,
            0.2,
            "personal",
        );
        let fact = f.add(
            "The logistics pickup is scheduled tomorrow",
            "knowledge",
            "2020-01-01T00:00:00Z",
            0.1,
            0.9,
            "personal",
        );
        let text = "Nadia coordinates the pickup";
        let episode = f
            .store
            .capture(
                serde_json::from_value(json!({
                    "source":"synthetic",
                    "event_id":"edge",
                    "conversation_id":"edge",
                    "kind":"user",
                    "text":text,
                    "metadata":{}
                }))
                .unwrap(),
            )
            .unwrap();
        f.graph
            .link(
                serde_json::from_value(json!({
                    "command_id":"edge",
                    "actor":"owner",
                    "why":"Recorded exact relation",
                    "a":fact,
                    "b":person,
                    "rel":"related_to",
                    "evidence":[{"episode_id":episode.id,"quote":text}]
                }))
                .unwrap(),
            )
            .unwrap();
        let rows = f.recall("unseen pickup request", 2, true, Some("personal"));
        assert_eq!(rows[0]["id"], fact);
        assert!(rows.iter().all(|r| r["category"] != "entity_context"));
        assert_eq!(rows[0]["related"], json!([]));
        let text = rows[0]["text"].as_str().unwrap();
        assert!(text.starts_with("Source 2020-01-01: "));
        assert!(text.contains("Connected: Nadia Orlov [person; related_to out; edge "));
        let normal = f.recall("Who manages logistics?", 2, false, Some("personal"));
        assert_eq!(normal[0]["id"], fact);
        assert!(normal.iter().all(|r| r["category"] != "entity_context"));
        assert!(
            normal[0]["related"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["id"] == person)
        );
        let named = f.recall("Does Nadia handle pickup?", 3, true, Some("personal"));
        assert_eq!(named[0]["id"], fact);
        assert_eq!(named[1]["id"], person);
        assert_eq!(named[1]["match"], "recorded_connection");
        assert_eq!(named[1]["basis_memory_id"], fact);
    }
    #[test]
    fn t2_context_never_preempts_stronger_edgeless_fact_or_its_own_basis() {
        let mut f = Fixture::new();
        let strong = f.add(
            "Stored oxygen procedure remains specifically applicable",
            "knowledge",
            "2020-01-01T00:00:00Z",
            0.1,
            0.95,
            "personal",
        );
        let weak = f.add(
            "Native helper has some broadly related steps",
            "knowledge",
            "2026-10-25T00:00:00Z",
            1.0,
            0.67,
            "personal",
        );
        let tool = f.add(
            "Pi command tool",
            "tool",
            "2026-10-25T00:00:00Z",
            1.0,
            0.2,
            "personal",
        );
        let quote = "Pi is related to this helper";
        let source = f
            .store
            .capture(
                serde_json::from_value(json!({
                    "source":"synthetic",
                    "event_id":"weak-edge",
                    "conversation_id":"thread",
                    "kind":"user",
                    "text":quote,
                    "metadata":{}
                }))
                .unwrap(),
            )
            .unwrap();
        f.graph
            .link(
                serde_json::from_value(json!({
                    "command_id":"weak-edge",
                    "actor":"owner",
                    "why":"Exact synthetic connection",
                    "a":weak,
                    "b":tool,
                    "rel":"related_to",
                    "evidence":[{"episode_id":source.id,"quote":quote}]
                }))
                .unwrap(),
            )
            .unwrap();
        for automatic in [false, true] {
            let rows = f.recall(
                "unseen Pi retention request",
                1,
                automatic,
                Some("personal"),
            );
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["id"], strong);
            assert!((number(&rows[0], "score", 0.) - 0.95).abs() < 1e-6);
        }
        let rows = f.recall("unseen Pi retention request", 2, true, Some("personal"));
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["id"], strong);
        assert_eq!(rows[1]["id"], weak);
        let rows = f.recall("unseen Pi retention request", 3, true, Some("personal"));
        assert_eq!(rows[0]["id"], strong);
        assert_eq!(rows[1]["id"], weak);
        assert_eq!(rows[2]["id"], tool);
        assert_eq!(rows[2]["basis_memory_id"], weak);
        assert!(
            rows[1]["text"]
                .as_str()
                .unwrap()
                .contains("Pi command tool [tool; related_to out; edge ")
        );
    }
    #[test]
    fn t2_named_ambiguity_keeps_separate_scopes_and_unnamed_roles_never_anchor() {
        let mut f = Fixture::new();
        let personal = f.add(
            "Leonid Mironov",
            "person",
            "2020-01-01T00:00:00Z",
            0.5,
            0.2,
            "personal",
        );
        let professional = f.add(
            "Leonid Sokolov",
            "person",
            "2020-01-01T00:00:00Z",
            0.5,
            0.2,
            "professional",
        );
        let other = f.add(
            "Margarita Orlov",
            "person",
            "2020-01-01T00:00:00Z",
            0.5,
            0.2,
            "personal",
        );
        let mark = f.add(
            "Mark Petrov",
            "person",
            "2020-01-01T00:00:00Z",
            0.5,
            0.2,
            "professional",
        );
        let family = f.add(
            "Family members arranged tomorrow's pickup",
            "knowledge",
            "2020-01-01T00:00:00Z",
            0.5,
            0.90,
            "personal",
        );
        let logistics = f.add(
            "Warehouse schedule includes the evening delivery",
            "knowledge",
            "2020-01-01T00:00:00Z",
            0.5,
            0.91,
            "professional",
        );
        f.connect(&family, &personal);
        f.connect(&family, &other);
        f.connect(&logistics, &professional);
        for automatic in [false, true] {
            let rows = f.recall("Which Leonid should reply?", 6, automatic, None);
            let named = rows
                .iter()
                .filter(|r| r["category"] == "entity_context")
                .collect::<Vec<_>>();
            assert_eq!(named.len(), 2);
            assert!(named.iter().any(|r| r["id"] == personal));
            assert!(named.iter().any(|r| r["id"] == professional));
            assert!(named.iter().all(|r| r["id"] != other && r["id"] != mark));
            for anchor in named {
                let fact = rows
                    .iter()
                    .position(|r| r["id"] == anchor["basis_memory_id"])
                    .unwrap();
                let entity = rows.iter().position(|r| r["id"] == anchor["id"]).unwrap();
                assert!(fact < entity);
            }
            let scoped = f.recall("Which Leonid should reply?", 6, automatic, Some("personal"));
            assert!(
                scoped
                    .iter()
                    .any(|r| r["id"] == personal && r["category"] == "entity_context")
            );
            assert!(
                scoped
                    .iter()
                    .all(|r| r["id"] != professional && r["id"] != logistics)
            );
            for query in ["Mark checklist done", "Who manages logistics?"] {
                let rows = f.recall(query, 6, automatic, None);
                assert!(rows.iter().any(|r| r["id"] == logistics));
                assert!(rows.iter().all(|r| r["category"] != "entity_context"));
                let fact = rows.iter().find(|r| r["id"] == logistics).unwrap();
                if automatic {
                    assert_eq!(fact["related"], json!([]));
                    assert!(
                        fact["text"]
                            .as_str()
                            .unwrap()
                            .contains("Leonid Sokolov [person; related_to out; edge ")
                    );
                } else {
                    assert!(
                        fact["related"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|r| r["id"] == professional)
                    );
                }
            }
        }
    }
    #[test]
    fn t3_real_unlinked_bio_shape_keeps_bio_then_canonical_and_recorded_scoped_edges() {
        let mut f = Fixture::new();
        let entity = f.add(
            "Leonid North",
            "person",
            "2020-01-01T00:00:00Z",
            0.5,
            0.7948922,
            "personal",
        );
        let bio = f.add(
            "Leonid is the family member with a long retained biography",
            "knowledge",
            "2020-01-01T00:00:00Z",
            0.5,
            0.77928543,
            "personal",
        );
        let relative = f.add(
            "Family Relative",
            "person",
            "2020-01-01T00:00:00Z",
            0.5,
            0.2,
            "personal",
        );
        let coworker = f.add(
            "Professional Colleague",
            "person",
            "2020-01-01T00:00:00Z",
            0.5,
            0.2,
            "professional",
        );
        f.connect(&entity, &relative);
        f.connect(&entity, &coworker);
        for i in 0..6 {
            f.add(
                &format!("Other retained family detail number {i}"),
                "knowledge",
                "2020-01-01T00:00:00Z",
                0.5,
                0.69,
                "personal",
            );
        }
        for automatic in [true, false] {
            let rows = f.recall("Who is Leonid?", 6, automatic, Some("personal"));
            assert_eq!(rows[0]["id"], bio);
            assert_eq!(rows[1]["id"], entity);
            assert_eq!(rows[1]["match"], "partial_entity_name");
            assert!(rows[1].get("basis_memory_id").is_none());
            let edges = rows[1]["connections"].as_array().unwrap();
            assert_eq!(edges.len(), 1);
            assert_eq!(edges[0]["id"], relative);
            assert!(edges.iter().all(|e| e["id"] != bio && e["id"] != coworker));
            assert!(rows.len() <= 6);
        }
    }
    #[test]
    fn t3_partial_names_below_the_vector_floor_skip_rarity_reads() {
        let mut f = Fixture::new();
        f.add(
            "Juniper Vale",
            "person",
            "2026-01-01T00:00:00Z",
            0.5,
            0.1,
            "personal",
        );
        let mut vector = [0.; 768];
        vector[0] = 1.;
        let query = "Juniper";
        let request = RecallRequest {
            query: query.into(),
            ..Default::default()
        };
        let timings = RecallTimings::default();
        timings.absorb_notes(true);
        let mut output = Vec::new();
        f.store
            .read(|tx| {
                anchors::add_partials(
                    tx.sql(), query, &vector, None, TEXT_FLOOR, &[],
                    &mut output, 6, &mut anchors::NamePopulation::default(), false,
                )
            })
            .unwrap();
        timings.absorb_notes(false);
        let value = timings.json(&request, Duration::ZERO);
        assert!(output.is_empty());
        assert_ne!(value["stages_us"]["partial_vectors"], 0);
        assert_eq!(value["stages_us"]["partial_df"], 0);
        assert_eq!(value["stages_us"]["partial_population"], 0);
    }
    #[test]
    fn t3_gloss_and_full_name_terms_never_turn_unnamed_roles_into_partial_names() {
        let mut f = Fixture::new();
        let person = f.add(
            "Leonid North — manages logistics",
            "person",
            "2020-01-01T00:00:00Z",
            0.5,
            0.85,
            "personal",
        );
        let fact = f.add(
            "A manager handles logistics and all evening deliveries",
            "knowledge",
            "2020-01-01T00:00:00Z",
            0.5,
            0.9,
            "personal",
        );
        for q in ["Who manages logistics?", "Who handles evening deliveries?"] {
            let rows = f.recall(q, 6, true, Some("personal"));
            assert_eq!(rows[0]["id"], fact);
            assert!(rows.iter().all(|r| r["id"] != person));
        }
        let rows = f.recall("Who is Leonid?", 6, true, Some("personal"));
        assert!(rows.iter().all(|r| r["id"] != person)); // entity lacks corroboration and loses cosine dominance
        f.connect(&fact, &person);
        let rows = f.recall("Who manages logistics?", 6, true, Some("personal"));
        assert!(rows.iter().all(|r| r["category"] != "entity_context"));
        assert!(
            rows[0]["text"]
                .as_str()
                .unwrap()
                .contains("Connected: Leonid North")
        );
    }
    #[test]
    fn t3_two_alex_entries_stay_separate_and_strong_edgeless_fact_keeps_limit_one() {
        let mut f = Fixture::new();
        let one = f.add(
            "Alex North",
            "person",
            "2020-01-01T00:00:00Z",
            0.5,
            0.82,
            "personal",
        );
        let two = f.add(
            "Alex South",
            "person",
            "2020-01-01T00:00:00Z",
            0.5,
            0.81,
            "personal",
        );
        let fact = f.add(
            "Alex is mentioned in a retained family source",
            "knowledge",
            "2020-01-01T00:00:00Z",
            0.5,
            0.90,
            "personal",
        );
        let rows = f.recall("Which Alex should reply?", 6, true, Some("personal"));
        assert_eq!(rows[0]["id"], fact);
        assert_eq!(rows[1]["id"], one);
        assert_eq!(rows[2]["id"], two);
        assert!(
            rows[1..3]
                .iter()
                .all(|r| r["connections"] == json!([]) && r.get("basis_memory_id").is_none())
        );
        let strong = f.add(
            "Alex has a precise oxygen procedure applicable to this request",
            "knowledge",
            "2020-01-01T00:00:00Z",
            0.1,
            0.95,
            "personal",
        );
        for automatic in [false, true] {
            assert_eq!(
                f.recall("Which Alex should reply?", 1, automatic, Some("personal"))[0]["id"],
                strong
            );
        }
    }
    #[test]
    fn t3_mixed_query_needs_corroboration_and_pure_name_keeps_normal_floor() {
        let mut f = Fixture::new();
        let strong = f.add(
            "Nadia North",
            "person",
            "2020-01-01T00:00:00Z",
            0.5,
            0.8,
            "personal",
        );
        let weak = f.add(
            "Nadia South",
            "person",
            "2020-01-01T00:00:00Z",
            1.,
            0.684,
            "personal",
        );
        let zero = f.add(
            "Someone Else",
            "person",
            "2020-01-01T00:00:00Z",
            1.,
            0.99,
            "personal",
        );
        let fact = f.add(
            "An unrelated retained statement about ordinary work",
            "knowledge",
            "2020-01-01T00:00:00Z",
            0.5,
            0.75,
            "personal",
        );
        let rows = f.recall("What did Nadia do?", 6, true, Some("personal"));
        assert_eq!(rows[0]["id"], fact);
        assert!(rows.iter().all(|r| r["category"] != "entity_context"));
        let rows = f.recall("Nadia", 6, true, Some("personal"));
        assert_eq!(rows[0]["id"], fact);
        assert_eq!(rows[1]["id"], strong);
        assert!(rows.iter().all(|r| r["id"] != weak && r["id"] != zero));
        let tie = f.add(
            "Nadia West",
            "person",
            "2020-01-01T00:00:00Z",
            1.,
            0.75,
            "personal",
        );
        let rows = f.recall("What did Nadia do?", 6, true, Some("personal"));
        assert!(rows.iter().all(|r| r["id"] != tie));
        assert!(
            f.recall("Nadia", 6, true, Some("personal"))
                .iter()
                .any(|r| r["id"] == tie)
        );
    }
    #[test]
    fn t3_df_is_current_active_visible_and_scoped_not_global_or_version_counted() {
        let mut f = Fixture::new();
        let entity = f.add(
            "Leonid North",
            "person",
            "2020-01-01T00:00:00Z",
            0.5,
            0.8,
            "personal",
        );
        f.add(
            "Leonid is present in a retained biography",
            "knowledge",
            "2020-01-01T00:00:00Z",
            0.5,
            0.9,
            "personal",
        );
        for i in 0..17 {
            f.add(
                &format!("Leonid appears in professional source {i}"),
                "knowledge",
                "2020-01-01T00:00:00Z",
                0.5,
                0.7,
                "professional",
            );
            let forgotten = f.add(
                &format!("Leonid appears in excluded personal source {i}"),
                "knowledge",
                "2020-01-01T00:00:00Z",
                0.5,
                0.7,
                "personal",
            );
            f.store
                .write(|tx| {
                    tx.sql().execute("INSERT INTO forgotten_targets SELECT ?1,commit_id,'node' FROM node_versions WHERE id=?1", [&forgotten])?;
                    Ok(())
                })
                .unwrap();
        }
        assert!(
            f.recall("Who is Leonid?", 6, true, Some("personal"))
                .iter()
                .any(|r| r["id"] == entity && r["match"] == "partial_entity_name")
        );
        assert!(
            f.recall("Who is Leonid?", 6, true, None)
                .iter()
                .all(|r| r["category"] != "entity_context")
        );
        for i in 0..17 {
            f.add(
                &format!("Leonid appears in another active personal source {i}"),
                "knowledge",
                "2020-01-01T00:00:00Z",
                0.5,
                0.7,
                "personal",
            );
        }
        assert!(
            f.recall("Who is Leonid?", 6, true, Some("personal"))
                .iter()
                .all(|r| r["category"] != "entity_context")
        );
    }
    #[test]
    fn t3_reviewed_alias_uses_current_pinned_canonical_vector_not_stale_names() {
        let mut f = Fixture::new();
        let entity = f.add(
            "Leonid North",
            "person",
            "2020-01-01T00:00:00Z",
            0.5,
            0.8,
            "personal",
        );
        f.add(
            "Leonid appears in an independently retained biography",
            "knowledge",
            "2020-01-01T00:00:00Z",
            0.5,
            0.9,
            "personal",
        );
        f.store
            .write(|tx| {
                tx.sql().execute("INSERT INTO node_versions SELECT id,2,commit_id,type,'Leo \
                    North','active',valid_from,valid_to,superseded_by,1,scope FROM node_versions WHERE id=? AND \
                    version=1", [&entity])?;
                tx.sql().execute("INSERT INTO graph_evidence SELECT target,2,episode_id,start,end,quote FROM graph_evidence \
                    WHERE target=? AND version=1", [&entity])?;
                tx.sql().execute("UPDATE vector_blobs SET current=0 WHERE seq IN(SELECT seq FROM vector_items WHERE target=?)", [&entity])?;
                let mut v = [0.; 768];
                v[0] = 0.8;
                v[1] = 0.6;
                tx.put_vector(&VectorWrite {
                    seq: 1000,
                    target: entity.clone(),
                    kind: VectorKind::Node,
                    version: 2,
                    embedding: F32Blob::from_values(&v)?,
                    current: true,
                    tier: Tier::Hot,
                })?;
                Ok(())
            })
            .unwrap();
        assert!(
            f.recall("Who is Leonid?", 6, true, Some("personal"))
                .iter()
                .all(|r| r["id"] != entity)
        );
        f.store
            .write(|tx| {
                tx.sql().execute("INSERT INTO entity_merges SELECT 'reviewed-source',id,commit_id FROM node_versions WHERE \
                    id=? AND version=2", [&entity])?;
                tx.sql().execute("INSERT INTO alias_fts VALUES('reviewed-source','Leonid North — old reviewed description')", [])?;
                Ok(())
            })
            .unwrap();
        let rows = f.recall("Who is Leonid?", 6, true, Some("personal"));
        let anchor = rows.iter().find(|r| r["id"] == entity).unwrap();
        assert_eq!(anchor["version"], 2);
        assert_eq!(anchor["pinned"], 1);
        assert_eq!(anchor["match"], "partial_entity_name");
        f.store
            .write(|tx| {
                tx.sql()
                    .execute("UPDATE vector_blobs SET current=0 WHERE seq=1000", [])?;
                Ok(())
            })
            .unwrap();
        assert!(
            f.recall("Who is Leonid?", 6, true, Some("personal"))
                .iter()
                .all(|r| r["id"] != entity)
        );
    }
    #[test]
    fn t3_preserves_t1_t2_shared_context_budget() {
        let mut f = Fixture::new();
        let t1 = f.add(
            "Uma",
            "person",
            "2020-01-01T00:00:00Z",
            0.5,
            0.1,
            "personal",
        );
        let t2 = f.add(
            "Nadia North",
            "person",
            "2020-01-01T00:00:00Z",
            0.5,
            0.1,
            "personal",
        );
        let t3 = f.add(
            "Leonid South",
            "person",
            "2020-01-01T00:00:00Z",
            0.5,
            0.8,
            "personal",
        );
        let fact = f.add(
            "Leonid has a documented relevant family biography",
            "knowledge",
            "2020-01-01T00:00:00Z",
            0.5,
            0.9,
            "personal",
        );
        f.connect(&fact, &t2);
        let rows = f.recall("Uma Nadia Leonid", 6, true, Some("personal"));
        assert_eq!(rows[0]["id"], t1);
        assert_eq!(rows[1]["id"], fact);
        assert_eq!(rows[2]["id"], t2);
        assert_eq!(rows[2]["match"], "recorded_connection");
        assert!(rows.iter().all(|r| r["id"] != t3));
        assert_eq!(
            rows.iter()
                .filter(|r| r["category"] == "entity_context")
                .count(),
            2
        );
    }

    #[test]
    fn t3_candidate_separate_identity_scope_decision_and_source_forgetting_are_fenced() {
        let mut f = Fixture::new();
        let fact = f.add(
            "Alex occurs in this retained family biography",
            "knowledge",
            "2020-01-01T00:00:00Z",
            0.5,
            0.9,
            "personal",
        );
        let seed = f.add(
            "Alex North",
            "person",
            "2020-01-01T00:00:00Z",
            0.5,
            0.8,
            "personal",
        );
        let episode = f
            .store
            .capture(
                serde_json::from_value(json!({
                    "source":"synthetic",
                    "event_id":"pending-alex",
                    "conversation_id":"pending-alex",
                    "kind":"user",
                    "text":"Alex South",
                    "metadata":{}
                }))
                .unwrap(),
            )
            .unwrap();
        f.store
            .write(|tx| {
                tx.sql().execute("INSERT INTO extraction_runs SELECT \
                    'pending-run',commit_id,?2,'test','test','[]','{}','2026-10-25' FROM node_versions WHERE \
                    id=?1 AND version=1", params![seed, episode.id])?;
                tx.sql().execute("INSERT INTO candidates VALUES('pending-alex','pending-run','entity','person','Alex \
                    South','Exact source',NULL,NULL,1,NULL,NULL,'[\"personal\"]')", [])?;
                tx.sql().execute("INSERT INTO graph_evidence VALUES('pending-alex',1,?1,0,10,'Alex South')", [&episode.id])?;
                let mut v = [0.; 768];
                v[0] = 0.81;
                v[1] = (1f32 - v[0] * v[0]).sqrt();
                tx.put_vector(&VectorWrite {
                    seq: 2000,
                    target: "pending-alex".into(),
                    kind: VectorKind::Candidate,
                    version: 1,
                    embedding: F32Blob::from_values(&v)?,
                    current: true,
                    tier: Tier::Hot,
                })?;
                Ok(())
            })
            .unwrap();
        let rows = f.recall("Which Alex?", 6, true, Some("personal"));
        assert_eq!(rows[0]["id"], fact);
        assert_eq!(rows[1]["id"], seed); // durable tie class precedes candidate even with slightly lower cosine
        let pending = rows.iter().find(|r| r["id"] == "pending-alex").unwrap();
        assert_eq!(pending["tier"], "candidate");
        assert_eq!(pending["match"], "partial_entity_name");
        assert_eq!(pending["confirmed"], false);
        assert!(
            f.recall("Which Alex?", 6, true, Some("professional"))
                .iter()
                .all(|r| r["id"] != "pending-alex")
        );
        f.store
            .write(|tx| {
                tx.sql().execute("INSERT INTO forgotten_sources SELECT 'synthetic','pending-alex','pending-alex',commit_id \
                    FROM node_versions WHERE id=? AND version=1", [&seed])?;
                Ok(())
            })
            .unwrap();
        assert!(
            f.recall("Which Alex?", 6, true, Some("personal"))
                .iter()
                .all(|r| r["id"] != "pending-alex")
        );
        f.store
            .write(|tx| {
                tx.sql().execute("INSERT INTO extraction_runs SELECT \
                    'reject-run',r.commit_id,g.episode_id,r.version,r.requested_model,r.reported_models,r.usage,r.recorded_at \
                    FROM extraction_runs r JOIN graph_evidence g ON g.target=?1 WHERE r.id='pending-run' LIMIT \
                    1", [&seed])?;
                tx.sql().execute("INSERT INTO candidates SELECT \
                    'pending-rejected','reject-run',kind,type,text,why,src,dst,confidence,valid_from,valid_to,scope \
                    FROM candidates WHERE id='pending-alex'", [])?;
                let mut v = [0.; 768];
                v[0] = 0.81;
                v[1] = (1f32 - v[0] * v[0]).sqrt();
                tx.put_vector(&VectorWrite {
                    seq: 2001,
                    target: "pending-rejected".into(),
                    kind: VectorKind::Candidate,
                    version: 1,
                    embedding: F32Blob::from_values(&v)?,
                    current: true,
                    tier: Tier::Hot,
                })?;
                Ok(())
            })
            .unwrap();
        assert!(
            f.recall("Which Alex?", 6, true, Some("personal"))
                .iter()
                .any(|r| r["id"] == "pending-rejected")
        );
        f.store
            .write(|tx| {
                tx.sql().execute("INSERT INTO candidate_decisions SELECT \
                    'reject-pending','pending-rejected',commit_id,'reject',NULL,NULL FROM node_versions WHERE \
                    id=? AND version=1", [&seed])?;
                Ok(())
            })
            .unwrap();
        assert!(
            f.recall("Which Alex?", 6, true, Some("personal"))
                .iter()
                .all(|r| r["id"] != "pending-rejected")
        );
    }

    #[test]
    fn t3_legacy_only_forgotten_nonfinite_and_missing_current_vectors_do_not_anchor() {
        let mut f = Fixture::new();
        let fact = f.add(
            "Leonid is described by the retained source biography",
            "knowledge",
            "2020-01-01T00:00:00Z",
            0.5,
            0.9,
            "personal",
        );
        let episode = f
            .store
            .capture(
                serde_json::from_value(json!({
                    "source":"native:fixture:codex",
                    "event_id":"legacy-only",
                    "conversation_id":"legacy-only",
                    "kind":"developer",
                    "text":"Leonid Legacy",
                    "metadata":{}
                }))
                .unwrap(),
            )
            .unwrap();
        // Synthetic historical graph supported only by developer instruction evidence.
        f.store
            .write(|tx| {
                tx.sql().execute("INSERT INTO node_versions SELECT 't3-legacy',1,commit_id,'person','Leonid \
                    Legacy','active',NULL,NULL,NULL,0,'[\"personal\"]' FROM node_versions WHERE id=? AND \
                    version=1", [&fact])?;
                tx.sql().execute("INSERT INTO graph_evidence VALUES('t3-legacy',1,?,0,13,'Leonid Legacy')", [&episode.id])?;
                let mut v = [0.; 768];
                v[0] = 0.8;
                v[1] = 0.6;
                tx.put_vector(&VectorWrite {
                    seq: 3000,
                    target: "t3-legacy".into(),
                    kind: VectorKind::Node,
                    version: 1,
                    embedding: F32Blob::from_values(&v)?,
                    current: true,
                    tier: Tier::Hot,
                })?;
                Ok(())
            })
            .unwrap();
        for (name, mode) in [
            ("Leonid Forgotten", "forgotten"),
            ("Leonid Nan", "nan"),
            ("Leonid Missing", "missing"),
        ] {
            let id = f.add(name, "person", "2020-01-01T00:00:00Z", 0.5, 0.8, "personal");
            f.store
                .write(|tx| {
                    match mode {
                        "forgotten" => {
                            tx.sql().execute("INSERT INTO forgotten_targets SELECT id,commit_id,'node' FROM node_versions WHERE id=? AND \
                                version=1", [&id])?;
                        }
                        "nan" => {
                            let v = [f32::NAN; 768];
                            tx.sql().execute(
                                "UPDATE vector_blobs SET embedding=?1 WHERE seq IN(SELECT seq FROM vector_items WHERE target=?2)",
                                params![F32Blob::from_values(&v)?.as_bytes(), id],
                            )?;
                        }
                        _ => {
                            tx.sql().execute("UPDATE vector_blobs SET current=0 WHERE seq IN(SELECT seq FROM vector_items WHERE target=?)", [&id])?;
                        }
                    }
                    Ok(())
                })
                .unwrap();
        }
        // Reject before any ANN engine handles the deliberately corrupt fixture bytes.
        f.store
            .read(|tx| {
                let mut v = [0.; 768];
                v[0] = 1.;
                let mut output = Vec::new();
                anchors::add_partials(
                    tx.sql(),
                    "Who is Leonid?",
                    &v,
                    Some("personal"),
                    TEXT_FLOOR,
                    &[],
                    &mut output,
                    6,
                    &mut anchors::NamePopulation::default(),
                    true,
                )?;
                assert!(output.is_empty());
                Ok(())
            })
            .unwrap();
    }
    struct RepairFixtureRecall(Vec<Value>);
    impl crate::Recall for RepairFixtureRecall {
        fn recall(&self, _: &crate::RecallRequest, _: Instant) -> Result<Vec<Value>> {
            Ok(self.0.clone())
        }
        fn ready(&self) -> bool {
            true
        }
    }
    #[test]
    fn recall_duplicate_repair_seeds_only_durable_nodes_once() {
        let mut f = Fixture::new();
        let one = f.add(
            "Alex North",
            "person",
            "2020-01-01T00:00:00Z",
            0.5,
            0.82,
            "personal",
        );
        let two = f.add(
            "Alex North",
            "person",
            "2020-01-01T00:00:00Z",
            0.5,
            0.81,
            "personal",
        );
        let rows = f.recall("Alex North", 6, true, Some("personal"));
        let before = rows.clone();
        let mut state = crate::AppState::new(f.store.clone()).unwrap();
        state.recall = Some(Arc::new(RepairFixtureRecall(rows.clone())));
        let request = RecallRequest {
            query: "Alex North".into(),
            scope: Some("personal".into()),
            automatic: true,
            ..Default::default()
        };
        assert_eq!(
            state
                .recall_memories(&request, Instant::now() + std::time::Duration::from_secs(5))
                .unwrap(),
            before
        );
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while f
            .store
            .read(|tx| {
                Ok(tx
                    .sql()
                    .query_row("SELECT count(*) FROM repair_groups", [], |r| {
                        r.get::<_, i64>(0)
                    })?)
            })
            .unwrap()
            == 0
        {
            assert!(Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let counts = || {
            f.store
                .read(|tx| {
                    let groups: i64 = tx.sql().query_row(
                        "SELECT count(*) FROM repair_groups WHERE state='pending'",
                        [],
                        |r| r.get(0),
                    )?;
                    let commits: i64 = tx.sql().query_row(
                        "SELECT count(*) FROM graph_commits WHERE actor='memento-recall'",
                        [],
                        |r| r.get(0),
                    )?;
                    let seeds: String = tx.sql().query_row(
                        "SELECT seed_ids FROM repair_groups WHERE state='pending'",
                        [],
                        |r| r.get(0),
                    )?;
                    Ok((groups, commits, seeds))
                })
                .unwrap()
        };
        let first = counts();
        let mut expected = vec![one, two];
        expected.sort();
        assert_eq!((first.0, first.1), (1, 1));
        assert_eq!(
            serde_json::from_str::<Vec<String>>(&first.2).unwrap(),
            expected
        );
        assert_eq!(
            state
                .recall_memories(&request, Instant::now() + std::time::Duration::from_secs(5))
                .unwrap(),
            before
        );
        state
            .seed_recall_repairs(&rows, Some("personal".into()))
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(counts(), first);
        assert_eq!(rows, before);
    }
    #[test]
    fn recall_duplicate_repair_seeds_identical_text_memories() {
        let mut f = Fixture::new();
        let one = f.add(
            "Orion launches on Friday.",
            "knowledge",
            "2020-01-01T00:00:00Z",
            0.5,
            0.9,
            "personal",
        );
        let two = f.add(
            "orion launches on friday",
            "knowledge",
            "2020-01-01T00:00:00Z",
            0.5,
            0.89,
            "personal",
        );
        let rows = f.recall("When does Orion launch?", 6, true, Some("personal"));
        assert!(rows.iter().any(|row| {
            row["duplicate_ids"]
                .as_array()
                .is_some_and(|ids| !ids.is_empty())
        }));
        let state = crate::AppState::new(f.store.clone()).unwrap();
        state
            .seed_recall_repairs(&rows, Some("personal".into()))
            .unwrap()
            .join()
            .unwrap();
        let seeds: Vec<String> = f
            .store
            .read(|tx| {
                Ok(tx.sql().query_row(
                    "SELECT seed_ids FROM repair_groups WHERE state='pending'",
                    [],
                    |r| r.get::<_, String>(0),
                )?)
            })
            .map(|s| serde_json::from_str(&s).unwrap())
            .unwrap();
        let mut expected = vec![one, two];
        expected.sort();
        assert_eq!(seeds, expected);
    }
    #[test]
    fn recall_duplicate_repair_excludes_pending_candidate() {
        let mut f = Fixture::new();
        let seed = f.add(
            "Alex North",
            "person",
            "2020-01-01T00:00:00Z",
            0.5,
            0.8,
            "personal",
        );
        let episode = f
            .store
            .capture(
                serde_json::from_value(json!({
                    "source":"synthetic",
                    "event_id":"pending-alex",
                    "conversation_id":"pending-alex",
                    "kind":"user",
                    "text":"Alex North",
                    "metadata":{}
                }))
                .unwrap(),
            )
            .unwrap();
        f.store
            .write(|tx| {
                tx.sql().execute("INSERT INTO extraction_runs SELECT \
                    'pending-run',commit_id,?2,'test','test','[]','{}','2026-10-25' FROM node_versions WHERE \
                    id=?1 AND version=1", params![seed, episode.id])?;
                tx.sql().execute("INSERT INTO candidates VALUES('pending-alex','pending-run','entity','person','Alex \
                    North','Exact source',NULL,NULL,1,NULL,NULL,'[\"personal\"]')", [])?;
                tx.sql().execute("INSERT INTO graph_evidence VALUES('pending-alex',1,?1,0,10,'Alex North')", [&episode.id])?;
                Ok(())
            })
            .unwrap();
        let rows = f.recall("Alex North", 6, true, Some("personal"));
        assert!(rows.iter().any(|row| row["same_name_count"] == 2));
        let state = crate::AppState::new(f.store.clone()).unwrap();
        state
            .seed_recall_repairs(&rows, Some("personal".into()))
            .unwrap()
            .join()
            .unwrap();
        let count: i64 = f
            .store
            .read(|tx| {
                Ok(tx
                    .sql()
                    .query_row("SELECT count(*) FROM repair_groups", [], |r| r.get(0))?)
            })
            .unwrap();
        assert_eq!(count, 0);
    }
    // Names-first early offer: what it returns is the full request's own name row, under the
    // same live fences, and it stays silent where the full request must decide.
    fn early_request(prompt: &str, scope: Option<&str>) -> RecallRequest {
        RecallRequest {
            query: prompt.into(),
            limit: 6,
            automatic: true,
            early: true,
            scope: scope.map(str::to_owned),
            ..Default::default()
        }
    }
    fn early_rows(f: &Fixture, request: &RecallRequest) -> (Option<Vec<Value>>, RecallTimings) {
        let timings = RecallTimings::default();
        let deadline = Instant::now() + std::time::Duration::from_secs(3);
        let rows = Retrieval::early_names(&f.store, request, deadline, &timings).unwrap();
        (rows, timings)
    }
    #[test]
    fn early_names_offer_the_full_requests_connected_name_row_labelled_partial() {
        let mut f = Fixture::new();
        let lena = f.add("Lena Marsh", "person", "2020-01-01T00:00:00Z", 0.5, 0.9, "personal");
        let lab = f.add("Quartz Lab", "project", "2020-01-01T00:00:00Z", 0.5, 0.8, "personal");
        f.connect(&lena, &lab);
        f.add("Quartz calibration runs weekly in the lab", "knowledge", "2020-01-01T00:00:00Z", 0.5, 0.9, "personal");
        crate::name_index::build_now(&f.store);
        let prompt = "Please ask Lena Marsh what changed";
        let (rows, timings) = early_rows(&f, &early_request(prompt, Some("personal")));
        let rows = rows.expect("a named prompt gets an early offer");
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0]["id"].as_str(), rows[0]["category"].as_str()), (Some(lena.as_str()), Some("entity_context")));
        // Connected context, not a bare name.
        assert!(rows[0]["connections"].as_array().is_some_and(|c| !c.is_empty()), "{:?}", rows[0]);
        // Labelled partial, never complete; the full request of this demand still runs.
        assert!(timings.is_early());
        assert_eq!((timings.status(), timings.incomplete_class()), ("semantic_pending", Some("pending")));
        // The same row (identical text and connections) is what the full request delivers.
        let full = f.recall(prompt, 6, true, Some("personal"));
        let same = full.iter().find(|r| r["id"] == rows[0]["id"] && r["category"] == "entity_context").unwrap();
        assert_eq!((&same["text"], &same["connections"]), (&rows[0]["text"], &rows[0]["connections"]));
        // A paraphrase that names nobody has no early offer: the early pass runs as before.
        let (none, timings) = early_rows(&f, &early_request("who looks after the weekly calibration", Some("personal")));
        assert!(none.is_none() && !timings.is_early());
        // Only whole spellings: a partial token does not name the entity.
        assert!(early_rows(&f, &early_request("Lena asked about the lab", Some("personal"))).0.is_none());
    }
    #[test]
    fn early_names_keep_scope_forget_and_request_shape_fences() {
        let mut f = Fixture::new();
        let lena = f.add("Lena Marsh", "person", "2020-01-01T00:00:00Z", 0.5, 0.9, "personal");
        let server = f.add("Server", "concept", "2020-01-01T00:00:00Z", 0.5, 0.9, "personal");
        f.add("Unconnected Name", "person", "2020-01-01T00:00:00Z", 0.5, 0.9, "personal");
        let may = f.add("May", "person", "2020-01-01T00:00:00Z", 0.5, 0.9, "personal");
        f.connect(&lena, &server);
        f.connect(&may, &server);
        crate::name_index::build_now(&f.store);
        let prompt = "Ask Lena Marsh about the server";
        assert!(early_rows(&f, &early_request(prompt, Some("personal"))).0.is_some());
        // Another scope never sees the personal entity.
        assert!(early_rows(&f, &early_request(prompt, Some("professional"))).0.is_none());
        // A one-word non-person name may be a common word in prose: left to the full request.
        let (rows, _) = early_rows(&f, &early_request("the server is down", Some("personal")));
        assert!(rows.is_none());
        // A one-word person name can also be ordinary prose, even with a recorded edge.
        assert!(early_rows(&f, &early_request("May we deploy this?", Some("personal"))).0.is_none());
        // A bare name offers no connected evidence and leaves the foreground wait intact.
        assert!(early_rows(&f, &early_request("Ask Unconnected Name", Some("personal"))).0.is_none());
        // Not an automatic early request, or a period/raw-history filter: no early offer.
        let mut explicit = early_request(prompt, Some("personal"));
        explicit.automatic = false;
        assert!(early_rows(&f, &explicit).0.is_none());
        let mut late = early_request(prompt, Some("personal"));
        late.early = false;
        assert!(early_rows(&f, &late).0.is_none());
        for filter in [|r: &mut RecallRequest| r.memory_since = Some("2020-01-01T00:00:00Z".into()),
                       |r: &mut RecallRequest| r.since = Some("2020-01-01T00:00:00Z".into()),
                       |r: &mut RecallRequest| r.source = Some("synthetic".into())] {
            let mut request = early_request(prompt, Some("personal"));
            filter(&mut request);
            assert!(early_rows(&f, &request).0.is_none(), "{request:?}");
        }
        // A forget committed after the name index was built is honoured on the live read.
        f.store
            .write(|tx| {
                tx.sql().execute("INSERT INTO forgotten_targets SELECT ?1,commit_id,'node' FROM node_versions WHERE id=?1", [&lena])?;
                Ok(())
            })
            .unwrap();
        assert!(early_rows(&f, &early_request(prompt, Some("personal"))).0.is_none());
    }
    #[test]
    fn early_names_label_same_spelled_entries_without_merging_them() {
        let mut f = Fixture::new();
        let one = f.add("Mark Petrov", "person", "2020-01-01T00:00:00Z", 0.5, 0.82, "personal");
        let two = f.add("Mark Petrov", "person", "2020-01-01T00:00:00Z", 0.5, 0.81, "personal");
        let lab = f.add("Quartz Lab", "project", "2020-01-01T00:00:00Z", 0.5, 0.8, "personal");
        f.connect(&one, &lab);
        f.connect(&two, &lab);
        crate::name_index::build_now(&f.store);
        let (rows, _) = early_rows(&f, &early_request("What did Mark Petrov send?", Some("personal")));
        let rows = rows.unwrap();
        assert_eq!(rows.len(), 2);
        for id in [&one, &two] {
            let row = rows.iter().find(|r| r["id"] == *id).unwrap();
            assert_eq!(row["same_name_count"], 2);
            assert!(row["text"].as_str().unwrap().contains("not merged"));
        }
    }
    #[test]
    fn t3_partial_same_spelling_reports_ambiguity_without_merging() {
        let mut f = Fixture::new();
        let one = f.add(
            "Alex North",
            "person",
            "2020-01-01T00:00:00Z",
            0.5,
            0.82,
            "personal",
        );
        let two = f.add(
            "Alex North",
            "person",
            "2020-01-01T00:00:00Z",
            0.5,
            0.81,
            "personal",
        );
        f.add(
            "Alex appears in this retained biography",
            "knowledge",
            "2020-01-01T00:00:00Z",
            0.5,
            0.9,
            "personal",
        );
        let rows = f.recall("Who is Alex?", 6, true, Some("personal"));
        let entities = rows
            .iter()
            .filter(|r| r["category"] == "entity_context")
            .collect::<Vec<_>>();
        assert_eq!(entities.len(), 2);
        assert!(entities.iter().any(|r| r["id"] == one));
        assert!(entities.iter().any(|r| r["id"] == two));
        assert!(entities.iter().all(|r| r["same_name_count"] == 2
            && r["same_name_ids"].as_array().unwrap().len() == 1
            && r["text"].as_str().unwrap().contains("not merged")));
    }
    #[test]
    fn t3_actual_mark_cosine_advantage_does_not_imply_mixed_query_name_intent() {
        let mut f = Fixture::new();
        let mark = f.add(
            "Mark Petrov",
            "person",
            "2020-01-01T00:00:00Z",
            0.5,
            0.7044715,
            "professional",
        );
        let finance = f.add(
            "Finance Team",
            "organization",
            "2020-01-01T00:00:00Z",
            0.5,
            0.2,
            "professional",
        );
        let logistics = f.add(
            "The logistics checklist is done for tomorrow's delivery",
            "knowledge",
            "2020-01-01T00:00:00Z",
            0.5,
            0.6990622,
            "professional",
        );
        f.connect(&mark, &finance);
        let rows = f.recall("Mark checklist done", 6, true, Some("professional"));
        assert_eq!(rows[0]["id"], logistics);
        assert!(
            rows.iter().all(|r| r["category"] != "entity_context"
                && r["id"] != mark
                && r["id"] != finance)
        );
        // Literal pure-name intent can admit context after the retained unrelated fact.
        let rows = f.recall("Mark", 6, true, Some("professional"));
        assert_eq!(rows[0]["id"], logistics);
        assert_eq!(rows[1]["id"], mark);
        assert_eq!(rows[1]["match"], "partial_entity_name");
        assert_eq!(rows[1]["connections"][0]["id"], finance);
    }
    #[test]
    fn t3_pure_partial_name_without_fact_passes_but_every_mixed_query_token_is_checked() {
        let mut f = Fixture::new();
        let mark = f.add(
            "Mark Petrov — manages logistics",
            "person",
            "2020-01-01T00:00:00Z",
            0.5,
            0.8,
            "personal",
        );
        for query in ["Mark", "MARK!", "Mark Mark"] {
            let rows = f.recall(query, 6, true, Some("personal"));
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["id"], mark);
            assert_eq!(rows[0]["match"], "partial_entity_name");
            assert!(rows[0].get("basis_memory_id").is_none());
        }
        for query in [
            "Who is Mark?".to_owned(),
            "Mark manages logistics".into(),
            format!("{}done", "Mark ".repeat(65)),
        ] {
            let rows = f.recall(&query, 6, true, Some("personal"));
            assert!(rows.iter().all(|r| r["category"] != "entity_context"));
        }
    }
    #[test]
    fn t3_pure_reviewed_alias_uses_one_literal_name_variant_without_gloss_tokens() {
        let mut f = Fixture::new();
        let canonical = f.add(
            "Marcus North",
            "person",
            "2020-01-01T00:00:00Z",
            0.5,
            0.8,
            "personal",
        );
        f.store
            .write(|tx| {
                tx.sql().execute("INSERT INTO entity_merges SELECT 'reviewed-source',id,commit_id FROM node_versions WHERE \
                    id=? AND version=1", [&canonical])?;
                tx.sql().execute("INSERT INTO alias_fts VALUES('reviewed-source','Mark Petrov — checklist done')", [])?;
                Ok(())
            })
            .unwrap();
        let rows = f.recall("Mark", 6, true, Some("personal"));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], canonical);
        assert_eq!(rows[0]["match"], "partial_entity_name");
        for query in ["Mark status", "Mark checklist done", "Marcus Mark"] {
            assert!(
                f.recall(query, 6, true, Some("personal"))
                    .iter()
                    .all(|r| r["category"] != "entity_context")
            );
        }
    }
    #[test]
    fn t3_display_connected_or_archive_wrappers_are_never_name_corroboration() {
        let mut f = Fixture::new();
        f.add(
            "Mark Petrov",
            "person",
            "2020-01-01T00:00:00Z",
            0.5,
            0.8,
            "personal",
        );
        let fact = f.add(
            "The logistics checklist has an unrelated stored assertion",
            "knowledge",
            "2020-01-01T00:00:00Z",
            0.5,
            0.7,
            "personal",
        );
        f.store
            .read(|tx| {
                let mut vector = [0.; 768];
                vector[0] = 1.;
                let assertion: String = tx.sql().query_row(
                    "SELECT text FROM node_versions WHERE id=? AND version=1",
                    [&fact],
                    |r| r.get(0),
                )?;
                for original in [json!(assertion), Value::Null] {
                    for display in [
                        "Source 2020-01-01: Logistics (Connected: Mark Petrov)",
                        "Unverified historical source Mark: Logistics",
                    ] {
                        let fact = json!({
                            "id":fact,
                            "type":"knowledge",
                            "tier":"durable",
                            "category":"memory",
                            "text":display,
                            "_full_text":original,
                            "cosine":0.7
                        });
                        let mut output = vec![fact.clone()];
                        anchors::add_partials(
                            tx.sql(),
                            "Mark checklist done",
                            &vector,
                            Some("personal"),
                            TEXT_FLOOR,
                            &[fact],
                            &mut output,
                            6,
                            &mut anchors::NamePopulation::default(),
                            true,
                        )?;
                        assert_eq!(output.len(), 1);
                        assert!(output.iter().all(|r| r["category"] != "entity_context"));
                    }
                }
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn query_vector_cache_hits_refreshes_lru_and_bounds_capacity() {
        let mut cache = QueryVectorCache::default();
        let vec_for = |x: f32| {
            let mut v = [0.0f32; 768];
            v[0] = x;
            v
        };
        for i in 0..QUERY_VECTOR_CACHE_CAPACITY {
            cache.put(format!("q{i}"), i + 1, vec_for(i as f32));
        }
        // Touch q0 so q1 becomes the least recently used entry.
        assert_eq!(cache.get("q0"), Some((1, vec_for(0.0))));
        cache.put("overflow".into(), 99, vec_for(99.0));
        assert_eq!(cache.entries.len(), QUERY_VECTOR_CACHE_CAPACITY);
        assert!(cache.get("q0").is_some(), "recently read entry must stay cached");
        assert!(cache.get("q1").is_none(), "least recently used entry must evict");
        assert_eq!(cache.get("overflow"), Some((99, vec_for(99.0))));
    }
}
