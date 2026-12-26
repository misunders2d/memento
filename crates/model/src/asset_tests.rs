use super::*;
use std::{
    fs,
    os::unix::fs::DirBuilderExt,
    sync::atomic::{AtomicU64, Ordering},
};

#[test]
#[ignore = "requires explicitly supplied pinned EmbeddingGemma text assets and ORT"]
fn short_queries_keep_their_vectors_while_the_long_session_is_busy() {
    use std::time::{Duration, Instant};

    let root = PathBuf::from(std::env::var_os("MEMENTO_MODEL_DIR").expect("text assets"));
    let runtime = PathBuf::from(std::env::var_os("MEMENTO_ORT_LIBRARY").expect("pinned runtime"));
    initialize_runtime(&runtime).unwrap();
    let graph_dir = root.join("onnx");
    let assets = Arc::new(Assets {
        mappings: vec![Assets::mapping(&root, &graph_dir, GRAPH_FILES[0]).unwrap()],
        graph_dir,
    });
    let gate = Arc::default();
    let mut model = EmbeddingModel {
        core: Arc::new(Core {
            preprocessor: Preprocessor::load(&root.join("tokenizer.json")).unwrap(),
            foreground: Lane::new(SessionSet::load(assets.clone(), 1, false, false).unwrap(), &gate),
            short_queries: None,
            background: Mutex::new(SessionSet::load(assets.clone(), 1, false, false).unwrap()),
            live: Live::default(),
        }),
    };
    let question = "Who maintains the kiln schedule?";
    let reference = model.encode_query(question).unwrap();
    Arc::get_mut(&mut model.core).unwrap().short_queries =
        Some(Lane::new(SessionSet::load(assets, 1, false, false).unwrap(), &gate));
    let _busy = model.core.foreground.inner.lock().unwrap();
    let budget = Duration::from_secs(3);
    let actual = model
        .encode_query_until(question, Some(Instant::now() + budget), &mut QueryTiming::default())
        .unwrap();
    assert_eq!(actual, reference);
    let (adaptive, fallback) = model
        .foreground()
        .encode_query_within(
            question,
            &|| panic!("the short query should not need a fallback"),
            Instant::now() + budget,
            Duration::ZERO,
            &mut QueryTiming::default(),
        )
        .unwrap();
    assert_eq!(adaptive, reference);
    assert!(fallback.is_none());
}

static NEXT: AtomicU64 = AtomicU64::new(0);
struct Fixture {
    root: PathBuf,
    model: PathBuf,
    graphs: PathBuf,
    graph_sha: [String; 3],
    weight_sha: [String; 3],
    weights: [Vec<u8>; 3],
}
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "memento-asset-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let model = root.join("weights");
        let graphs = root.join("graphs");
        fs::create_dir_all(model.join("onnx")).unwrap();
        fs::create_dir(&graphs).unwrap();
        let graph_sha = std::array::from_fn(|i| {
            let bytes = format!("Synthetic graph {i}").into_bytes();
            fs::write(graphs.join(format!("{}.onnx", GRAPH_FILES[i].0)), &bytes).unwrap();
            format!("{:x}", Sha256::digest(bytes))
        });
        let weights = std::array::from_fn(|i| {
            (0..768)
                .flat_map(|n| ((i * 768 + n) as f32 / 768.0).to_le_bytes())
                .collect::<Vec<_>>()
        });
        let weight_sha = std::array::from_fn(|i| {
            fs::write(
                model
                    .join("onnx")
                    .join(format!("{}.onnx_data", GRAPH_FILES[i].0)),
                &weights[i],
            )
            .unwrap();
            format!("{:x}", Sha256::digest(&weights[i]))
        });
        Self {
            root,
            model,
            graphs,
            graph_sha,
            weight_sha,
            weights,
        }
    }
    fn load(&self) -> Result<Assets> {
        let specs = std::array::from_fn(|i| {
            (
                GRAPH_FILES[i].0,
                self.graph_sha[i].as_str(),
                self.weight_sha[i].as_str(),
                self.weights[i].len() as u64,
            )
        });
        Assets::load_files(&self.model, self.graphs.clone(), &specs)
    }
    fn path(&self, index: usize) -> PathBuf {
        if index < 3 {
            self.graphs.join(format!("{}.onnx", GRAPH_FILES[index].0))
        } else {
            self.model
                .join("onnx")
                .join(format!("{}.onnx_data", GRAPH_FILES[index - 3].0))
        }
    }
    fn live_maps(&self) -> usize {
        fs::read_to_string("/proc/self/maps")
            .unwrap()
            .lines()
            .filter(|line| line.contains(self.root.to_str().unwrap()))
            .count()
    }
    fn open_files(&self) -> usize {
        fs::read_dir("/proc/self/fd")
            .unwrap()
            .filter_map(|e| fs::read_link(e.unwrap().path()).ok())
            .filter(|p| p.starts_with(&self.root))
            .count()
    }
    fn clean(&self) {
        assert_eq!(self.live_maps(), 0);
        assert_eq!(self.open_files(), 0);
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.root).unwrap();
    }
}

#[test]
fn parallel_assets_preserve_text_vision_audio_order_bytes_and_mapping_lifetime() {
    let fixture = Fixture::new();
    let assets = fixture.load().unwrap();
    assert_eq!(assets.graph_dir, fixture.graphs);
    assert_eq!(assets.mappings.len(), 3);
    for (mapping, expected) in assets.mappings.iter().zip(&fixture.weights) {
        assert_eq!(&mapping.map[..], expected);
    }
    assert_eq!(fixture.live_maps(), 3);
    assert_eq!(fixture.open_files(), 3);
    drop(assets);
    fixture.clean();
}

#[test]
fn every_missing_graph_or_weight_fails_and_joins_without_leaked_maps_or_files() {
    for index in 0..6 {
        let fixture = Fixture::new();
        fs::remove_file(fixture.path(index)).unwrap();
        assert!(
            matches!(fixture.load(),Err(Error::Io(e)) if e.kind()==std::io::ErrorKind::NotFound)
        );
        fixture.clean();
    }
}

#[test]
fn every_same_length_corrupt_graph_or_weight_fails_checksum_and_cleans_up() {
    for index in 0..6 {
        let fixture = Fixture::new();
        let path = fixture.path(index);
        let mut bytes = fs::read(&path).unwrap();
        bytes[0] ^= 0xff;
        fs::write(path, bytes).unwrap();
        assert!(
            matches!(fixture.load(),Err(Error::InvalidAssets(s)) if s=="asset checksum mismatch")
        );
        fixture.clean();
    }
}

#[test]
fn every_wrong_weight_length_fails_before_mapping_and_cleans_up() {
    for index in 3..6 {
        let fixture = Fixture::new();
        fs::write(fixture.path(index), [0_u8; 4]).unwrap();
        assert!(
            matches!(fixture.load(),Err(Error::InvalidAssets(s)) if s=="weight file size mismatch")
        );
        fixture.clean();
    }
}

#[test]
fn background_text_threads_outside_bounds_fail_before_runtime_or_assets() {
    for threads in [0, 9] {
        let mut config = ModelConfig::new("missing-model", "missing-runtime");
        config.background_text_threads = threads;
        assert!(matches!(
            EmbeddingModel::load(config),
            Err(Error::InvalidInput("background text threads must be 1..8"))
        ));
    }
}

// Review-B #7: an expired request never starts inference, even on a free lane. The real
// encoder needs the pinned EmbeddingGemma graphs (absent here); this checks the admission
// function `encode_query_until` uses, on a plain lock.
#[test]
fn expired_request_is_refused_even_on_a_free_lane() {
    let lane = Lane::new((), &Arc::default());
    let expired = std::time::Instant::now() - std::time::Duration::from_millis(1);
    assert!(matches!(Lane::admit(&[&lane], Some(expired)), Err(Error::Deadline)));
    assert!(Lane::admit(&[&lane], Some(std::time::Instant::now() + std::time::Duration::from_secs(1))).is_ok());
    assert!(Lane::admit(&[&lane], None).is_ok());
}

#[test]
fn a_waiting_text_takes_whichever_of_its_lanes_is_free_first() {
    let gate = Arc::default();
    let (one, two) = (Lane::new(1, &gate), Lane::new(2, &gate));
    let soon = || Some(std::time::Instant::now() + std::time::Duration::from_millis(30));
    let late = Some(std::time::Instant::now() + std::time::Duration::from_secs(5));
    let first = Lane::admit(&[&one, &two], late).unwrap();
    assert_eq!(*first, 1);
    // A text for the first lane alone waits although the second is free.
    assert!(matches!(Lane::admit(&[&one], soon()), Err(Error::Deadline)));
    let second = Lane::admit(&[&one, &two], late).unwrap();
    assert_eq!(*second, 2);
    assert!(matches!(Lane::admit(&[&one, &two], soon()), Err(Error::Deadline)));
    std::thread::scope(|scope| {
        let waiting = scope.spawn(|| Lane::admit(&[&one, &two], late).map(|lane| *lane));
        std::thread::sleep(std::time::Duration::from_millis(5));
        drop(second);
        assert_eq!(waiting.join().unwrap().unwrap(), 2);
    });
}
