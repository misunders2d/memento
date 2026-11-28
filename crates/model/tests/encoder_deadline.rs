//! Recheck 7a/7d: an admitted foreground query encoding is terminated at its deadline
//! (shared `run_until`), and the next encoding is unaffected. Real pinned EmbeddingGemma 2
//! assets and ORT only; never downloads.
use memento_embedding::{EmbeddingModel, Error, ModelConfig, QueryTiming};
use std::time::{Duration, Instant};

#[test]
#[ignore = "requires explicitly supplied pinned EmbeddingGemma assets and ORT; no download"]
fn admitted_query_encoding_stops_at_its_deadline_and_the_next_one_completes() {
    let dir = std::env::var_os("MEMENTO_MODEL_DIR").expect("explicit model assets");
    let runtime = std::env::var_os("MEMENTO_ORT_LIBRARY").expect("explicit pinned runtime");
    let model = EmbeddingModel::load(ModelConfig::new(dir, runtime)).unwrap();
    let lane = model.foreground();
    // A long synthetic query makes inference long enough to stop part-way.
    let query = "The relay cabinet uses brass hinges and a copper grounding strap. ".repeat(120);
    let mut full = QueryTiming::default();
    let reference = lane
        .encode_query_until(&query, Some(Instant::now() + Duration::from_secs(120)), &mut full)
        .unwrap();
    println!("full: tokens={} tokenize={:?} inference={:?}", full.tokens, full.tokenize, full.inference);
    assert!(full.inference >= Duration::from_millis(200), "inference too short to cut: {full:?}");
    // Deadline after admission and tokenization, well before inference would end.
    let budget = full.tokenize + full.inference / 4;
    let started = Instant::now();
    let mut cut = QueryTiming::default();
    let result = lane.encode_query_until(&query, Some(started + budget), &mut cut);
    let took = started.elapsed();
    println!("cut: budget={budget:?} took={took:?} inference={:?} result_ok={}", cut.inference, result.is_ok());
    assert!(matches!(result, Err(Error::Deadline)), "expected a deadline, got ok={}", result.is_ok());
    assert!(
        cut.inference < full.inference * 3 / 4,
        "inference ran to completion: {:?} of {:?}",
        cut.inference,
        full.inference
    );
    // Fresh options per call: the next encoding completes with the same vector.
    let again = lane
        .encode_query_until(&query, Some(Instant::now() + Duration::from_secs(120)), &mut QueryTiming::default())
        .unwrap();
    assert_eq!(again, reference);
}
