use crate::{
    validation, AudioInput, Error, ImageInput, Preprocessor, Result, TextChunk, TextInput,
    DIMENSIONS, MODEL_REVISION,
};
use memmap2::{Mmap, MmapOptions};
use ort::{
    session::{builder::GraphOptimizationLevel, RunOptions, Session},
    value::Tensor,
};
use sha2::{Digest, Sha256};
use std::{
    borrow::Cow,
    ffi::{c_char, CStr},
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

const GRAPH_FILES: [(&str, &str, &str, u64); 3] = [
    (
        "model",
        "bc47de15f81208a5c99e5ab10f746d5e33b51ea228b7dc0bef9c133a94f1c1c3",
        "9fd452bfc6916e5a92f080f8dada35598ca4512b21c65897d4c5974d5f9630a2",
        1084170240,
    ),
    (
        "vision_encoder",
        "a3fb44f8b5b152cfee6afe16e2cd69e774b7e1d3b822d1db1190ddf7b08b575e",
        "ca8d28c99feb8129618f141978a27adae25090e0dadb68a30c235e191c01e37e",
        671026176,
    ),
    (
        "audio_encoder",
        "e0a62590c49949fe0b1410f5dc52c92a185abb4c4e69e2c50a4e316103fdbc09",
        "6943b910d1d1e9b5dffd4ccad63f61aa308ad10b70ed128bb61886b119da1e3a",
        1172750848,
    ),
];
const RUNTIME_SHA256: &str = "469849977cb60744ea160927e1a3a0643fd4c55c0aff743251c6d293402e334e";
static ACTIVE_RUNTIME: Mutex<Option<PathBuf>> = Mutex::new(None);

#[derive(Clone, Debug)]
pub struct ModelConfig {
    /// Immutable export root containing onnx/*.onnx and *.onnx_data.
    pub model_dir: PathBuf,
    pub runtime_library: PathBuf,
    pub revision: String,
    /// Defaults to model_dir/tokenizer.json; useful for existing pinned caches.
    pub tokenizer_path: Option<PathBuf>,
    /// Defaults to model_dir/onnx; supports separately mounted small graphs.
    pub graph_dir: Option<PathBuf>,
    /// ORT intra-op threads for the background text session only (indexing).
    pub background_text_threads: usize,
    /// ORT intra-op threads for foreground query encoding sessions (1..=8, default 1).
    pub query_text_threads: usize,
    /// Enable ORT weight prepacking (faster CPU GEMM, uses extra RAM per session).
    pub ort_prepack: bool,
    /// Reserve a session for short queries when the service has spare CPU capacity.
    pub parallel_query_encoding: bool,
}

impl ModelConfig {
    pub fn new(model_dir: impl Into<PathBuf>, runtime_library: impl Into<PathBuf>) -> Self {
        Self {
            model_dir: model_dir.into(),
            runtime_library: runtime_library.into(),
            revision: MODEL_REVISION.into(),
            tokenizer_path: None,
            graph_dir: None,
            background_text_threads: 1,
            query_text_threads: 1,
            ort_prepack: false,
            parallel_query_encoding: false,
        }
    }
}

pub(crate) fn verify_path(path: &Path, expected: &str) -> Result<()> {
    let mut file = File::open(path)?;
    verify_reader(&mut file, expected)
}
fn verify_reader(file: &mut File, expected: &str) -> Result<()> {
    let mut hash = Sha256::new();
    let mut buffer = vec![0_u8; 4 * 1024 * 1024];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    if format!("{:x}", hash.finalize()) != expected {
        return Err(Error::InvalidAssets("asset checksum mismatch".into()));
    }
    Ok(())
}

struct Mapping {
    map: Mmap,
    _file: File,
}
struct Assets {
    mappings: Vec<Mapping>,
    graph_dir: PathBuf,
}

impl Assets {
    fn load(config: &ModelConfig) -> Result<Self> {
        if config.revision != MODEL_REVISION {
            return Err(Error::InvalidAssets("unsupported model revision".into()));
        }
        let graph_dir = config
            .graph_dir
            .clone()
            .unwrap_or_else(|| config.model_dir.join("onnx"));
        Self::load_files(&config.model_dir, graph_dir, &GRAPH_FILES)
    }
    fn load_files(
        model_dir: &Path,
        graph_dir: PathBuf,
        files: &[(&str, &str, &str, u64); 3],
    ) -> Result<Self> {
        // One auxiliary worker plus this caller bound verification to two jobs.
        // Both results are joined before errors escape, so partial maps/files drop.
        let mappings = std::thread::scope(|scope| -> Result<Vec<Mapping>> {
            let first = std::thread::Builder::new().spawn_scoped(scope, || {
                files[..2]
                    .iter()
                    .map(|spec| Self::mapping(model_dir, &graph_dir, *spec))
                    .collect::<Result<Vec<_>>>()
            })?;
            let last = Self::mapping(model_dir, &graph_dir, files[2]);
            let mut mappings = first
                .join()
                .map_err(|_| Error::InvalidAssets("asset verification worker failed".into()))??;
            mappings.push(last?);
            Ok(mappings)
        })?;
        Ok(Self {
            mappings,
            graph_dir,
        })
    }
    fn mapping(
        model_dir: &Path,
        graph_dir: &Path,
        (name, graph_sha, weight_sha, bytes): (&str, &str, &str, u64),
    ) -> Result<Mapping> {
        verify_path(&graph_dir.join(format!("{name}.onnx")), graph_sha)?;
        let mut file = File::open(model_dir.join("onnx").join(format!("{name}.onnx_data")))?;
        if file.metadata()?.len() != bytes {
            return Err(Error::InvalidAssets("weight file size mismatch".into()));
        }
        verify_reader(&mut file, weight_sha)?;
        // SAFETY: caller supplies immutable pinned assets. The readonly map
        // and its file owner are retained until every SessionSet is dropped.
        let map = unsafe { MmapOptions::new().map(&file)? };
        Ok(Mapping { map, _file: file })
    }
}

#[repr(C)]
struct ApiBase {
    get_api: unsafe extern "C" fn(u32) -> *const std::ffi::c_void,
    get_version_string: unsafe extern "C" fn() -> *const c_char,
}

/// Share the unchanged, checksum-pinned ONNX runtime with auxiliary local models.
/// This initializes no EmbeddingGemma sessions and changes no encoder settings.
pub fn initialize_runtime(path: &Path) -> Result<()> {
    let canonical = path.canonicalize()?;
    let mut active = ACTIVE_RUNTIME.lock().map_err(|_| Error::PoisonedLane)?;
    if let Some(current) = active.as_ref() {
        if *current != canonical {
            return Err(Error::InvalidAssets(
                "another runtime library is already active".into(),
            ));
        }
        return Ok(());
    }
    verify_path(&canonical, RUNTIME_SHA256)?;
    // Verify actual DLL version before asking the Rust binding to initialize it.
    unsafe {
        let library = libloading::Library::new(&canonical)
            .map_err(|e| Error::InvalidAssets(e.to_string()))?;
        let get_base: libloading::Symbol<unsafe extern "C" fn() -> *const ApiBase> = library
            .get(b"OrtGetApiBase\0")
            .map_err(|e| Error::InvalidAssets(e.to_string()))?;
        let base = get_base();
        if base.is_null() {
            return Err(Error::InvalidAssets("missing ORT API".into()));
        }
        let version = CStr::from_ptr(((*base).get_version_string)())
            .to_str()
            .map_err(|_| Error::InvalidAssets("invalid runtime version".into()))?;
        if version != "1.31.0" {
            return Err(Error::InvalidAssets("ORT1.31.0 is required".into()));
        }
    }
    if !ort::init_from(&canonical)?
        .with_name("memento-embedding")
        .commit()
    {
        return Err(Error::InvalidAssets(
            "ORT was initialized outside this pinned model owner".into(),
        ));
    }
    *active = Some(canonical);
    Ok(())
}

// Rust drops fields in declaration order. All sessions are destroyed before
// their last Arc<Assets>, including on load failure. No ORT values are exposed
// by this module, so no borrowed-weight tensor can outlive its owning SessionSet.
// J7: the foreground set loads only the text session (query encoding never uses media
// encoders); the background set keeps all three, so media stays background-only.
struct SessionSet {
    text: Session,
    vision: Option<Session>,
    audio: Option<Session>,
    _assets: Arc<Assets>,
}

impl SessionSet {
    fn load(assets: Arc<Assets>, text_threads: usize, media: bool, prepack: bool) -> Result<Self> {
        let text = Self::session(&assets, 0, text_threads, prepack)?;
        let vision = media
            .then(|| Self::session(&assets, 1, 1, false))
            .transpose()?;
        let audio = media
            .then(|| Self::session(&assets, 2, 1, false))
            .transpose()?;
        Ok(Self {
            text,
            vision,
            audio,
            _assets: assets,
        })
    }
    fn media(session: &mut Option<Session>) -> Result<&mut Session> {
        session
            .as_mut()
            .ok_or(Error::InvalidInput("media encoding runs on the background lane only"))
    }
    fn session(assets: &Assets, index: usize, threads: usize, prepack: bool) -> Result<Session> {
        let name = GRAPH_FILES[index].0;
        // SAFETY: this lifetime extension is private to the SessionSet owner.
        // Assets are immutable and Arc-held after all three sessions; session
        // drop precedes unmapping. The temporary builder never escapes. On any
        // error its caller still owns Assets while partial sessions are dropped.
        let buffer: &'static [u8] =
            unsafe { std::mem::transmute::<&[u8], &'static [u8]>(&assets.mappings[index].map[..]) };
        Ok(Session::builder()?
            .with_intra_threads(threads)?
            .with_inter_threads(1)?
            // Variable-length inputs should not pin peak scratch space in every session.
            .with_execution_providers([ort::ep::CPU::default()
                .with_arena_allocator(std::env::var_os("TRY_EARENA").is_some())
                .build()])?
            .with_optimization_level(GraphOptimizationLevel::Level3)?
            .with_memory_pattern(false)?
            .with_prepacking(prepack)?
            .with_intra_op_spinning(std::env::var_os("TRY_NOSPIN").is_none())?
            .with_config_entry(
                "session.use_external_initializer_file_buffers_directly",
                "1",
            )?
            .with_external_initializer_file_in_memory(
                format!("{name}.onnx_data"),
                Cow::Borrowed(buffer),
            )?
            .commit_from_file(assets.graph_dir.join(format!("{name}.onnx")))?)
    }
    fn text(&mut self, input: TextInput) -> Result<[f32; DIMENSIONS]> {
        self.run(input, empty_features()?, empty_features()?, None)
    }
    /// Text inference run with `options`, so a deadline alarm can terminate it.
    fn text_with(&mut self, input: TextInput, options: &RunOptions) -> Result<[f32; DIMENSIONS]> {
        self.run(input, empty_features()?, empty_features()?, Some(options))
    }
    fn image(&mut self, image: ImageInput) -> Result<[f32; DIMENSIONS]> {
        let ids = image.text_input();
        let outputs = Self::media(&mut self.vision)?.run(ort::inputs![
            "pixel_values"=>Tensor::from_array(([1,image.max_patches,768],image.pixels))?,
            "pixel_position_ids"=>Tensor::from_array(([1,image.max_patches,2],image.position_ids))?
        ])?;
        let (shape, features) = outputs["image_features"].try_extract_tensor::<f32>()?;
        if shape.as_ref() != [image.soft_tokens as i64, 512] {
            return Err(Error::InvalidVector);
        }
        let features = Tensor::from_array(([image.soft_tokens, 512], features.to_vec()))?;
        drop(outputs);
        self.run(ids, features, empty_features()?, None)
    }
    fn audio(&mut self, audio: AudioInput) -> Result<[f32; DIMENSIONS]> {
        let ids = audio.text_input();
        let outputs = Self::media(&mut self.audio)?.run(ort::inputs![
            "input_features"=>Tensor::from_array(([1,audio.frames,128],audio.features))?,
            "input_features_mask"=>Tensor::from_array(([1,audio.frames],audio.frame_mask))?
        ])?;
        let (shape, features) = outputs["audio_features"].try_extract_tensor::<f32>()?;
        if shape.as_ref() != [audio.soft_tokens as i64, 512] {
            return Err(Error::InvalidVector);
        }
        let features = Tensor::from_array(([audio.soft_tokens, 512], features.to_vec()))?;
        drop(outputs);
        self.run(ids, empty_features()?, features, None)
    }
    fn run(
        &mut self,
        input: TextInput,
        image: Tensor<f32>,
        audio: Tensor<f32>,
        options: Option<&RunOptions>,
    ) -> Result<[f32; DIMENSIONS]> {
        if input.input_ids.len() != input.attention_mask.len() {
            return Err(Error::InvalidInput("token/mask lengths differ"));
        }
        let count = input.input_ids.len();
        let inputs = ort::inputs![
            "input_ids"=>Tensor::from_array(([1,count],input.input_ids))?,
            "attention_mask"=>Tensor::from_array(([1,count],input.attention_mask))?,
            "image_features"=>image,"video_features"=>empty_features()?,"audio_features"=>audio
        ];
        let outputs = match options {
            Some(options) => self.text.run_with_options(inputs, options)?,
            None => self.text.run(inputs)?,
        };
        let (_, values) = outputs["sentence_embedding"].try_extract_tensor::<f32>()?;
        validation::normalize(values)
    }
}

fn empty_features() -> Result<Tensor<f32>> {
    Ok(Tensor::from_array(([0, 512], Vec::<f32>::new()))?)
}
struct Lane<T> {
    inner: Mutex<T>,
    wait: Mutex<()>,
    wake: Condvar,
}

impl<T> Lane<T> {
    fn new(value: T) -> Self {
        Self {
            inner: Mutex::new(value),
            wait: Mutex::new(()),
            wake: Condvar::new(),
        }
    }
    fn admit(&self, deadline: Option<Instant>) -> Result<LaneGuard<'_, T>> {
        let Some(deadline) = deadline else {
            let guard = self.inner.lock().map_err(|_| Error::PoisonedLane)?;
            return Ok(LaneGuard {
                guard: Some(guard),
                wait: &self.wait,
                wake: &self.wake,
            });
        };
        loop {
            match self.inner.try_lock() {
                Ok(_) if Instant::now() >= deadline => return Err(Error::Deadline),
                Ok(guard) => {
                    return Ok(LaneGuard {
                        guard: Some(guard),
                        wait: &self.wait,
                        wake: &self.wake,
                    });
                }
                Err(std::sync::TryLockError::Poisoned(_)) => return Err(Error::PoisonedLane),
                Err(std::sync::TryLockError::WouldBlock) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Err(Error::Deadline);
                    }
                    let w = self.wait.lock().map_err(|_| Error::PoisonedLane)?;
                    if let Ok(guard) = self.inner.try_lock() {
                        if Instant::now() >= deadline {
                            return Err(Error::Deadline);
                        }
                        return Ok(LaneGuard {
                            guard: Some(guard),
                            wait: &self.wait,
                            wake: &self.wake,
                        });
                    }
                    let _ = self.wake.wait_timeout(w, left.min(Duration::from_millis(20)));
                }
            }
        }
    }
}

struct LaneGuard<'a, T> {
    guard: Option<MutexGuard<'a, T>>,
    wait: &'a Mutex<()>,
    wake: &'a Condvar,
}

impl<T> std::ops::Deref for LaneGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.guard.as_ref().unwrap()
    }
}

impl<T> std::ops::DerefMut for LaneGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        self.guard.as_mut().unwrap()
    }
}

impl<T> Drop for LaneGuard<'_, T> {
    fn drop(&mut self) {
        self.guard.take();
        if let Ok(_w) = self.wait.lock() {
            self.wake.notify_one();
        }
    }
}

struct Core {
    preprocessor: Preprocessor,
    foreground: Lane<SessionSet>,
    short_queries: Option<Lane<SessionSet>>,
    background: Mutex<SessionSet>,
    live: Live,
}

/// Counts the recalls being answered, so background encoding starts nothing beside them.
#[derive(Default)]
struct Live {
    count: Mutex<usize>,
    done: Condvar,
}
impl Live {
    /// Longest wait before one background encode: an endless row of recalls slows indexing
    /// down and does not stop it, and a leased attachment job keeps its lease.
    const PATIENCE: Duration = Duration::from_secs(5);
    fn enter(&self) {
        *self.count.lock().unwrap_or_else(PoisonError::into_inner) += 1;
    }
    fn leave(&self) {
        *self.count.lock().unwrap_or_else(PoisonError::into_inner) -= 1;
        self.done.notify_all();
    }
    fn give_way(&self, patience: Duration) {
        let count = self.count.lock().unwrap_or_else(PoisonError::into_inner);
        drop(self.done.wait_timeout_while(count, patience, |count| *count > 0));
    }
}
/// Held while a recall is answered (see `EmbeddingModel::live`).
pub struct LiveRecall {
    core: Arc<Core>,
}
impl Drop for LiveRecall {
    fn drop(&mut self) {
        self.core.live.leave();
    }
}

#[derive(Clone)]
pub struct EmbeddingModel {
    core: Arc<Core>,
}
#[derive(Clone)]
pub struct ForegroundLane {
    core: Arc<Core>,
}
#[derive(Clone)]
pub struct BackgroundLane {
    core: Arc<Core>,
}

impl EmbeddingModel {
    pub fn load(config: ModelConfig) -> Result<Self> {
        if !(1..=8).contains(&config.background_text_threads) {
            return Err(Error::InvalidInput("background text threads must be 1..8"));
        }
        if !(1..=8).contains(&config.query_text_threads) {
            return Err(Error::InvalidInput("query text threads must be 1..8"));
        }
        initialize_runtime(&config.runtime_library)?;
        let tokenizer = config
            .tokenizer_path
            .clone()
            .unwrap_or_else(|| config.model_dir.join("tokenizer.json"));
        let preprocessor = Preprocessor::load(&tokenizer)?;
        let assets = Arc::new(Assets::load(&config)?);
        let prepack = config.ort_prepack;
        let query_threads = config.query_text_threads;
        let foreground = Lane::new(SessionSet::load(assets.clone(), query_threads, false, prepack)?);
        let mut short_queries = None;
        if config.parallel_query_encoding {
            match SessionSet::load(assets.clone(), query_threads, false, prepack) {
                Ok(session) => short_queries = Some(Lane::new(session)),
                Err(_) => eprintln!("Short-query encoder unavailable; using one query session"),
            }
        }
        // ORT creates each session's intra-op pool threads on the loading
        // thread, and Linux threads inherit that thread's niceness. Loading the
        // background set on a niced thread keeps indexing below interactive work.
        let threads = config.background_text_threads;
        let background = Mutex::new(std::thread::scope(|scope| {
            std::thread::Builder::new()
                .name("memento-index".into())
                .spawn_scoped(scope, move || {
                    // SAFETY: changes only this thread's niceness.
                    unsafe {
                        libc::setpriority(libc::PRIO_PROCESS, 0, 10);
                    }
                    SessionSet::load(assets, threads, true, false)
                })?
                .join()
                .map_err(|_| Error::InvalidAssets("background session load panicked".into()))?
        })?);
        Ok(Self {
            core: Arc::new(Core {
                preprocessor,
                foreground,
                short_queries,
                background,
                live: Live::default(),
            }),
        })
    }
    pub fn foreground(&self) -> ForegroundLane {
        ForegroundLane {
            core: self.core.clone(),
        }
    }
    /// Background encodes wait for the end of the recalls that hold this.
    pub fn live(&self) -> LiveRecall {
        self.core.live.enter();
        LiveRecall {
            core: self.core.clone(),
        }
    }
    pub fn background(&self) -> BackgroundLane {
        BackgroundLane {
            core: self.core.clone(),
        }
    }
    pub fn encode_query(&self, text: &str) -> Result<[f32; DIMENSIONS]> {
        self.foreground().encode_query(text)
    }
    pub fn encode_query_timed(
        &self,
        text: &str,
        timing: &mut QueryTiming,
    ) -> Result<[f32; DIMENSIONS]> {
        self.foreground().encode_query_timed(text, timing)
    }
    pub fn encode_query_until(
        &self,
        text: &str,
        deadline: Option<std::time::Instant>,
        timing: &mut QueryTiming,
    ) -> Result<[f32; DIMENSIONS]> {
        self.foreground().encode_query_until(text, deadline, timing)
    }
    pub fn encode_document(&self, text: &str, title: Option<&str>) -> Result<[f32; DIMENSIONS]> {
        self.background().encode_document(text, title)
    }
    pub fn encode_image(&self, path: &Path, budget: u32) -> Result<[f32; DIMENSIONS]> {
        self.background().encode_image(path, budget)
    }
    pub fn encode_rgb(
        &self,
        width: usize,
        height: usize,
        rgb: &[u8],
        budget: u32,
    ) -> Result<[f32; DIMENSIONS]> {
        self.background().encode_rgb(width, height, rgb, budget)
    }
    pub fn encode_audio(&self, samples: &[f32], sample_rate: u32) -> Result<[f32; DIMENSIONS]> {
        self.background().encode_audio(samples, sample_rate)
    }
    /// J1: `text` cut to its first `head` and last `tail` tokens (unchanged when it fits).
    pub fn bounded(&self, text: &str, head: usize, tail: usize) -> Result<String> {
        self.core.preprocessor.bounded(text, head, tail)
    }
    /// Tokens in `text`, special tokens excluded.
    pub fn tokens(&self, text: &str) -> Result<usize> {
        self.core.preprocessor.tokens(text)
    }
    pub fn chunks(&self, text: &str, size: usize, overlap: usize) -> Result<Vec<TextChunk>> {
        self.core.preprocessor.chunks(text, size, overlap)
    }
    pub fn chunk_text(&self, text: &str) -> Result<Vec<TextChunk>> {
        self.core.preprocessor.chunk_text(text)
    }
}

/// Where one foreground query encode spent its wall time. Diagnostics only:
/// durations and the token count, never text.
#[derive(Clone, Copy, Debug, Default)]
pub struct QueryTiming {
    /// Waiting for the foreground session lock.
    pub lane_wait: std::time::Duration,
    pub tokenize: std::time::Duration,
    pub inference: std::time::Duration,
    /// Model input length, special tokens included.
    pub tokens: usize,
    /// J1 adaptive: the bounded fallback query was encoded instead of the full text.
    pub bounded: bool,
    /// J1 adaptive: the full text's model input length when it was not encoded.
    pub full_tokens: usize,
}
impl ForegroundLane {
    fn prepare(
        &self,
        text: &str,
        deadline: Option<std::time::Instant>,
        timing: &mut QueryTiming,
    ) -> Result<(TextInput, LaneGuard<'_, SessionSet>)> {
        if deadline.is_some_and(|until| std::time::Instant::now() >= until) {
            return Err(Error::Deadline);
        }
        let at = std::time::Instant::now();
        let input = self.core.preprocessor.query(text);
        timing.tokenize = at.elapsed();
        let input = input?;
        // Covers the server's 96-token bounded query plus its task prefix and
        // special tokens. The lane choice does not truncate or rewrite input.
        const SHORT_QUERY_TOKENS: usize = 128;
        let lane = self
            .core
            .short_queries
            .as_ref()
            .filter(|_| input.input_ids.len() <= SHORT_QUERY_TOKENS)
            .unwrap_or(&self.core.foreground);
        let at = std::time::Instant::now();
        let lane = lane.admit(deadline);
        timing.lane_wait = at.elapsed();
        Ok((input, lane?))
    }

    pub fn encode_query(&self, text: &str) -> Result<[f32; DIMENSIONS]> {
        self.encode_query_timed(text, &mut QueryTiming::default())
    }
    /// `encode_query` timed on success and error.
    pub fn encode_query_timed(
        &self,
        text: &str,
        timing: &mut QueryTiming,
    ) -> Result<[f32; DIMENSIONS]> {
        self.encode_query_until(text, None, timing)
    }
    /// Deadline-aware: waiting for a busy foreground lane stops at `deadline`
    /// (`Error::Deadline`), inference never starts past it (checked after the lane and
    /// after tokenization), and an admitted inference is terminated at it (`run_until`).
    pub fn encode_query_until(
        &self,
        text: &str,
        deadline: Option<std::time::Instant>,
        timing: &mut QueryTiming,
    ) -> Result<[f32; DIMENSIONS]> {
        let (input, mut lane) = self.prepare(text, deadline, timing)?;
        timing.tokens = input.input_ids.len();
        if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
            return Err(Error::Deadline);
        }
        let at = std::time::Instant::now();
        let vector = crate::run_until(deadline, |options| lane.text_with(input, options))?;
        timing.inference = at.elapsed();
        match vector {
            Err(_) if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) => {
                Err(Error::Deadline)
            }
            vector => vector,
        }
    }
    /// J1 adaptive query: encode `text` in full with `deadline - reserve` as its deadline;
    /// when that full encode is terminated there, encode `fallback()` (a bounded query) on
    /// the same admitted lane with what is left. Returns the vector and the fallback text
    /// when it was used.
    pub fn encode_query_within(
        &self,
        text: &str,
        fallback: &dyn Fn() -> Result<String>,
        deadline: std::time::Instant,
        reserve: std::time::Duration,
        timing: &mut QueryTiming,
    ) -> Result<([f32; DIMENSIONS], Option<String>)> {
        let (input, mut lane) = self.prepare(text, Some(deadline), timing)?;
        let tokens = input.input_ids.len();
        let full_until = deadline.checked_sub(reserve).unwrap_or(deadline);
        if std::time::Instant::now() < full_until {
            timing.tokens = tokens;
            let at = std::time::Instant::now();
            let vector = crate::run_until(Some(full_until), |options| lane.text_with(input, options))?;
            timing.inference = at.elapsed();
            match vector {
                Ok(vector) => return Ok((vector, None)),
                Err(_) if std::time::Instant::now() >= full_until => {}
                Err(error) => return Err(error),
            }
        }
        // Bounded fallback on the lane already held.
        timing.bounded = true;
        timing.full_tokens = tokens;
        let at = std::time::Instant::now();
        let prepared = fallback().and_then(|bounded| {
            let input = self.core.preprocessor.query(&bounded)?;
            Ok((bounded, input))
        });
        timing.tokenize += at.elapsed();
        let (bounded, input) = prepared?;
        timing.tokens = input.input_ids.len();
        if std::time::Instant::now() >= deadline {
            return Err(Error::Deadline);
        }
        let at = std::time::Instant::now();
        let vector = crate::run_until(Some(deadline), |options| lane.text_with(input, options))?;
        timing.inference += at.elapsed();
        match vector {
            Err(_) if std::time::Instant::now() >= deadline => Err(Error::Deadline),
            vector => Ok((vector?, Some(bounded))),
        }
    }
}
impl BackgroundLane {
    fn lane(&self) -> Result<MutexGuard<'_, SessionSet>> {
        self.core.live.give_way(Live::PATIENCE);
        self.core.background.lock().map_err(|_| Error::PoisonedLane)
    }
    pub fn encode_document(&self, text: &str, title: Option<&str>) -> Result<[f32; DIMENSIONS]> {
        let mut lane = self.lane()?;
        lane.text(self.core.preprocessor.document(text, title)?)
    }
    pub fn encode_image(&self, path: &Path, budget: u32) -> Result<[f32; DIMENSIONS]> {
        let mut lane = self.lane()?;
        lane.image(self.core.preprocessor.image(path, budget)?)
    }
    pub fn encode_rgb(
        &self,
        width: usize,
        height: usize,
        rgb: &[u8],
        budget: u32,
    ) -> Result<[f32; DIMENSIONS]> {
        let mut lane = self.lane()?;
        lane.image(self.core.preprocessor.rgb(width, height, rgb, budget)?)
    }
    pub fn encode_audio(&self, samples: &[f32], sample_rate: u32) -> Result<[f32; DIMENSIONS]> {
        let mut lane = self.lane()?;
        lane.audio(self.core.preprocessor.audio(samples, sample_rate)?)
    }
}

#[cfg(test)]
mod live_tests {
    use super::*;
    #[test]
    fn background_work_waits_for_every_live_recall_but_not_for_ever() {
        let live = Arc::new(Live::default());
        let far = Duration::from_secs(60);
        live.give_way(far);
        live.enter();
        live.enter();
        let started = Instant::now();
        live.give_way(Duration::from_millis(50));
        assert!(started.elapsed() >= Duration::from_millis(50));
        let (told, went) = std::sync::mpsc::channel();
        let waiting = live.clone();
        let thread = std::thread::spawn(move || {
            waiting.give_way(far);
            told.send(()).unwrap();
        });
        live.leave();
        assert!(went.recv_timeout(Duration::from_millis(100)).is_err());
        live.leave();
        went.recv_timeout(Duration::from_secs(10)).unwrap();
        thread.join().unwrap();
    }
}

#[cfg(test)]
#[path = "asset_tests.rs"]
mod asset_tests;
