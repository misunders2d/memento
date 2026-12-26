// Rows that say nothing: pictures from chats, which nobody described, and the same words twice.
fn chat_picture(f: &Fixture, n: i64, cosine: f32) -> String {
    chat_image(f, n, cosine, "image", "", None)
}
fn chat_image(f: &Fixture, n: i64, cosine: f32, kind: &str, words: &str, page: Option<i64>) -> String {
    let (id, sha) = (format!("picture-{n}"), format!("{n:064}"));
    let segment = format!("{id}-segment");
    let source = f.store.capture(serde_json::from_value(json!({
        "source":"synthetic:chat","event_id":id,"conversation_id":id,"kind":"user","text":"See the attached picture",
        "occurred_at":"2026-10-20T00:00:00Z","metadata":{}
    })).unwrap()).unwrap();
    let context = memento_core::CommandContext { command_id: id.clone(), actor: "fixture".into(), why: "Synthetic picture".into() };
    f.store.command(&context, &json!({"op":"fixture_media"}), |tx, commit| {
        tx.touch_target(&id)?;
        let db = tx.sql();
        db.execute("INSERT INTO node_versions(id,version,commit_id,type,text,state,pinned,scope) \
            VALUES(?,1,?,'media',?,'active',0,'[\"personal\"]')", params![id, commit, format!("{sha}.png")])?;
        db.execute("INSERT INTO media_files VALUES(?,?,'synthetic.png',?,?)", params![id, sha, kind, commit])?;
        db.execute("INSERT INTO segments(id,node_id,modality,text,artifact_sha256,page) VALUES(?,?,'image',?,?,?)", params![segment, id, words, sha, page])?;
        db.execute("INSERT INTO captured_media VALUES(?,?,'synthetic.png','indexed',NULL,?,NULL)", params![sha, kind, id])?;
        db.execute("INSERT INTO captured_media_refs VALUES(?,?,0,3,'See')", params![sha, source.id])?;
        Ok(json!({"id":id}))
    }).unwrap();
    hot_vector(f, &segment, VectorKind::Segment, cosine, 5_000 + n);
    id
}

#[test]
fn pictures_from_chats_come_last_and_only_when_asked_for() {
    let mut f = Fixture::new();
    // Nearer than any words.
    let pictures: Vec<_> = (0..6).map(|n| chat_picture(&f, n, 0.99 - n as f32 / 100.)).collect();
    let facts: Vec<_> = (0..4)
        .map(|n| f.add(&format!("Quartz fact number {n}"), "knowledge", "2026-10-20T00:00:00Z", 0.5, 0.9 - n as f32 / 100., "personal"))
        .collect();
    let explicit = f.recall("quartz", 6, false, None);
    let found = ids(&explicit);
    // Words take every place they can fill, however near the pictures are.
    assert_eq!(found[..4], facts[..]);
    assert_eq!(found[4..], pictures[..1]);
    assert_eq!(ids(&f.recall("quartz", 4, false, None)), facts);
    // Of the places left over, an ordinary question gives them only one.
    assert_eq!(ids(&f.recall("quartz", 10, false, None))[4..], pictures[..1]);
    let automatic = f.recall("quartz", 6, true, None);
    assert!(automatic.iter().all(|r| r["type"] != "media"), "{automatic:?}");
    assert!(facts.iter().all(|id| ids(&automatic).contains(id)), "{automatic:?}");
}

#[test]
fn an_explicit_answer_says_the_same_words_once() {
    let mut f = Fixture::new();
    let mut add = |text: &str, kind: &str, scope: &str, cosine: f32| f.add(text, kind, "2026-10-20T00:00:00Z", 0.5, cosine, scope);
    let first = add("Quartz lanterns need oil", "knowledge", "personal", 0.95);
    let again = add("Quartz  Lanterns need oil", "knowledge", "personal", 0.94);
    let other_kind = add("Quartz lanterns need oil", "decision", "personal", 0.93);
    let other_scope = add("Quartz lanterns need oil", "knowledge", "professional", 0.92);
    let next = add("Quartz lamps need a wick", "knowledge", "personal", 0.9);
    let rows = f.recall("quartz", 4, false, None);
    let found = ids(&rows);
    assert!([&first, &other_kind, &other_scope, &next].iter().all(|id| found.contains(id)), "{rows:?}");
    assert_eq!(row(&rows, &first)["duplicate_ids"], json!([again]));
}

#[test]
fn a_document_page_read_as_a_picture_is_no_undescribed_picture() {
    // Few words, so the page was read as a picture; a scan has none, and words can stand alone.
    let pages = [("Quartz invoice", Some(1)), ("", Some(2)), ("Quartz label", None)];
    for (n, (words, page)) in (0..).zip(pages) {
        let mut f = Fixture::new();
        let document = chat_image(&f, 10 + n, 0.95, "document", words, page);
        f.add("Quartz fact", "knowledge", "2026-10-20T00:00:00Z", 0.5, 0.9, "personal");
        assert_eq!(ids(&f.recall("quartz", 6, false, None))[0], document, "{words} {page:?}");
        assert!(ids(&f.recall("quartz", 6, true, None)).contains(&document), "{words} {page:?}");
    }
}

#[test]
fn a_message_gets_its_place_before_a_picture() {
    let f = Fixture::new();
    let pictures: Vec<_> = (0..3).map(|n| chat_picture(&f, n, 0.99 - n as f32 / 100.)).collect();
    searchable(&f);
    let message = say(&f, "said", "chat", "user", "remind me when the quartz gate opens, I always forget");
    for limit in [1, 2, 6] {
        let rows = ask(&f, "remind me when the quartz gate opens", "normal", limit);
        assert_eq!(rows[0]["episode_id"], message, "limit {limit}: {rows:?}");
        assert_eq!(rows[1..].iter().map(key).collect::<Vec<_>>(), pictures[..limit.min(2) - 1].iter().collect::<Vec<_>>(), "limit {limit}");
    }
}

#[test]
fn a_picture_asked_for_by_name_or_with_a_deep_question_keeps_its_place() {
    let mut f = Fixture::new();
    let pictures: Vec<_> = (0..3).map(|n| chat_picture(&f, n, 0.95 - n as f32 / 100.)).collect();
    for n in 0..4 {
        f.add(&format!("Quartz fact number {n}"), "knowledge", "2026-10-20T00:00:00Z", 0.5, 0.9 - n as f32 / 100., "personal");
    }
    for limit in [2, 4] {
        for query in [format!("{:064}", 1), format!("what was in {:064}.png again", 1)] {
            assert!(ids(&f.recall(&query, limit, false, None)).contains(&pictures[1]), "limit {limit}: {query}");
        }
    }
    // It is the one picture of that answer.
    let named = ids(&f.recall(&format!("{:064}", 1), 10, false, None));
    assert_eq!(named.iter().filter(|id| pictures.contains(id)).collect::<Vec<_>>(), [&pictures[1]], "{named:?}");
    searchable(&f);
    // More messages than places: with `deep` they would leave the pictures none.
    for n in 0..12 {
        say(&f, &format!("said{n}"), &format!("chat{n}"), "user", &format!("the quartz gate opens at hour {n}"));
    }
    let found = ask(&f, "when the quartz gate opens", "deep", 10);
    assert!(pictures.iter().all(|id| found.iter().any(|row| key(row) == id)), "{found:?}");
}

// Pictures come last, but a question with enough rows does not wait for the archive because some
// of them are pictures: the nearest messages are looked at beside the memories anyway.
#[test]
fn pictures_do_not_send_a_question_to_the_archive() {
    let f = Fixture::new();
    for n in 0..4 {
        chat_picture(&f, n, 0.95 - n as f32 / 100.);
    }
    searchable(&f);
    let mut vector = [0.; 768];
    vector[0] = 1.;
    for (limit, passes) in [(4, 1), (6, 2)] {
        let request = RecallRequest { query: "when the quartz gate opens".into(), effort: "normal".into(), limit, ..Default::default() };
        let timings = RecallTimings::default();
        let score = |documents: &[&str], _: Instant| Ok(vec![1.; documents.len()]);
        Retrieval::passes(&f.projection, &request, &vector, Instant::now() + 10 * SECOND, &score, &timings).unwrap();
        assert_eq!(timings.json_outcome(&request, Duration::ZERO, None)["counts"]["passes"], passes, "limit {limit}");
    }
}
