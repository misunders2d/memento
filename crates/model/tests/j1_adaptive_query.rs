//! J1 adaptive automatic query: the full text is encoded while it can still finish `reserve`
//! before the deadline; a full encode cut there falls back to the bounded query on the same
//! lane and still returns before the deadline. Real pinned EmbeddingGemma 2 assets and ORT
//! only; never downloads.
use memento_embedding::{EmbeddingModel, ModelConfig, QueryTiming};
use std::time::{Duration, Instant};

#[test]
#[ignore = "requires explicitly supplied pinned EmbeddingGemma assets and ORT; no download"]
fn full_query_past_its_budget_falls_back_to_the_bounded_query_before_the_deadline() {
    let dir = std::env::var_os("MEMENTO_MODEL_DIR").expect("explicit model assets");
    let runtime = std::env::var_os("MEMENTO_ORT_LIBRARY").expect("explicit pinned runtime");
    let model = EmbeddingModel::load(ModelConfig::new(dir, runtime)).unwrap();
    let lane = model.foreground();
    let long = "The relay cabinet uses brass hinges and a copper grounding strap. ".repeat(120);
    let bounded = "Which strap grounds the relay cabinet?".to_owned();
    let fallback = || Ok(bounded.clone());
    let far = || Instant::now() + Duration::from_secs(120);
    let mut full = QueryTiming::default();
    let full_vector = lane.encode_query_until(&long, Some(far()), &mut full).unwrap();
    let bounded_vector = lane.encode_query_until(&bounded, Some(far()), &mut QueryTiming::default()).unwrap();
    assert!(full.inference >= Duration::from_millis(600), "inference too short to cut: {full:?}");

    // Fits: the full text is encoded and no fallback is used.
    let mut fits = QueryTiming::default();
    let (vector, used) = lane.encode_query_within(&long, &fallback, far(), Duration::from_secs(2), &mut fits).unwrap();
    assert_eq!((vector, used, fits.bounded), (full_vector, None, false));

    // Does not fit: the full encode is cut at deadline - reserve, the bounded query is
    // encoded with what is left, and the call returns before the deadline.
    let reserve = Duration::from_secs(1);
    let started = Instant::now();
    let deadline = started + full.inference / 3 + reserve;
    let mut cut = QueryTiming::default();
    let (vector, used) = lane.encode_query_within(&long, &fallback, deadline, reserve, &mut cut).unwrap();
    let took = started.elapsed();
    println!("cut: took={took:?} deadline_in={:?} timing={cut:?}", deadline - started);
    assert!(Instant::now() <= deadline, "returned after the deadline: {took:?}");
    assert_eq!((vector, used.as_deref(), cut.bounded, cut.full_tokens), (bounded_vector, Some(bounded.as_str()), true, full.tokens));
}
