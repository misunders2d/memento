//! J7: the foreground lane needs only the text session. Prints, for the build under test,
//! process RSS before/after model load and a fingerprint of every vector each lane
//! produces (foreground queries; background documents, image and audio), so the same test
//! run on the build before and after the change shows bit-identical vectors and the RSS
//! difference. Real pinned EmbeddingGemma 2 assets and ORT only; never downloads.
use memento_embedding::{EmbeddingModel, ModelConfig};
use std::hash::{DefaultHasher, Hasher};

fn rss_kib() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    status
        .lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))
        .and_then(|v| v.split_whitespace().next())
        .and_then(|v| v.parse().ok())
        .unwrap()
}
// Stable within one toolchain: SipHash with fixed zero keys over every f32 bit pattern.
fn fingerprint(vector: &[f32; 768]) -> String {
    let mut hash = DefaultHasher::new();
    for value in vector {
        hash.write_u32(value.to_bits());
    }
    format!("{:016x}", hash.finish())
}

#[test]
#[ignore = "requires explicitly supplied pinned EmbeddingGemma assets and ORT; no download"]
fn lanes_print_rss_and_vector_fingerprints() {
    let dir = std::env::var_os("MEMENTO_MODEL_DIR").expect("explicit model assets");
    let runtime = std::env::var_os("MEMENTO_ORT_LIBRARY").expect("explicit pinned runtime");
    let before = rss_kib();
    let model = EmbeddingModel::load(ModelConfig::new(dir, runtime)).unwrap();
    let loaded = rss_kib();
    let queries = [
        "What did Orla Venn say about the kiln rota?",
        "Кто отвечает за расписание обжига?",
        "summarize the harbour pilot logbook",
        "x",
    ];
    let documents = ["The glaze firing temperature is logged after each run", "Брин Кэллоуэй ведёт журнал"];
    let foreground = model.foreground();
    let query: Vec<String> = queries.iter().map(|q| fingerprint(&foreground.encode_query(q).unwrap())).collect();
    let after_query = rss_kib();
    let document: Vec<String> =
        documents.iter().map(|d| fingerprint(&model.encode_document(d, Some("Synthetic")).unwrap())).collect();
    // A synthetic 64x48 gradient image and a 2 s 440 Hz tone at 16 kHz.
    let rgb: Vec<u8> = (0..64 * 48).flat_map(|i| [(i % 64 * 4) as u8, (i / 64 * 5) as u8, 128]).collect();
    let image = fingerprint(&model.encode_rgb(64, 48, &rgb, 70).unwrap());
    let tone: Vec<f32> = (0..32_000).map(|i| (i as f32 * 440. * std::f32::consts::TAU / 16_000.).sin() * 0.3).collect();
    let audio = fingerprint(&model.encode_audio(&tone, 16_000).unwrap());
    let after_media = rss_kib();
    println!(
        "J7 {{\"rss_kib\":{{\"before_load\":{before},\"after_load\":{loaded},\"after_query\":{after_query},\"after_media\":{after_media}}},\
         \"query\":{query:?},\"document\":{document:?},\"image\":\"{image}\",\"audio\":\"{audio}\"}}"
    );
}
