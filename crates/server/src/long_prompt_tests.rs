// Automatic recall on long prompts: one word counts as one token here, the store is real.
fn lp_shorten(f: &Fixture, request: &RecallRequest) -> Option<RecallRequest> {
    let tokens = |text: &str| Ok(text.split_whitespace().count());
    super::long_prompt::shorten(&f.store, request, &tokens, Instant::now() + 20 * SECOND).unwrap()
}
const LP_RULES: &str = "Read only and change no files at all. Do the work yourself and start nobody else. Report every finding in one short line.";
const LP_TOPIC: &str = "The kiln glaze cracks after the second firing.";
/// The subject stands in the middle of standing instructions, as agents write them.
fn lp_prompt() -> String {
    format!("{}Folder of Marrow Lantern.\n{LP_TOPIC}\n{}", format!("{LP_RULES}\n").repeat(5), format!("{LP_RULES}\n").repeat(5))
}
fn lp_store() -> (Fixture, String, String) {
    let mut f = Fixture::new();
    let mut add = |text: &str, kind: &str| f.add(text, kind, "2026-01-02T00:00:00Z", 0.5, 0., "personal");
    let fact = add("Kiln glaze needs a slower second firing", "knowledge");
    let name = add("Marrow Lantern", "project");
    for n in 0..30 {
        add(&format!("Note {n}: read the files, change one line, report the finding, start the work in short"), "knowledge");
    }
    f.store.write(|tx| connected_fixture_edge(tx.sql(), "lp-edge", &fact, "mentions", &name)).unwrap();
    f.projection.rebuild(Tier::Hot, &AtomicBool::new(false)).unwrap();
    f.projection.rebuild(Tier::Cold, &AtomicBool::new(false)).unwrap();
    (f, fact, name)
}
#[test]
fn long_prompt_is_searched_for_its_subject_and_not_for_its_ends() {
    let (f, fact, name) = lp_store();
    let asked = fp_automatic(&lp_prompt(), 6);
    assert!(asked.query.split_whitespace().count() > 200);
    let short = lp_shorten(&f, &asked).expect("a long prompt is shortened");
    assert!(short.searched().contains(LP_TOPIC), "{}", short.searched());
    assert!(short.searched().split_whitespace().count() <= 128);
    // Only words that some memory holds and that tell it from others.
    for word in ["kiln", "glaze", "firing"] {
        assert!(short.keywords().split(' ').any(|found| found == word), "{}", short.keywords());
    }
    assert!(!short.keywords().contains("cracks"), "{}", short.keywords());
    // Names are looked up in the whole prompt; the subject is found by its words alone, the
    // vector is far from it.
    let score = |documents: &[&str], _: Instant| Ok(documents.iter().map(|d| if d.contains("glaze") { 1. } else { -10. }).collect());
    let rows = Retrieval::passes(&f.projection, &short, &fp_vector(), Instant::now() + 20 * SECOND, &score, &RecallTimings::default()).unwrap();
    assert!(rows.iter().any(|row| row["id"] == fact.as_str()) || fp_delivered(&rows).contains("slower second firing"), "{rows:?}");
    assert!(rows.iter().any(|row| row["id"] == name.as_str()), "{rows:?}");
}
#[test]
fn only_long_automatic_prompts_are_shortened() {
    let (f, ..) = lp_store();
    let at = |words: usize| fp_automatic(&"glaze ".repeat(words), 6);
    assert!(lp_shorten(&f, &at(128)).is_none());
    assert!(lp_shorten(&f, &at(129)).is_some());
    let explicit = RecallRequest { query: lp_prompt(), ..Default::default() };
    assert!(lp_shorten(&f, &explicit).is_none());
    assert_eq!((explicit.searched(), explicit.keywords()), (explicit.query.as_str(), explicit.query.as_str()));
    // The early pass reads the whole prompt, as before.
    assert!(lp_shorten(&f, &RecallRequest { early: true, ..fp_automatic(&lp_prompt(), 6) }).is_none());
}
#[test]
fn a_follow_up_is_searched_with_the_subject_of_a_long_message_before_it() {
    let (f, ..) = lp_store();
    let ask = |query: &str, context: &str| RecallRequest { context: context.into(), ..fp_automatic(query, 6) };
    let short = lp_shorten(&f, &ask("go on", &lp_prompt())).expect("a long message before is shortened");
    assert_eq!((short.query.as_str(), short.searched()), ("go on", "go on"));
    assert!(short.context.contains(LP_TOPIC), "{}", short.context);
    assert!(short.context.split_whitespace().count() <= 128);
    assert!(effective_query(&short).starts_with("go on\nRecent conversation:\n"));
    // A short one stays, and one that is not searched is not read.
    assert!(lp_shorten(&f, &ask("go on", LP_TOPIC)).is_none());
    assert!(lp_shorten(&f, &ask("The kiln glaze needs a new test", &lp_prompt())).is_none());
    // A long follow-up is shortened itself as well.
    let long = format!("and {}", lp_prompt());
    let short = lp_shorten(&f, &ask(&long, &lp_prompt())).unwrap();
    assert!(short.searched().split_whitespace().count() <= 128);
}
#[test]
fn harness_wrapping_is_not_searched() {
    let (f, ..) = lp_store();
    let rules = format!("{LP_RULES}\n").repeat(10);
    // AgentNet: the question stands between its heading and the rules. It is then searched
    // exactly like the same words typed alone.
    for end in ["Optional private runtime metadata: only if", "You are the agent of \"Owner\", running on", "## AgentNet chat and tools"] {
        let wrapped = format!("## Question from your owner, \"Owner\", on this device\nWhy does the glaze crack?\nAsk the kiln.\n\n{end}\n{rules}");
        let short = lp_shorten(&f, &fp_automatic(&wrapped, 6)).unwrap();
        assert_eq!(short.query, "Why does the glaze crack?\nAsk the kiln.");
        assert!(short.searched.is_none());
    }
    // T3 Code: the sender line goes, and identifiers with it. Links and paths name projects.
    let ids = "thread:delegated-task:command%3Amcp%3A9f4410b7-a392-47e0-a66c-b0cb89920a48 0f4a9c1d2e3b4a5f ".repeat(80);
    let sent = format!("[T3 Code: the agent in T3 thread \"abc\" sent this message, not the user.]\n\nSee https://example.org/lantern/pull/150 and commit 082ee9d. {ids}");
    let short = lp_shorten(&f, &fp_automatic(&sent, 6)).unwrap();
    assert_eq!(short.query.trim_end(), "See https://example.org/lantern/pull/150 and commit 082ee9d.");
    // Nothing but wrapping: the prompt itself, never an empty search.
    let bare = "0f4a9c1d2e3b4a5f ".repeat(200);
    assert!(!lp_shorten(&f, &fp_automatic(&bare, 6)).unwrap().searched().is_empty());
}
#[test]
fn a_long_prompt_of_unknown_words_keeps_its_opening() {
    let (f, ..) = lp_store();
    let prompt = (0..60).map(|n| format!("Zorb{n} quem{n} plix{n} wend{n}.")).collect::<Vec<_>>().join(" ");
    let short = lp_shorten(&f, &fp_automatic(&prompt, 6)).unwrap();
    assert!(short.searched().starts_with("Zorb0 quem0"), "{}", short.searched());
    assert_eq!(short.keywords(), "");
    let joined = "🧿".repeat(4000);
    let tokens = |text: &str| Ok(text.chars().count() * 4);
    let short = super::long_prompt::shorten(&f.store, &fp_automatic(&joined, 6), &tokens, Instant::now() + 20 * SECOND).unwrap().unwrap();
    assert_eq!(short.searched().chars().count(), 32);
}
#[test]
fn a_shortened_prompt_is_scored_once() {
    let case = dc_cases().into_iter().find(|case| case.case == "refill_after_rejection_beyond_window").unwrap();
    case.f.projection.rebuild(Tier::Hot, &AtomicBool::new(false)).unwrap();
    case.f.projection.rebuild(Tier::Cold, &AtomicBool::new(false)).unwrap();
    dc_prepare(&case.f);
    let rounds = |request: &RecallRequest| {
        let rounds = std::cell::Cell::new(0);
        let score = |documents: &[&str], _: Instant| {
            rounds.set(rounds.get() + 1);
            Ok(documents.iter().map(|d| if d.contains("Noisy") { -10. } else { 1. }).collect())
        };
        Retrieval::passes(&case.f.projection, request, &fp_vector(), Instant::now() + 20 * SECOND, &score, &RecallTimings::default()).unwrap();
        rounds.get()
    };
    let whole = fp_automatic(&case.query, 6);
    let short = RecallRequest { searched: Some((case.query.clone(), case.query.clone())), ..whole.clone() };
    assert_eq!((rounds(&whole), rounds(&short)), (2, 1));
}
#[test]
fn a_question_keeps_its_own_headings() {
    let (f, ..) = lp_store();
    let rules = format!("{LP_RULES}\n").repeat(10);
    let asked = "Why does it crack?\n\n## Details\nThe glaze, after the second firing.";
    for end in [
        "Optional private runtime metadata: only if",
        "You are the agent of \"Owner\", running on",
        "## AgentNet chat and tools",
        "## Explicit queued follow-up",
    ] {
        let wrapped = format!("## Task from your owner, \"Owner\", on this device\n{asked}\n\n{end}\n{rules}");
        assert_eq!(lp_shorten(&f, &fp_automatic(&wrapped, 6)).unwrap().query, asked);
    }
}
#[test]
fn encoded_links_and_paths_are_not_identifiers() {
    let (f, ..) = lp_store();
    let ids = "command%3Amcp%3A9f4410b7-a392-47e0-a66c-b0cb89920a48%3Asend ".repeat(150);
    let said = "Open /projects/Marrow%20Lantern/notes.md and https://example.org/kiln%2Fglaze?x=%D0%B0";
    let short = lp_shorten(&f, &fp_automatic(&format!("{said} {ids}"), 6)).unwrap();
    assert_eq!(short.query, said);
}
