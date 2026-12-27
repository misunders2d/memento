//! Per-request `/recall` stage clocks. Durations, counts and request flags only:
//! never query text, context, memory text or memory IDs. `Instant` reads only.
use crate::RecallRequest;
use serde_json::{Map, Value, json};
use std::{
    cell::Cell,
    time::{Duration, Instant},
};

macro_rules! keys {
    ($kind:ident, $names:ident, $($variant:ident = $name:literal),+ $(,)?) => {
        #[derive(Clone, Copy)]
        pub enum $kind { $($variant),+ }
        pub(crate) const $names: &[&str] = &[$($name),+];
    };
}
// Stages accumulate over both passes. `scorer` and `scorer_lock_wait` are also
// inside `validation` and `fallback`; pass walls contain their index/search stages.
keys!(
    Stage,
    STAGES,
    Queue = "queue",
    Embedding = "embedding",
    // Inside `embedding`: foreground session lock wait, tokenizer, model run.
    EmbeddingLaneWait = "embedding_lane_wait",
    EmbeddingTokenize = "embedding_tokenize",
    EmbeddingInference = "embedding_inference",
    FirstPass = "first_pass",
    ArchivePass = "archive_pass",
    IndexHotLock = "index_hot_lock",
    IndexOpen = "index_open",
    IndexHotSync = "index_hot_sync",
    Period = "period",
    SearchNode = "search_node",
    SearchCandidate = "search_candidate",
    SearchSegment = "search_segment",
    SearchDeepRaw = "search_deep_raw",
    SearchParked = "search_parked",
    SearchCold = "search_cold",
    NameAnchors = "name_anchors",
    Lexical = "lexical",
    // Inside `lexical` and `additive`: FTS keyword SQL (bm25 top-k reads) only.
    KeywordSql = "keyword_sql",
    Hydration = "hydration",
    Validation = "validation",
    Fallback = "fallback",
    Finish = "finish",
    Rows = "rows",
    PartialAnchors = "partial_anchors",
    // After the legacy offer: J3 lexical rows beyond main's window and whole-prompt names.
    Additive = "additive",
    // Raw messages searched for an explicit question (`retrieval/messages.rs`).
    Messages = "messages",
    Scorer = "scorer",
    ScorerLockWait = "scorer_lock_wait",
    // Name-SQL families (debate 2 item 2), nested: noted by `note` on the request thread.
    // Inside `name_anchors`: main's exact names. Node/candidate postings, the alias
    // merge-chain read, the summary loads of contained rows, and rendering.
    NamesPosting = "names_posting",
    NamesAlias = "names_alias",
    NamesLoad = "names_load",
    NamesRender = "names_render",
    // Whether a one-word name is an ordinary word (its document frequency), unless cached.
    NamesCommon = "names_common",
    // Inside `partial_anchors`: node/candidate postings, the alias merge-chain read, the
    // eligible-population count, the per-token df probes, the keyed vector reads, and
    // corroboration/placement/rendering.
    PartialPosting = "partial_posting",
    PartialAlias = "partial_alias",
    PartialPopulation = "partial_population",
    PartialDf = "partial_df",
    PartialVectors = "partial_vectors",
    PartialPlace = "partial_place",
    // Inside `rows` (and `additive` for its J3 rows): one-hop endpoint reads, the
    // recorded-connection name check (its alias merge-chain read separately), rendering.
    ConnectionRelated = "connection_related",
    ConnectionCheck = "connection_check",
    ConnectionAlias = "connection_alias",
    ConnectionRender = "connection_render",
);
/// Stages noted on this thread since the last [`RecallTimings::absorb_notes`].
const NESTED: &[Stage] = &[
    Stage::NamesPosting,
    Stage::NamesAlias,
    Stage::NamesLoad,
    Stage::NamesRender,
    Stage::NamesCommon,
    Stage::PartialPosting,
    Stage::PartialAlias,
    Stage::PartialPopulation,
    Stage::PartialDf,
    Stage::PartialVectors,
    Stage::PartialPlace,
    Stage::ConnectionRelated,
    Stage::ConnectionCheck,
    Stage::ConnectionAlias,
    Stage::ConnectionRender,
];
thread_local! {
    // Nested SQL-family time on this request thread (the `keyword_sql` pattern): code that
    // has no `RecallTimings` notes here, and the pipeline absorbs it after its stage.
    static NOTES: [Cell<Duration>; STAGES.len()] = std::array::from_fn(|_| Cell::new(Duration::ZERO));
}
/// Adds the time since `since` to a nested stage of this thread and returns now.
pub fn note(stage: Stage, since: Instant) -> Instant {
    let now = Instant::now();
    NOTES.with(|n| {
        let cell = &n[stage as usize];
        cell.set(cell.get() + (now - since));
    });
    now
}
keys!(
    Count,
    COUNTS,
    Passes = "passes",
    AnnHits = "ann_hits",
    LexicalHits = "lexical_hits",
    Discovered = "discovered",
    Named = "named",
    Hydrated = "hydrated",
    Admitted = "admitted",
    Validated = "validated",
    ColdHits = "cold_hits",
    Finished = "finished",
    PartialAnchors = "partial_anchors",
    // Scorer calls and the passages sent with them, memo hits excluded. A call past its
    // deadline returns before inference but is still counted.
    ScorerCalls = "scorer_calls",
    ScoredPassages = "scored_passages",
    // Subset of scored_passages served by an identical complete input batch.
    ScorerBatchHits = "scorer_batch_hits",
    // Passages not sent to the scorer: scored earlier in this request, or a repeat of
    // another passage in the same batch.
    ScorerMemoHits = "scorer_memo_hits",
    Messages = "messages",
    // Rows the additive phase added: J3 lexical rows, whole-prompt name anchors.
    AdditiveRows = "additive_rows",
    AdditiveNames = "additive_names",
    // Lexical sources whose bounded scan ended short of k eligible targets.
    LexicalScanCapped = "lexical_scan_capped",
    Returned = "returned",
    QueryChars = "query_chars",
    ContextChars = "context_chars",
    // Model input tokens of the embedded query, special tokens included.
    QueryTokens = "query_tokens",
);
/// One request's clocks; single-threaded, shared by `&` across the pipeline's closures.
pub struct RecallTimings {
    stages: [Cell<Duration>; STAGES.len()],
    counts: [Cell<u64>; COUNTS.len()],
    pass: Cell<&'static str>,
    caught_up: Cell<bool>,
    // One entry per snapshot cut, in order: (pass, wall, index wait, ok, failed tier).
    cuts: std::cell::RefCell<Vec<Value>>,
    failure_tier: Cell<Option<&'static str>>,
    // Keep the archive failure when Hot lag takes precedence in the response.
    cold_failure: Cell<Option<&'static str>>,
    // A successful response that is knowingly partial: (status, failure class of the missing part).
    incomplete: Cell<Option<(&'static str, &'static str)>>,
    // Additive-phase failure class; the legacy offer and status were kept.
    additive_failed: Cell<Option<&'static str>>,
    // Whole-prompt name index state when it could not propose names (`building`, `busy`).
    name_coverage: Cell<Option<&'static str>>,
    // The latest cut searched a lagging index as last synchronized.
    behind: Cell<bool>,
    // Names-first early pass: a bounded query stood in for a longer prompt, so the
    // semantic route on the full prompt is still pending (its own, later request).
    early: Cell<bool>,
}
impl Default for RecallTimings {
    fn default() -> Self {
        Self {
            stages: std::array::from_fn(|_| Cell::new(Duration::ZERO)),
            counts: std::array::from_fn(|_| Cell::new(0)),
            pass: Cell::new("none"),
            caught_up: Cell::new(false),
            cuts: Default::default(),
            failure_tier: Cell::new(None),
            cold_failure: Cell::new(None),
            incomplete: Cell::new(None),
            additive_failed: Cell::new(None),
            name_coverage: Cell::new(None),
            behind: Cell::new(false),
            early: Cell::new(false),
        }
    }
}
/// A fixed failure class for a recall error. Message text never reaches the log.
pub fn failure_class(error: &memento_core::Error) -> &'static str {
    use memento_core::Error;
    match error {
        Error::Validation(_) => "validation",
        Error::Unavailable(m) => match *m {
            memento_ann::DEADLINE
            | memento_core::store::READ_DEADLINE
            | "Native query encoding deadline expired"
            | "Text passage scoring deadline expired" => "deadline",
            memento_ann::LAGGING => "index_lag",
            "Native query encoding failed" => "encoder",
            "Native model and index are not ready" | "Native embedding runtime is disabled" => {
                "runtime_unready"
            }
            "Semantic search is not ready" => "index_unavailable",
            "Text passage scoring returned invalid logits" => "scorer",
            _ => "unavailable",
        },
        Error::Storage(_) | Error::Io(_) => "storage",
        _ => "other",
    }
}
impl RecallTimings {
    /// Moves this thread's noted nested-stage time into these clocks (`drain` discards it).
    pub fn absorb_notes(&self, drain: bool) {
        NOTES.with(|n| {
            for stage in NESTED {
                let noted = n[*stage as usize].replace(Duration::ZERO);
                if !drain {
                    self.add(*stage, noted);
                }
            }
        });
    }
    pub fn add(&self, stage: Stage, elapsed: Duration) {
        let cell = &self.stages[stage as usize];
        cell.set(cell.get() + elapsed);
    }
    /// Adds the time since `since` and returns now, for back-to-back stages.
    pub fn lap(&self, stage: Stage, since: Instant) -> Instant {
        let now = Instant::now();
        self.add(stage, now - since);
        now
    }
    pub fn count(&self, count: Count, n: usize) {
        let cell = &self.counts[count as usize];
        cell.set(cell.get() + n as u64);
    }
    /// Final cut, as in per-row `explain`: `hot` or `archive`; `none` without vector search.
    pub fn pass(&self, pass: &'static str) {
        self.pass.set(pass);
    }
    /// Records one snapshot cut: its pass, wall time, index wait and outcome.
    pub fn cut(
        &self,
        pass: &'static str,
        wall: Duration,
        wait: &memento_ann::SnapshotTiming,
        ok: bool,
    ) {
        let us = |d: Duration| u64::try_from(d.as_micros()).unwrap_or(u64::MAX);
        let tier = wait.index_failed.then_some("hot");
        if !ok && tier.is_some() {
            self.failure_tier.set(tier);
        }
        self.cuts.borrow_mut().push(json!({
            "pass": pass,
            "wall_us": us(wall),
            "index_us": us(wait.hot_lock + wait.open + wait.hot_sync),
            "ok": ok,
            "failed_tier": tier,
        }));
    }
    /// Marks a returned result as partial.
    pub fn incomplete(&self, status: &'static str, class: &'static str) {
        self.incomplete.set(Some((status, class)));
    }
    /// The archive was not searched in full, or its passages were not read and scored in time:
    /// the result has everything else and whatever was found by then.
    pub fn archive_incomplete(&self, class: &'static str) {
        self.incomplete("archive_incomplete", class);
        self.failure_tier.set(Some("cold"));
    }
    pub fn archive_missing(&self) -> bool {
        self.status() == "archive_incomplete" || self.cold_failure.get().is_some()
    }
    pub fn hot_behind(&self) {
        if self.status() == "archive_incomplete" {
            self.cold_failure.set(self.incomplete_class());
        }
        self.incomplete("index_behind", "index_lag");
        self.failure_tier.set(Some("hot"));
    }
    /// The additive phase failed; the legacy offer and its status stand.
    pub fn additive_failed(&self, class: &'static str) {
        self.additive_failed.set(Some(class));
    }
    /// Whole-prompt names were not proposed: only main's name selection ran.
    pub fn name_coverage(&self, state: &'static str) {
        self.name_coverage.set(Some(state));
    }
    /// Reduced coverage of a returned result, for the response (`None` when full).
    /// Reduced search coverage of a result whose status is unchanged: the whole-prompt name
    /// index not ready (`building`/`busy`) and lexical sources whose bounded scan ended
    /// short of k eligible rows (`lexical_scan_capped`).
    pub fn coverage(&self) -> Option<Value> {
        let mut out = serde_json::Map::new();
        if let Some(state) = self.name_coverage.get() {
            out.insert("name_index".into(), json!(state));
        }
        let capped = self.counts[Count::LexicalScanCapped as usize].get();
        if capped > 0 {
            out.insert("lexical_scan_capped".into(), json!(capped));
        }
        (!out.is_empty()).then_some(Value::Object(out))
    }
    /// The names-first early pass encoded a bounded query instead of the whole prompt.
    pub fn early(&self) {
        self.early.set(true);
    }
    pub fn is_early(&self) -> bool {
        self.early.get()
    }
    /// A partial status set by `incomplete` (a failed or lagging part), if any.
    pub fn failed_part(&self) -> Option<&'static str> {
        self.incomplete.get().map(|(_, class)| class)
    }
    // A failed part outranks the early pass's pending semantic route; both are partial.
    fn partial(&self) -> Option<(&'static str, &'static str)> {
        self.incomplete
            .get()
            .or_else(|| self.early.get().then_some(("semantic_pending", "pending")))
    }
    /// `complete`, or the partial status: set by `incomplete`, else `semantic_pending`
    /// for an early pass.
    pub fn status(&self) -> &'static str {
        self.partial().map_or("complete", |(status, _)| status)
    }
    /// Failure class of the missing part of a partial result.
    pub fn incomplete_class(&self) -> Option<&'static str> {
        self.partial().map(|(_, class)| class)
    }
    pub fn embedding(&self, timing: &memento_embedding::QueryTiming) {
        self.add(Stage::EmbeddingLaneWait, timing.lane_wait);
        self.add(Stage::EmbeddingTokenize, timing.tokenize);
        self.add(Stage::EmbeddingInference, timing.inference);
        self.count(Count::QueryTokens, timing.tokens);
    }
    /// The latest cut searched a lagging index as last synchronized.
    pub fn behind(&self) -> bool {
        self.behind.get()
    }
    pub fn index(&self, wait: &memento_ann::SnapshotTiming) {
        // A new cut replaces the earlier results, including their lag status.
        self.behind.set(wait.behind);
        self.add(Stage::IndexHotLock, wait.hot_lock);
        self.add(Stage::IndexOpen, wait.open);
        self.add(Stage::IndexHotSync, wait.hot_sync);
        if wait.caught_up {
            self.caught_up.set(true);
        }
    }
    /// The HTTP `explain` `timings` object. Request flags are mapped to fixed
    /// values, so unvalidated input never reaches the log.
    /// `json` plus the request's outcome: `failure` is null on success, else a fixed class.
    pub fn json_outcome(
        &self,
        request: &RecallRequest,
        total: Duration,
        error: Option<&memento_core::Error>,
    ) -> Value {
        let mut value = self.json(request, total);
        value["failure"] = json!(error.map(failure_class).or(self.incomplete_class()));
        value["failure_tier"] = json!(self.failure_tier.get().filter(|_| error.is_some() || self.incomplete.get().is_some()));
        if let Some(class) = self.cold_failure.get() {
            value["cold_failure"] = json!(class);
        }
        value["status"] = json!(if error.is_some() { "failed" } else { self.status() });
        value
    }
    pub fn json(&self, request: &RecallRequest, total: Duration) -> Value {
        let us = |d: Duration| json!(u64::try_from(d.as_micros()).unwrap_or(u64::MAX));
        let stages: Map<String, Value> = STAGES
            .iter()
            .zip(&self.stages)
            .map(|(k, v)| ((*k).to_owned(), us(v.get())))
            .collect();
        let counts: Map<String, Value> = COUNTS
            .iter()
            .zip(&self.counts)
            .map(|(k, v)| ((*k).to_owned(), json!(v.get())))
            .collect();
        let effort = match request.effort.as_str() {
            e @ ("cheap" | "normal" | "deep") => e,
            _ => "invalid",
        };
        let scope = match request.scope.as_deref() {
            None => "all",
            Some(s @ ("personal" | "professional")) => s,
            Some(_) => "invalid",
        };
        json!({
            "effort": effort,
            "automatic": request.automatic,
            "early": self.early.get(),
            "limit": request.limit,
            "scope": scope,
            "pass": self.pass.get(),
            "index_caught_up": self.caught_up.get(),
            "total_us": us(total),
            "stages_us": stages,
            "counts": counts,
            "cuts": self.cuts.borrow().clone(),
            "additive": {"failed": self.additive_failed.get()},
            "coverage": self.coverage(),
        })
    }
}
/// Recall timings on stderr, beside the service's other JSON diagnostics.
pub(crate) fn log(timings: &Value, ok: bool) {
    let line = json!({"event":"recall_timing","ok":ok,"timings":timings}).to_string();
    #[cfg(test)]
    LOGGED.lock().unwrap().push(line.clone());
    eprintln!("{line}");
}
#[cfg(test)]
pub(crate) static LOGGED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
