//! Optional published text-passage scorer, separate from multimodal embeddings.
//! Returns raw Identity-activation logits in input order. No cutoff or routing.
use crate::bootstrap::{self, Asset};
use memento_core::{Error, Result};
use memento_maintenance::transport::Transport;
use ort::{
    session::{RunOptions, Session, builder::GraphOptimizationLevel},
    value::Tensor,
};
use std::{
    collections::VecDeque,
    path::Path,
    sync::{Condvar, Mutex, atomic::AtomicBool},
    thread::{self, ThreadId},
    time::{Duration, Instant},
};
use tokenizers::{
    Encoding, PostProcessor, Tokenizer, TruncationDirection, TruncationParams, TruncationStrategy,
};

pub const MODEL_ID: &str = "cross-encoder/mmarco-mMiniLMv2-L12-H384-v1";
pub const MODEL_REVISION: &str = "1427fd652930e4ba29e8149678df786c240d8825";
pub const MAX_CANDIDATES: usize = 10;
const MAX_SEQUENCE_LENGTH: usize = 512;
const ASSETS: &[Asset<'static>] = &[
    Asset {
        path: "onnx/model.onnx",
        url: "https://huggingface.co/cross-encoder/mmarco-mMiniLMv2-L12-H384-v1/resolve/1427fd652930e4ba29e8149678df786c240d8825/onnx/model.onnx",
        bytes: 470883696,
        sha: "3e9a03ed1e966f7c5288dd4230e3d6a9bf5e3a170a06f1f4241c5bca12c6487c",
    },
    Asset {
        path: "tokenizer.json",
        url: "https://huggingface.co/cross-encoder/mmarco-mMiniLMv2-L12-H384-v1/resolve/1427fd652930e4ba29e8149678df786c240d8825/tokenizer.json",
        bytes: 17082660,
        sha: "62c24cdc13d4c9952d63718d6c9fa4c287974249e16b7ade6d5a85e7bbb75626",
    },
    Asset {
        path: "config.json",
        url: "https://huggingface.co/cross-encoder/mmarco-mMiniLMv2-L12-H384-v1/resolve/1427fd652930e4ba29e8149678df786c240d8825/config.json",
        bytes: 891,
        sha: "cc2cfe51aa3fd759d21d21acf5dfd6994aa67a3c9210636d22e143699d336c77",
    },
    Asset {
        path: "tokenizer_config.json",
        url: "https://huggingface.co/cross-encoder/mmarco-mMiniLMv2-L12-H384-v1/resolve/1427fd652930e4ba29e8149678df786c240d8825/tokenizer_config.json",
        bytes: 435,
        sha: "e7fbfbfa6347b4e414c1cee50d142e2c2f9a895dad68b068ae83a8b564c3837e",
    },
    Asset {
        path: "special_tokens_map.json",
        url: "https://huggingface.co/cross-encoder/mmarco-mMiniLMv2-L12-H384-v1/resolve/1427fd652930e4ba29e8149678df786c240d8825/special_tokens_map.json",
        bytes: 239,
        sha: "378eb3bf733eb16e65792d7e3fda5b8a4631387ca04d2015199c4d4f22ae554d",
    },
    Asset {
        path: "README.md",
        url: "https://huggingface.co/cross-encoder/mmarco-mMiniLMv2-L12-H384-v1/resolve/1427fd652930e4ba29e8149678df786c240d8825/README.md",
        bytes: 2278,
        sha: "474736a65d6393a060119a8dc304563af67af4d8d86ccfee4a05dd0df107fc11",
    },
];

/// Prepare only an instance-owned default cache. Explicit external caches are
/// verified by `load` and are never downloaded into or repaired there.
pub fn prepare(transport: &dyn Transport, root: &Path, stop: &AtomicBool) -> Result<()> {
    if std::fs::symlink_metadata(root).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(Error::Validation("Model cache cannot be a symbolic link"));
    }
    for asset in ASSETS {
        bootstrap::ensure(transport, root, asset, stop)?;
    }
    Ok(())
}

fn unavailable() -> Error {
    Error::Unavailable("Text passage scorer is unavailable")
}
fn check(deadline: Instant) -> Result<()> {
    if Instant::now() >= deadline {
        Err(Error::Unavailable("Text passage scoring deadline expired"))
    } else {
        Ok(())
    }
}
fn validate(query: &str, documents: &[&str], deadline: Instant) -> Result<()> {
    check(deadline)?;
    if query.trim().is_empty() || documents.iter().any(|s| s.trim().is_empty()) {
        return Err(Error::Validation(
            "Text passage scoring requires nonempty text",
        ));
    }
    if documents.len() > MAX_CANDIDATES {
        return Err(Error::Validation(
            "Text passage shortlist exceeds ten records",
        ));
    }
    Ok(())
}
fn batch_logits(shape: &[i64], values: &[f32], batch_size: usize) -> Result<Vec<f32>> {
    if shape != [batch_size as i64, 1]
        || values.len() != batch_size
        || values.iter().any(|v| !v.is_finite())
    {
        Err(unavailable())
    } else {
        // Publisher config specifies Identity, not sigmoid/probability.
        Ok(values.to_vec())
    }
}

/// Groups tokenized passages into length-similar micro-batches so short passages
/// are not inflated by an outlier long passage while still amortizing model weight
/// reads across each batch. Returns batches of original document indices.
fn partition_batches(lengths: &[usize]) -> Vec<Vec<usize>> {
    if lengths.is_empty() {
        return Vec::new();
    }
    let mut order: Vec<usize> = (0..lengths.len()).collect();
    order.sort_by_key(|&i| (lengths[i], i));
    let mut batches: Vec<Vec<usize>> = Vec::new();
    let mut current = Vec::new();
    let mut min_len = 0usize;
    for idx in order {
        let len = lengths[idx];
        if current.is_empty() {
            min_len = len;
            current.push(idx);
        } else if len <= min_len.saturating_mul(2) || len.saturating_sub(min_len) <= 32 {
            current.push(idx);
        } else {
            batches.push(std::mem::take(&mut current));
            min_len = len;
            current.push(idx);
        }
    }
    if !current.is_empty() {
        batches.push(current);
    }
    batches
}

// At most ten rows, 512 tokens each. Let an overlapping request run after
// roughly 1,024 padded tokens. Preserve the original width, including masked
// positions. Never make a new singleton (ORT can use different math for it).
const SLICE_TOKENS: usize = 1024;

fn scoring_slices<'a>(
    batches: &'a [Vec<usize>],
    lengths: &[usize],
) -> Vec<(&'a [usize], usize)> {
    let mut slices = Vec::new();
    for batch in batches {
        let width = lengths[*batch.last().unwrap()]; // sorted by partition_batches
        let rows = (SLICE_TOKENS / width).max(2);
        let mut rest = batch.as_slice();
        while rest.len() > rows && rest.len() >= 4 {
            let (slice, tail) = rest.split_at(rows.min(rest.len() - 2));
            slices.push((slice, width));
            rest = tail;
        }
        slices.push((rest, width));
    }
    slices
}

/// Keep arrivals in order even when a long request immediately queues its
/// next slice. A timed-out waiter must leave without blocking its successor.
#[derive(Default)]
struct Turns {
    line: Mutex<(VecDeque<ThreadId>, Vec<usize>)>,
    wake: Condvar,
}

struct Turn<'a>(&'a Turns, usize);
impl Drop for Turn<'_> {
    fn drop(&mut self) {
        if let Ok(mut line) = self.0.line.lock() {
            line.1.push(self.1);
            self.0.wake.notify_all();
        }
    }
}

impl Turns {
    fn enter(&self, deadline: Instant) -> Result<Turn<'_>> {
        let id = thread::current().id();
        let mut line = self.line.lock().map_err(|_| unavailable())?;
        line.0.push_back(id);
        loop {
            if let Err(expired) = check(deadline) {
                line.0.retain(|&waiting| waiting != id);
                self.wake.notify_all();
                return Err(expired);
            }
            if line.0.front() == Some(&id) && !line.1.is_empty() {
                let lane = line.1.pop().unwrap();
                line.0.pop_front();
                self.wake.notify_all();
                return Ok(Turn(self, lane));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            line = self
                .wake
                .wait_timeout(line, left)
                .map_err(|_| unavailable())?
                .0;
        }
    }
}

/// One CPU session (1..=8 intra-op threads, default 1); scores serialize
/// independently of EmbeddingGemma lanes.
pub struct TextReranker {
    tokenizer: Tokenizer,
    pad_token_id: i64,
    sessions: Vec<Mutex<Session>>,
    turns: Turns,
}
impl TextReranker {
    /// Load only pinned local FP32 assets. Performs no network/authority access.
    pub fn load(root: &Path, runtime_library: &Path, threads: usize) -> Result<Self> {
        if !(1..=8).contains(&threads) {
            return Err(Error::Validation(
                "MEMENTO_TEXT_SCORER_THREADS must be 1..8",
            ));
        }
        for asset in ASSETS {
            if !bootstrap::verify(&root.join(asset.path), asset)? {
                return Err(Error::Unavailable(
                    "Pinned text passage model asset is missing",
                ));
            }
        }
        memento_embedding::initialize_runtime(runtime_library).map_err(|_| unavailable())?;
        let mut tokenizer =
            Tokenizer::from_file(root.join("tokenizer.json")).map_err(|_| unavailable())?;
        tokenizer.with_padding(None);
        tokenizer
            .with_truncation(Some(TruncationParams {
                max_length: MAX_SEQUENCE_LENGTH,
                direction: TruncationDirection::Right,
                strategy: TruncationStrategy::LongestFirst,
                stride: 0,
            }))
            .map_err(|_| unavailable())?;
        if tokenizer.get_post_processor().map(|p| p.added_tokens(true)) != Some(4) {
            return Err(unavailable());
        }
        // XLM-RoBERTa / mmarco-mMiniLMv2 pad token is `<pad>` (id 1); attention_mask=0 masks pad positions.
        let pad_token_id = i64::from(tokenizer.token_to_id("<pad>").unwrap_or(1));
        let prepack = std::env::var("MEMENTO_ORT_PREPACK").as_deref() == Ok("1");
        let lanes: usize = std::env::var("TRY_LANES").ok().and_then(|v| v.parse().ok()).unwrap_or(1);
        let mut sessions = Vec::new();
        for _ in 0..lanes {
        let session = Session::builder()
            .map_err(|_| unavailable())?
            .with_intra_threads(threads)
            .map_err(|_| unavailable())?
            .with_inter_threads(1)
            .map_err(|_| unavailable())?
            .with_execution_providers([ort::ep::CPU::default().with_arena_allocator(std::env::var_os("TRY_ARENA").is_some()).build()])
            .map_err(|_| unavailable())?
            .with_optimization_level(GraphOptimizationLevel::Level3)
            .map_err(|_| unavailable())?
            .with_memory_pattern(false)
            .map_err(|_| unavailable())?
            .with_prepacking(prepack)
            .map_err(|_| unavailable())?
            .with_intra_op_spinning(std::env::var_os("TRY_NOSPIN").is_none())
            .map_err(|_| unavailable())?
            .commit_from_file(root.join("onnx/model.onnx"))
            .map_err(|_| unavailable())?;
        let mut inputs: Vec<_> = session.inputs().iter().map(|v| v.name()).collect();
        inputs.sort_unstable();
        if inputs != ["attention_mask", "input_ids"]
            || session.outputs().len() != 1
            || session.outputs()[0].name() != "logits"
        {
            return Err(unavailable());
        }
        sessions.push(Mutex::new(session));
        }
        Ok(Self {
            tokenizer,
            pad_token_id,
            sessions,
            turns: Turns { line: Mutex::new((VecDeque::new(), (0..lanes).collect())), wake: Condvar::new() },
        })
    }

    fn run_batch(
        &self,
        session: &mut Session,
        options: &RunOptions,
        encoded: &[Encoding],
        batch: &[usize],
        max_len: usize,
    ) -> Result<Vec<f32>> {
        let b = batch.len();
        let mut ids = vec![self.pad_token_id; b * max_len];
        let mut mask = vec![0i64; b * max_len];
        for (row, &idx) in batch.iter().enumerate() {
            let item = &encoded[idx];
            let offset = row * max_len;
            for (col, &id) in item.get_ids().iter().enumerate() {
                ids[offset + col] = i64::from(id);
            }
            for (col, &m) in item.get_attention_mask().iter().enumerate() {
                mask[offset + col] = i64::from(m);
            }
        }
        let outputs = session
            .run_with_options(
                ort::inputs![
                    "input_ids" => Tensor::from_array(([b, max_len], ids)).map_err(|_| unavailable())?,
                    "attention_mask" => Tensor::from_array(([b, max_len], mask)).map_err(|_| unavailable())?
                ],
                options,
            )
            .map_err(|_| unavailable())?;
        let (shape, values) = outputs["logits"]
            .try_extract_tensor::<f32>()
            .map_err(|_| unavailable())?;
        batch_logits(shape.as_ref(), values, b)
    }

    /// Raw logits in the supplied order; no sorting, cutoff, category decisions,
    /// or media handling. Caller owns typed routing and the remaining budget.
    /// Checks surround tokenization; ORT inference is terminated at the deadline.
    /// Expiry/failure discards every partial score. A later call gets fresh options.
    /// `lock_wait` receives the time spent waiting for the shared session.
    pub fn score(
        &self,
        query: &str,
        documents: &[&str],
        deadline: Instant,
        lock_wait: &mut Duration,
    ) -> Result<Vec<f32>> {
        validate(query, documents, deadline)?;
        if documents.is_empty() {
            return Ok(Vec::new());
        }
        // Tokenize outside the session lock so concurrent callers do not hold ORT idle.
        let mut encoded = Vec::with_capacity(documents.len());
        for document in documents {
            check(deadline)?;
            // Publisher Transformers example: unmodified query/document pair,
            // add_special_tokens=true, longest_first truncation.
            encoded.push(
                self.tokenizer
                    .encode((query, *document), true)
                    .map_err(|_| unavailable())?,
            );
        }
        check(deadline)?;
        let lengths: Vec<usize> = encoded.iter().map(|e| e.len()).collect();
        let batches = partition_batches(&lengths);

        let rows: Vec<usize> = (0..lengths.len()).collect();
        let slices = if std::env::var_os("TRY_ROWS").is_some() {
            rows.chunks(1).map(|r| (r, lengths[r[0]])).collect()
        } else {
            scoring_slices(&batches, &lengths)
        };
        if std::env::var_os("TRY_LOG").is_some() {
            let padded: usize = slices.iter().map(|(b, w)| b.len() * w).sum();
            let q = self.tokenizer.encode(query, false).map(|e| e.len()).unwrap_or(0); eprintln!("LEN {{\"q\":{q},\"padded\":{padded},\"len\":{lengths:?}}}");
        }
        *lock_wait = Duration::ZERO;
        let result = memento_embedding::run_until(Some(deadline), |options| {
            let mut scores = vec![0.0f32; documents.len()];
            let slice = if std::env::var_os("TRY_FIFO").is_some() { usize::MAX } else { SLICE_TOKENS };
            let mut remaining = slices.as_slice();
            while !remaining.is_empty() {
                let waiting = Instant::now();
                let turn = self.turns.enter(deadline);
                *lock_wait += waiting.elapsed();
                let turn = turn?;
                let mut session = self.sessions[turn.1].lock().map_err(|_| unavailable())?;
                let mut used = 0;
                while let Some(&(batch, max_len)) = remaining.first() {
                    let b = batch.len();
                    if used > 0 && used + b * max_len > slice {
                        break;
                    }
                    used += b * max_len;
                    remaining = &remaining[1..];
                    check(deadline)?;
                    let out = self.run_batch(&mut session, options, &encoded, batch, max_len)?;
                    for (&idx, logit) in batch.iter().zip(out) {
                        scores[idx] = logit;
                    }
                }
            }
            check(deadline)?;
            Ok(scores)
        })
        .map_err(|_| unavailable())?;
        check(deadline)?;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_expiry_oversized_shortlists_and_empty_text() {
        let future = Instant::now() + Duration::from_secs(1);
        assert!(validate("query", &["text"], Instant::now()).is_err());
        assert!(validate("query", &["text"; 11], future).is_err());
        assert!(validate("query", &["  "], future).is_err());
        assert!(validate(" ", &["text"], future).is_err());
        assert!(validate("query", &[], future).is_ok());
    }
    #[test]
    fn preserves_identity_logits_and_rejects_wrong_shape_or_nonfinite_output() {
        assert_eq!(batch_logits(&[1, 1], &[-6.4651623], 1).unwrap(), vec![-6.4651623]);
        assert_eq!(batch_logits(&[2, 1], &[-6.4651623, 5.21], 2).unwrap(), vec![-6.4651623, 5.21]);
        assert!(batch_logits(&[1], &[1.], 1).is_err());
        assert!(batch_logits(&[2, 1], &[1.], 2).is_err());
        assert!(batch_logits(&[1, 1], &[f32::NAN], 1).is_err());
        assert!(batch_logits(&[1, 1], &[f32::INFINITY], 1).is_err());
        assert!(batch_logits(&[1, 1], &[], 1).is_err());
    }
    #[test]
    fn partitions_passages_into_length_similar_micro_batches() {
        // Similar lengths stay in one batch; outlier long passage splits cleanly.
        assert_eq!(partition_batches(&[40, 52, 48, 45]), vec![vec![0, 3, 2, 1]]);
        assert_eq!(
            partition_batches(&[30, 420, 45, 50, 390]),
            vec![vec![0, 2, 3], vec![4, 1]]
        );
        assert!(partition_batches(&[]).is_empty());
    }
    #[test]
    fn slices_keep_padding_indices_and_non_singleton_rows() {
        for count in 1..=MAX_CANDIDATES {
            for width in [37, 128, 160, 255, 256, 257, 511, 512] {
                let mut lengths = vec![width - 11; count];
                lengths[0] = width;
                let batches = partition_batches(&lengths);
                let slices = scoring_slices(&batches, &lengths);
                let mut ids = Vec::new();
                for (batch, padded) in slices {
                    assert_eq!(padded, width);
                    assert!(batch.len() > 1 || count == 1);
                    assert!(batch.len() * padded <= SLICE_TOKENS || batch.len() == 3);
                    ids.extend_from_slice(batch);
                }
                assert_eq!(ids, batches[0]);
            }
        }
    }

    #[test]
    fn scorer_yields_to_waiters_and_removes_timed_out_requests() {
        let turns = Turns { line: Mutex::new((VecDeque::new(), vec![0])), wake: Condvar::new() };
        let until = Instant::now() + Duration::from_secs(5);
        let first = turns.enter(until).unwrap();
        let done = AtomicBool::new(false);
        thread::scope(|scope| {
            scope.spawn(|| {
                assert!(turns.enter(Instant::now() + Duration::from_millis(10)).is_err());
            }).join().unwrap();
            assert_eq!(turns.line.lock().unwrap().0.len(), 0);
            scope.spawn(|| {
                let _turn = turns.enter(until).unwrap();
                done.store(true, std::sync::atomic::Ordering::SeqCst);
            });
            while turns.line.lock().unwrap().0.len() != 1 {
                assert!(Instant::now() < until);
                thread::yield_now();
            }
            drop(first);
            let _second = turns.enter(until).unwrap();
            assert!(done.load(std::sync::atomic::Ordering::SeqCst));
        });
        assert!(turns.line.lock().unwrap().0.is_empty());
    }
    #[test]
    fn incomplete_explicit_cache_fails_without_preparing_or_writing_assets() {
        let dir = tempfile::tempdir().unwrap();
        assert!(TextReranker::load(dir.path(), Path::new("missing-runtime"), 1).is_err());
        for threads in [0, 9] {
            assert!(matches!(
                TextReranker::load(dir.path(), Path::new("missing-runtime"), threads),
                Err(Error::Validation(_))
            ));
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
    #[test]
    #[ignore = "requires explicitly supplied pinned local model assets and ORT; no download"]
    fn pinned_model_slices_preserve_original_batch_scores() {
        let root = std::env::var_os("MEMENTO_TEXT_RERANKER_TEST_ASSETS").unwrap();
        let runtime = std::env::var_os("MEMENTO_ORT_LIBRARY").unwrap();
        let scorer = TextReranker::load(Path::new(&root), Path::new(&runtime), 4).unwrap();
        let passages: Vec<_> = (1..=10)
            .map(|i| format!("Entry {i}. {}", "Berlin population by district. ".repeat(i)))
            .collect();
        for (n, count) in [(20, 9), (68, 10)] {
            let query = "Which district has the most residents? ".repeat(n);
            let docs: Vec<_> = passages[..count].iter().map(String::as_str).collect();
            let encoded: Vec<_> = docs.iter()
                .map(|&doc| scorer.tokenizer.encode((query.as_str(), doc), true).unwrap())
                .collect();
            let lengths: Vec<_> = encoded.iter().map(Encoding::len).collect();
            let batches = partition_batches(&lengths);
            assert!(scoring_slices(&batches, &lengths).len() > batches.len());
            let mut original = vec![0.; count];
            for batch in &batches {
                let logits = scorer.run_batch(
                    &mut scorer.sessions[0].lock().unwrap(),
                    &RunOptions::new().unwrap(),
                    &encoded,
                    batch,
                    lengths[*batch.last().unwrap()],
                ).unwrap();
                for (&i, logit) in batch.iter().zip(logits) {
                    original[i] = logit;
                }
            }
            let deadline = Instant::now() + Duration::from_secs(90);
            let split = scorer.score(&query, &docs, deadline, &mut Duration::default()).unwrap();
            assert_eq!(original, split);
        }
    }

    #[test]
    #[ignore = "requires explicitly supplied pinned local model assets and ORT; no download"]
    fn pinned_model_raw_order_termination_and_recovery() {
        let root =
            std::env::var_os("MEMENTO_TEXT_RERANKER_TEST_ASSETS").expect("explicit test assets");
        let runtime = std::env::var_os("MEMENTO_ORT_LIBRARY").expect("explicit pinned runtime");
        let scorer = TextReranker::load(Path::new(&root), Path::new(&runtime), 1).unwrap();
        let query = "How many people live in Berlin?";
        let documents = [
            "Berlin had a population of 3,520,031 registered inhabitants in an area of 891.82 square \
            kilometers.",
            "New York City is famous for the Metropolitan Museum of Art.",
        ];
        let before = scorer
            .score(
                query,
                &documents,
                Instant::now() + Duration::from_secs(30),
                &mut Duration::default(),
            )
            .unwrap();
        assert_eq!(before.len(), 2);
        assert!(before[0] > before[1]);
        // Exercise real ORT termination without relying on a machine-speed race.
        let encoded = scorer
            .tokenizer
            .encode((query, documents[0]), true)
            .unwrap();
        let n = encoded.len();
        let ids: Vec<i64> = encoded.get_ids().iter().map(|v| i64::from(*v)).collect();
        let mask: Vec<i64> = encoded
            .get_attention_mask()
            .iter()
            .map(|v| i64::from(*v))
            .collect();
        // The shared deadline helper (also used by the query encoder) terminates a real
        // ORT run whose deadline has passed: it fails instead of running to completion.
        {
            let mut session = scorer.sessions[0].lock().unwrap();
            let terminated = memento_embedding::run_until(Some(Instant::now()), |options| {
                session
                    .run_with_options(
                        ort::inputs![
                            "input_ids" => Tensor::from_array(([1, n], ids.clone())).unwrap(),
                            "attention_mask" => Tensor::from_array(([1, n], mask.clone())).unwrap()
                        ],
                        options,
                    )
                    .is_err()
            })
            .unwrap();
            assert!(terminated, "an expired deadline must terminate the ORT run");
            // A future deadline leaves the run alone, and fresh options per call mean the
            // earlier termination never reaches it.
            let completed = memento_embedding::run_until(
                Some(Instant::now() + Duration::from_secs(30)),
                |options| {
                    session
                        .run_with_options(
                            ort::inputs![
                                "input_ids" => Tensor::from_array(([1, n], ids)).unwrap(),
                                "attention_mask" => Tensor::from_array(([1, n], mask)).unwrap()
                            ],
                            options,
                        )
                        .is_ok()
                },
            )
            .unwrap();
            assert!(completed, "a run inside its deadline must complete");
        }
        assert!(
            scorer
                .score(query, &documents, Instant::now(), &mut Duration::default())
                .is_err()
        );
        let after = scorer
            .score(
                query,
                &documents,
                Instant::now() + Duration::from_secs(30),
                &mut Duration::default(),
            )
            .unwrap();
        assert_eq!(before, after);
    }
    #[test]
    #[ignore = "requires explicitly supplied pinned local model assets and ORT; no download"]
    fn pinned_model_threads_keep_scores() {
        let root =
            std::env::var_os("MEMENTO_TEXT_RERANKER_TEST_ASSETS").expect("explicit test assets");
        let runtime = std::env::var_os("MEMENTO_ORT_LIBRARY").expect("explicit pinned runtime");
        let long =
            "Memento keeps raw history and consolidates durable facts overnight. ".repeat(60);
        let queries = [
            "How many people live in Berlin?",
            "which loops does the owner still need to close",
            long.as_str(),
        ];
        let documents: Vec<String> = (0..10)
            .map(|i| {
                format!(
                    "Passage {i}: {}",
                    "Berlin population registry and open loop evidence notes. ".repeat(1 + i * 4)
                )
            })
            .collect();
        let documents: Vec<&str> = documents.iter().map(String::as_str).collect();
        let deadline = || Instant::now() + Duration::from_secs(120);
        let one = TextReranker::load(Path::new(&root), Path::new(&runtime), 1).unwrap();
        for threads in [2, 4] {
            let many = TextReranker::load(Path::new(&root), Path::new(&runtime), threads).unwrap();
            for query in queries {
                let started = Instant::now();
                let a = one
                    .score(query, &documents, deadline(), &mut Duration::default())
                    .unwrap();
                let single = started.elapsed();
                let started = Instant::now();
                let b = many
                    .score(query, &documents, deadline(), &mut Duration::default())
                    .unwrap();
                let parallel = started.elapsed();
                let diff = a
                    .iter()
                    .zip(&b)
                    .map(|(x, y)| (x - y).abs())
                    .fold(0f32, f32::max);
                let order = |v: &[f32]| {
                    let mut i: Vec<usize> = (0..v.len()).collect();
                    i.sort_by(|x, y| v[*y].total_cmp(&v[*x]));
                    i
                };
                eprintln!(
                    "threads={threads} query_chars={} max_diff={diff:e} one={single:?} many={parallel:?}",
                    query.len()
                );
                assert!(diff < 1e-4);
                assert_eq!(order(&a), order(&b));
            }
        }
    }
}
#[cfg(test)]
mod bench {
    use super::*;
    #[test]
    #[ignore]
    fn burst_bench() {
        let root = std::env::var_os("MEMENTO_TEXT_RERANKER_TEST_ASSETS").unwrap();
        let runtime = std::env::var_os("MEMENTO_ORT_LIBRARY").unwrap();
        let threads = std::env::var("ST").unwrap().parse().unwrap();
        let scorer = TextReranker::load(Path::new(&root), Path::new(&runtime), threads).unwrap();
        let words = "Berlin population by district registry open loop evidence notes and the owner decided to keep it ";
        let query = |i: usize| format!("Request {i}: {}", words.repeat(8));
        let docs = |i: usize| -> Vec<String> { (0..10).map(|k| format!("Passage {i} {k}. {}", words.repeat([4, 7, 9, 11, 13, 14, 16, 18, 20, 22][k]))).collect() };
        for burst in std::env::var("BU").unwrap_or("1 1 3 4 6".into()).split(' ').map(|b| b.parse::<usize>().unwrap()) {
            let mut all = Vec::new();
            let rounds = if burst == 1 { 3 } else { 2 };
            let cpu = cpu();
            for r in 0..rounds {
                let at = Instant::now();
                let mut took: Vec<f64> = std::thread::scope(|s| {
                    let hs: Vec<_> = (0..burst).map(|i| { let (q, d, scorer) = (query(i + r * 10), docs(i + r * 10), &scorer); s.spawn(move || {
                        let d: Vec<&str> = d.iter().map(String::as_str).collect();
                        scorer.score(&q, &d, Instant::now() + Duration::from_secs(60), &mut Duration::ZERO).unwrap(); at.elapsed().as_secs_f64() }) }).collect();
                    hs.into_iter().map(|h| h.join().unwrap()).collect()
                });
                took.sort_by(f64::total_cmp);
                all.push(took);
            }
            let mean: Vec<String> = (0..burst).map(|k| format!("{:.2}", all.iter().map(|t| t[k]).sum::<f64>() / rounds as f64)).collect();
            println!("B lanes {} threads {threads} fifo {} burst {burst}: {} | cpu s each {:.2}", scorer.sessions.len(), std::env::var_os("TRY_FIFO").is_some(), mean.join(" "), (self::cpu() - cpu) / (rounds * burst) as f64);
        }
    }
    fn cpu() -> f64 {
        let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
        let f: Vec<&str> = stat.rsplit(')').next().unwrap().split_whitespace().collect();
        (f[11].parse::<f64>().unwrap() + f[12].parse::<f64>().unwrap()) / 100.
    }
}
