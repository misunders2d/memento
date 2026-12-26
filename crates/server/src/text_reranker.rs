//! Optional published text-passage scorer, separate from multimodal embeddings.
//! Returns raw Identity-activation logits in input order. No cutoff or routing.
use crate::{
    bootstrap::{self, Asset},
    onnx_weights,
};
use memento_core::{Error, Result};
use memento_maintenance::transport::Transport;
use ort::{
    session::{RunOptions, Session, builder::GraphOptimizationLevel},
    value::{DynValue, Tensor},
};
use std::{
    collections::BTreeSet,
    path::Path,
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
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
fn logit(shape: &[i64], values: &[f32]) -> Result<f32> {
    match (shape, values) {
        // Publisher config specifies Identity, not sigmoid/probability.
        ([1, 1], &[value]) if value.is_finite() => Ok(value),
        _ => Err(unavailable()),
    }
}

/// Request and passage. The oldest request comes first, so of several requests the first is
/// done early instead of all of them late.
type Turn = (u64, usize);
/// The scoring sessions nobody uses now, and the passages that wait for one. A request that
/// gives up leaves nothing behind.
struct Lanes<T> {
    state: Mutex<(Vec<T>, BTreeSet<Turn>)>,
    wake: Condvar,
    requests: AtomicU64,
}
impl<T> Lanes<T> {
    fn new(sessions: Vec<T>) -> Self {
        Self {
            state: Mutex::new((sessions, BTreeSet::new())),
            wake: Condvar::new(),
            requests: AtomicU64::new(0),
        }
    }
    /// Runs `work` with a session of its own, or gives up at `deadline`.
    fn with<R>(
        &self,
        turn: Turn,
        deadline: Instant,
        work: impl FnOnce(&mut T) -> Result<R>,
    ) -> Result<R> {
        let mut state = self.state.lock().map_err(|_| unavailable())?;
        state.1.insert(turn);
        let session = loop {
            if let Err(expired) = check(deadline) {
                state.1.remove(&turn);
                self.wake.notify_all();
                return Err(expired);
            }
            if state.1.first() == Some(&turn)
                && let Some(session) = state.0.pop()
            {
                state.1.remove(&turn);
                self.wake.notify_all();
                break session;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            state = self.wake.wait_timeout(state, left).map_err(|_| unavailable())?.0;
        };
        drop(state);
        let mut held = Held { lanes: self, session: Some(session) };
        work(held.session.as_mut().ok_or_else(unavailable)?)
    }
}
/// Gives the session back however the work with it ends.
struct Held<'a, T> {
    lanes: &'a Lanes<T>,
    session: Option<T>,
}
impl<T> Drop for Held<'_, T> {
    fn drop(&mut self) {
        // Nothing can panic while the state is locked, so it is never half changed.
        let mut state = self.lanes.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        state.0.extend(self.session.take());
        self.lanes.wake.notify_all();
    }
}

/// Scores each passage by itself in the next free session. The sessions share one copy of the
/// weights, so one more costs a few megabytes, not another model.
pub struct TextReranker {
    tokenizer: Tokenizer,
    lanes: Lanes<Session>,
    count: usize,
}
fn session(
    model: &Path,
    weights: &[(String, Arc<DynValue>)],
    threads: usize,
    prepack: bool,
) -> Option<Session> {
    let mut builder = Session::builder()
        .ok()?
        .with_intra_threads(threads)
        .ok()?
        .with_inter_threads(1)
        .ok()?
        .with_execution_providers([ort::ep::CPU::default().with_arena_allocator(false).build()])
        .ok()?
        .with_optimization_level(GraphOptimizationLevel::Level3)
        .ok()?
        .with_memory_pattern(false)
        .ok()?
        .with_prepacking(prepack)
        .ok()?;
    for (name, value) in weights {
        builder = builder.with_initializer(name, value.clone()).ok()?;
    }
    let session = builder.commit_from_file(model).ok()?;
    let mut inputs: Vec<_> = session.inputs().iter().map(|v| v.name()).collect();
    inputs.sort_unstable();
    let known = inputs == ["attention_mask", "input_ids"]
        && session.outputs().len() == 1
        && session.outputs()[0].name() == "logits";
    known.then_some(session)
}
impl TextReranker {
    /// Load only pinned local FP32 assets. Performs no network/authority access.
    /// `lanes` passages are scored at a time, each on `threads` threads.
    pub fn load(root: &Path, runtime_library: &Path, lanes: usize, threads: usize) -> Result<Self> {
        if !(1..=8).contains(&threads) || !(1..=8).contains(&lanes) {
            return Err(Error::Validation(
                "MEMENTO_TEXT_SCORER_LANES and MEMENTO_TEXT_SCORER_THREADS must be 1..8",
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
        let prepack = std::env::var("MEMENTO_ORT_PREPACK").as_deref() == Ok("1");
        let model = root.join("onnx/model.onnx");
        let weights = if lanes > 1 { onnx_weights::read(&model)? } else { Vec::new() };
        let sessions = (0..lanes)
            .map(|_| session(&model, &weights, threads, prepack).ok_or_else(unavailable))
            .collect::<Result<_>>()?;
        Ok(Self {
            tokenizer,
            lanes: Lanes::new(sessions),
            count: lanes,
        })
    }

    /// Scores one pair at its own length. Padding pairs to a common length costs the
    /// padded tokens too, and more threads per pair cost processor time that a burst of recalls
    /// does not have.
    fn run(session: &mut Session, options: &RunOptions, pair: &Encoding) -> Result<f32> {
        let input = |values: &[u32]| {
            let values: Vec<i64> = values.iter().map(|&v| i64::from(v)).collect();
            Tensor::from_array(([1, values.len()], values)).map_err(|_| unavailable())
        };
        let outputs = session
            .run_with_options(
                ort::inputs![
                    "input_ids" => input(pair.get_ids())?,
                    "attention_mask" => input(pair.get_attention_mask())?
                ],
                options,
            )
            .map_err(|_| unavailable())?;
        let (shape, values) = outputs["logits"]
            .try_extract_tensor::<f32>()
            .map_err(|_| unavailable())?;
        logit(shape.as_ref(), values)
    }

    /// Raw logits in the supplied order; no sorting, cutoff, category decisions,
    /// or media handling. Caller owns typed routing and the remaining budget.
    /// Checks surround tokenization; ORT inference is terminated at the deadline.
    /// Expiry/failure discards every partial score. A later call gets fresh options.
    /// `lock_wait` receives the time until the first session was free for this request.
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
        *lock_wait = Duration::ZERO;
        let request = self.lanes.requests.fetch_add(1, Ordering::Relaxed);
        let (at, waited) = (Instant::now(), OnceLock::new());
        let (next, failed) = (AtomicUsize::new(0), AtomicBool::new(false));
        let result = memento_embedding::run_until(Some(deadline), |options| {
            let part = || {
                let mut scored = Vec::new();
                while let i = next.fetch_add(1, Ordering::Relaxed)
                    && let Some(pair) = encoded.get(i)
                {
                    let score = self.lanes.with((request, i), deadline, |session| {
                        waited.get_or_init(|| at.elapsed());
                        if failed.load(Ordering::Relaxed) {
                            return Err(unavailable());
                        }
                        // Known before the next in line gets this session.
                        Self::run(session, options, pair).inspect_err(|_| failed.store(true, Ordering::Relaxed))
                    });
                    if score.is_err() {
                        // No score is of use without the others, also of those still in line.
                        failed.store(true, Ordering::Relaxed);
                        next.store(encoded.len(), Ordering::Relaxed);
                    }
                    scored.push((i, score?));
                }
                Ok::<_, Error>(scored)
            };
            let scored = thread::scope(|scope| {
                // Without another thread this one scores the passages alone.
                let others: Vec<_> = (1..self.count.min(encoded.len()))
                    .filter_map(|_| thread::Builder::new().spawn_scoped(scope, part).ok())
                    .collect();
                let mut scored = part()?;
                for other in others {
                    scored.extend(other.join().map_err(|_| unavailable())??);
                }
                Ok::<_, Error>(scored)
            })?;
            let mut scores = vec![0.; encoded.len()];
            for (i, score) in scored {
                scores[i] = score;
            }
            Ok(scores)
        });
        *lock_wait = waited.into_inner().unwrap_or_else(|| at.elapsed());
        let result = result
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
    fn preserves_identity_logit_and_rejects_wrong_shape_or_nonfinite_output() {
        assert_eq!(logit(&[1, 1], &[-6.4651623]).unwrap(), -6.4651623);
        assert!(logit(&[1], &[1.]).is_err());
        assert!(logit(&[2, 1], &[1., 2.]).is_err());
        assert!(logit(&[1, 1], &[f32::NAN]).is_err());
        assert!(logit(&[1, 1], &[f32::INFINITY]).is_err());
        assert!(logit(&[1, 1], &[]).is_err());
    }

    #[test]
    fn sessions_go_to_the_oldest_request_and_a_timed_out_one_leaves_the_line() {
        let lanes = Lanes::new(vec![0]);
        let until = Instant::now() + Duration::from_secs(5);
        let order = Mutex::new(Vec::new());
        thread::scope(|scope| {
            let hold = |_: &mut i32| {
                let soon = Instant::now() + Duration::from_millis(10);
                assert!(lanes.with((0, 0), soon, |_| Ok(())).is_err());
                // The younger request asks first; the older one is served first.
                for (waiting, request) in [(1, 9), (2, 3)] {
                    let (lanes, order) = (&lanes, &order);
                    scope.spawn(move || {
                        lanes.with((request, 0), until, |_| {
                            order.lock().unwrap().push(request);
                            Ok(())
                        })
                    });
                    while lanes.state.lock().unwrap().1.len() != waiting {
                        assert!(Instant::now() < until);
                        thread::yield_now();
                    }
                }
                Ok(())
            };
            lanes.with((1, 0), until, hold).unwrap();
        });
        assert_eq!(order.into_inner().unwrap(), [3, 9]);
        assert!(lanes.state.lock().unwrap().1.is_empty());
        // A failed run gives its session back.
        assert!(lanes.with((1, 0), until, |_| Err::<(), _>(unavailable())).is_err());
        let panics = || lanes.with((2, 0), until, |_| -> Result<()> { panic!("inside a run") });
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(panics)).is_err());
        assert!(lanes.with((3, 0), until, |_| Ok(())).is_ok());
    }
    #[test]
    fn incomplete_explicit_cache_fails_without_preparing_or_writing_assets() {
        let dir = tempfile::tempdir().unwrap();
        assert!(TextReranker::load(dir.path(), Path::new("missing-runtime"), 1, 1).is_err());
        for (lanes, threads) in [(1, 0), (1, 9), (0, 1), (9, 1)] {
            assert!(matches!(
                TextReranker::load(dir.path(), Path::new("missing-runtime"), lanes, threads),
                Err(Error::Validation(_))
            ));
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
    #[test]
    #[ignore = "requires explicitly supplied pinned local model assets and ORT; no download"]
    fn pinned_model_pairs_score_as_in_one_padded_batch() {
        let root = std::env::var_os("MEMENTO_TEXT_RERANKER_TEST_ASSETS").unwrap();
        let runtime = std::env::var_os("MEMENTO_ORT_LIBRARY").unwrap();
        let scorer = TextReranker::load(Path::new(&root), Path::new(&runtime), 6, 1).unwrap();
        let passages: Vec<_> = (1..=10)
            .map(|i| format!("Entry {i}. {}", "Berlin population by district. ".repeat(i)))
            .collect();
        let docs: Vec<_> = passages.iter().map(String::as_str).collect();
        for n in [1, 20, 68] {
            let query = "Which district has the most residents? ".repeat(n);
            let pairs: Vec<_> = docs
                .iter()
                .map(|&doc| scorer.tokenizer.encode((query.as_str(), doc), true).unwrap())
                .collect();
            let width = pairs.iter().map(Encoding::len).max().unwrap();
            let padded = |values: fn(&Encoding) -> &[u32], pad: i64| {
                let rows = pairs.iter().flat_map(|pair| {
                    let row = values(pair).iter().map(|&v| i64::from(v));
                    row.chain(std::iter::repeat(pad)).take(width)
                });
                Tensor::from_array(([docs.len(), width], rows.collect::<Vec<_>>())).unwrap()
            };
            let mut session = scorer.lanes.state.lock().unwrap().0.pop().unwrap();
            let outputs = session
                .run(ort::inputs![
                    "input_ids" => padded(Encoding::get_ids, 1),
                    "attention_mask" => padded(Encoding::get_attention_mask, 0)
                ])
                .unwrap();
            let batch = outputs["logits"].try_extract_tensor::<f32>().unwrap().1.to_vec();
            drop(outputs);
            scorer.lanes.state.lock().unwrap().0.push(session);
            let deadline = Instant::now() + Duration::from_secs(90);
            let single = scorer.score(&query, &docs, deadline, &mut Duration::default()).unwrap();
            let apart = batch.iter().zip(&single).map(|(a, b)| (a - b).abs()).fold(0f32, f32::max);
            eprintln!("width {width}: largest difference {apart:e}");
            assert!(apart < 1e-4, "{batch:?} {single:?}");
        }
    }

    #[test]
    #[ignore = "requires explicitly supplied pinned local model assets and ORT; no download"]
    fn pinned_model_raw_order_termination_and_recovery() {
        let root =
            std::env::var_os("MEMENTO_TEXT_RERANKER_TEST_ASSETS").expect("explicit test assets");
        let runtime = std::env::var_os("MEMENTO_ORT_LIBRARY").expect("explicit pinned runtime");
        let scorer = TextReranker::load(Path::new(&root), Path::new(&runtime), 1, 1).unwrap();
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
        // The shared deadline helper (also used by the query encoder) terminates a real
        // ORT run whose deadline has passed: it fails instead of running to completion.
        {
            let mut session = scorer.lanes.state.lock().unwrap();
            let mut run = |until| {
                memento_embedding::run_until(Some(until), |options| {
                    TextReranker::run(&mut session.0[0], options, &encoded).is_ok()
                })
                .unwrap()
            };
            assert!(!run(Instant::now()), "an expired deadline must terminate the ORT run");
            // A future deadline leaves the run alone, and fresh options per call mean the
            // earlier termination never reaches it.
            let completed = run(Instant::now() + Duration::from_secs(30));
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
    fn pinned_model_lanes_and_threads_keep_scores() {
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
        let one = TextReranker::load(Path::new(&root), Path::new(&runtime), 1, 1).unwrap();
        for (lanes, threads) in [(1, 4), (2, 3), (6, 1)] {
            let many = TextReranker::load(Path::new(&root), Path::new(&runtime), lanes, threads).unwrap();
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
