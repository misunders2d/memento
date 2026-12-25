// Rows that say nothing: pictures from chats, which nobody described, and the same words twice.
fn chat_picture(f: &Fixture, n: i64, cosine: f32) -> String {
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
        db.execute("INSERT INTO media_files VALUES(?,?,'synthetic.png','image',?)", params![id, sha, commit])?;
        db.execute("INSERT INTO segments(id,node_id,modality,text,artifact_sha256) VALUES(?,?,'image','',?)", params![segment, id, sha])?;
        db.execute("INSERT INTO captured_media VALUES(?,'image','synthetic.png','indexed',NULL,?,NULL)", params![sha, id])?;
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
    assert_eq!(found[..3], facts[..3]);
    assert_eq!(found[3..], pictures[..3]);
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
