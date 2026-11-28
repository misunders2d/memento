//! J1: the token-bounded automatic query text, on the pinned EmbeddingGemma tokenizer.
use memento_embedding::Preprocessor;
use std::time::Instant;

fn preprocessor() -> Preprocessor {
    let dir = std::env::var_os("MEMENTO_MODEL_DIR").expect("explicit model assets");
    Preprocessor::load(&std::path::Path::new(&dir).join("tokenizer.json")).unwrap()
}
fn tokens(p: &Preprocessor, text: &str) -> usize {
    // Special tokens excluded: BOS/EOS.
    p.prompted_text(text).unwrap().input_ids.len() - 2
}

#[test]
#[ignore = "requires explicitly supplied pinned EmbeddingGemma tokenizer; no download"]
fn bounded_keeps_fitting_text_and_cuts_long_text_to_head_and_tail_tokens() {
    let p = preprocessor();
    for text in ["What did Orla Venn say about the kiln rota?", "Кто отвечает за расписание обжига?", ""] {
        assert_eq!(p.bounded(text, 24, 72).unwrap(), text, "a fitting message is unchanged");
    }
    let middle = (0..400).map(|i| format!("line{i} status ok")).collect::<Vec<_>>().join(" ");
    let long = format!("Opening question about the harbour pilot. {middle} Closing ask: who signs the logbook?");
    let cut = p.bounded(&long, 24, 72).unwrap();
    assert!(cut.starts_with("Opening question about the harbour pilot."), "{cut}");
    assert!(cut.ends_with("who signs the logbook?"), "{cut}");
    assert!(cut.contains(" … "), "{cut}");
    // Joiner and cut-boundary merges cost at most a few tokens over the cap.
    let n = tokens(&p, &cut);
    assert!((90..=100).contains(&n), "{n} tokens: {cut}");
    let cyrillic = format!("Начало. {} Кто ведёт журнал обжига?", "слово ".repeat(500));
    let cut = p.bounded(&cyrillic, 24, 72).unwrap();
    assert!(cut.starts_with("Начало.") && cut.ends_with("Кто ведёт журнал обжига?"), "{cut}");
    assert!(tokens(&p, &cut) <= 100);
    // Antecedent form: tail only.
    let tail = p.bounded(&long, 0, 16).unwrap();
    assert!(tail.ends_with("who signs the logbook?") && !tail.contains("Opening"), "{tail}");
    assert!(tokens(&p, &tail) <= 18, "{tail}");
    // A huge paste is pre-sliced by characters: cost tracks the cap, not the paste.
    let paste = format!("Head words here. {} tail intent: where is the rota?", "x".repeat(4_000_000));
    let started = Instant::now();
    let cut = p.bounded(&paste, 24, 72).unwrap();
    let elapsed = started.elapsed();
    assert!(cut.starts_with("Head words here.") && cut.ends_with("where is the rota?"), "{cut}");
    assert!(tokens(&p, &cut) <= 100);
    println!("J1_BOUNDED_PASTE_MS {}", elapsed.as_millis());
    assert!(elapsed.as_millis() < 500, "{elapsed:?}");
}
