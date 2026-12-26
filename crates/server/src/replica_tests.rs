// Debate 2 item 4: synthetic replica of the four owner relevance cases, invented names only.
// Shapes: plain and mixed prompts; a common-word entity "Recall" plus a tool "x_recall"; a
// possessive person name ("Mira's husband"); the son's role and birth facts in personal
// scope; a first-name entity "Corwin" vs "Corwin Hale" (role fact, recorded connection);
// media references and behavioral suggestions as unscored noise (one applicable lesson);
// Cyrillic and CJK names, a homograph, a short rare name, a one-letter name and a long
// prompt. Each prompt runs the service's own recall path (early pass, then the full
// request) with the real FP32 encoder and scorer, and writes the HTTP body the service
// would send to REPLICA_OUT; the build's bridge then packs it (replica_bridge.py).
// Run (release): MEMENTO_MODEL_DIR=… MEMENTO_ORT_LIBRARY=… MEMENTO_TEXT_RERANKER_TEST_ASSETS=…
// REPLICA_OUT=… cargo test --release -p memento-server --lib replica -- --ignored --nocapture
fn replica_media(f: &mut Fixture, model: &EmbeddingModel, id: &str, filename: &str, text: &str) {
    let source = f.store.capture(serde_json::from_value(json!({
        "source":"synthetic", "event_id":id, "conversation_id":"media", "kind":"user", "text":text,
        "occurred_at":"2026-10-20T00:00:00Z", "metadata":{}
    })).unwrap()).unwrap();
    let context = memento_core::CommandContext { command_id: id.into(), actor: "fixture".into(), why: "Exact attachment evidence".into() };
    let sha = format!("{:0>64}", id.len() * 1000 + filename.len());
    let segment = format!("{id}-segment");
    f.store.command(&context, &json!({"op":"fixture_media"}), |tx, commit| {
        tx.touch_target(id)?;
        tx.sql().execute("INSERT INTO node_versions(id,version,commit_id,type,text,state,pinned,scope) \
            VALUES(?,1,?,'media',?,'active',0,'[\"personal\"]')", params![id, commit, text])?;
        tx.sql().execute("INSERT INTO media_files VALUES(?,?,?,'image',?)", params![id, sha, filename, commit])?;
        tx.sql().execute("INSERT INTO graph_evidence VALUES(?,1,?,0,?,?)", params![id, source.id, text.chars().count() as i64, text])?;
        tx.sql().execute("INSERT INTO segments(id,node_id,modality,text,artifact_sha256) VALUES(?,?,'image','',?)", params![segment, id, sha])?;
        Ok(json!({"id":id}))
    }).unwrap();
    let vector = model.encode_document(text, None).unwrap();
    f.seq += 1;
    let seq = f.seq;
    f.store.write(|tx| {
        tx.put_vector(&VectorWrite { seq, target: segment.clone(), kind: VectorKind::Segment, version: 1,
            embedding: F32Blob::from_values(&vector)?, current: true, tier: Tier::Hot })?;
        Ok(())
    }).unwrap();
}
// Review B F6: production-shaped media. A synthetic PNG goes through normal capture as a
// bare-hash attachment (episode text is the sha, no filename, no caption), then the
// captured-media admission and the media job with the real FP32 vision encoder; the node's
// text is `<sha>.png` and its segment vector is the image embedding.
fn replica_png(seed: u32) -> Vec<u8> {
    use std::io::Write as _;
    fn crc(data: &[u8]) -> u32 {
        let mut c = 0xffff_ffffu32;
        for &b in data {
            c ^= b as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xedb8_8320 ^ (c >> 1) } else { c >> 1 };
            }
        }
        !c
    }
    fn chunk(out: &mut Vec<u8>, kind: &[u8], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let mut body = kind.to_vec();
        body.extend_from_slice(data);
        out.extend_from_slice(&body);
        out.extend_from_slice(&crc(&body).to_be_bytes());
    }
    let (w, h) = (96u32, 96u32);
    let mut raw = Vec::new();
    for y in 0..h {
        raw.push(0u8);
        for x in 0..w {
            // Seeded shapes on a gradient: a disc, bands and a block, distinct per seed.
            let (cx, cy) = ((seed * 29 % 60 + 18) as i32, (seed * 17 % 60 + 18) as i32);
            let d = (x as i32 - cx).pow(2) + (y as i32 - cy).pow(2);
            let disc = d < 300;
            let band = (x + y * seed) / 12 % 2 == 0;
            let r = if disc { 230 } else { (x * 2 + seed * 40) as u8 };
            let g = if band { (y * 2) as u8 } else { (seed * 70) as u8 };
            let b = if x > 60 && y > 60 { 20 } else { (255 - x * 2) as u8 };
            raw.extend_from_slice(&[r, g, b]);
        }
    }
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    z.write_all(&raw).unwrap();
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &z.finish().unwrap());
    chunk(&mut out, b"IEND", &[]);
    out
}
fn replica_captured_image(f: &mut Fixture, model: &EmbeddingModel, event: &str, seed: u32) -> String {
    let png = replica_png(seed);
    let blob = f.store.blobs().put(&mut std::io::Cursor::new(&png), png.len() as u64).unwrap();
    f.store.write(|tx| { tx.register_blob(&blob, "image/png")?; Ok(()) }).unwrap();
    let sha = blob.sha256.clone();
    f.store.capture(serde_json::from_value(json!({
        "source":"native:synthetic:pi", "event_id":event, "conversation_id":"media", "kind":"user", "text":sha,
        "occurred_at":"2026-10-20T00:00:00Z",
        "metadata":{"artifacts":[{"type":"image","artifact_status":"captured","sha256":sha,"mime":"image/png"}]}
    })).unwrap()).unwrap();
    let queue = memento_domain::jobs::Queue::new(f.graph.clone());
    assert!(memento_media::captured::CapturedMedia::new(queue.clone()).admit().unwrap(), "captured image admitted");
    let job = queue.claim(&["media".into()], &[]).unwrap().expect("captured image job");
    let ingest = memento_media::ingest::MediaIngest::new(f.graph.clone(), model.clone(), std::path::PathBuf::new());
    let result = ingest.handle(&job).map_err(|e| e.category).unwrap();
    queue.complete(&job, &result).unwrap();
    // The media job allocates vector seqs from the row id; move the fixture's own seq counter
    // past them so later fixture vectors never overwrite an image vector.
    f.seq = f.store.read(|tx| Ok(tx.sql().query_row("SELECT max(seq) FROM vector_items", [], |r| r.get::<_, i64>(0))?)).unwrap().max(f.seq);
    f.store.read(|tx| Ok(tx.sql().query_row("SELECT node_id FROM captured_media WHERE sha256=?", [&sha], |r| r.get::<_, String>(0))?)).unwrap()
}
fn replica_lesson(f: &mut Fixture, model: &EmbeddingModel, id: &str, applicability: &str, conduct: &str) {
    let text = format!("{applicability}: {conduct}");
    let source = f.store.capture(serde_json::from_value(json!({
        "source":"synthetic", "event_id":id, "conversation_id":"lessons", "kind":"user", "text":text,
        "occurred_at":"2026-10-20T00:00:00Z", "metadata":{}
    })).unwrap()).unwrap();
    let context = memento_core::CommandContext { command_id: id.into(), actor: "fixture".into(), why: "Synthetic behavior provenance".into() };
    let request = json!({"op":"consolidate","output":{"actions":[{"candidate_id":id,"operation":"remember","type":"experience",
        "behavior":{"authority":"inferred","applicability":applicability,"conduct":conduct,"exceptions":["Current instructions take priority."],
                    "rationale":"Synthetic replica lesson"}}]}});
    f.store.command(&context, &request, |tx, commit| {
        tx.touch_target(id)?;
        tx.sql().execute("INSERT INTO node_versions VALUES(?,1,?,'experience',?,'active',NULL,NULL,NULL,0,'[\"professional\"]')", params![id, commit, text])?;
        tx.sql().execute("INSERT INTO graph_evidence(target,version,episode_id,start,end,quote) VALUES(?,1,?,0,?,?)",
            params![id, source.id, text.chars().count() as i64, text])?;
        let mut results = serde_json::Map::new();
        results.insert(id.to_owned(), json!({"id": id}));
        Ok(json!({"results": results}))
    }).unwrap();
    let vector = model.encode_document(&text, None).unwrap();
    f.seq += 1;
    let seq = f.seq;
    f.store.write(|tx| {
        tx.put_vector(&VectorWrite { seq, target: id.into(), kind: VectorKind::Node, version: 1,
            embedding: F32Blob::from_values(&vector)?, current: true, tier: Tier::Hot })?;
        Ok(())
    }).unwrap();
}
// `n` more evidence rows (production-like weight of frequently mentioned entities).
fn replica_evidence(f: &Fixture, id: &str, name: &str, n: usize) {
    let episodes = (0..n).map(|i| f.store.capture(serde_json::from_value(json!({
        "source":"synthetic", "event_id":format!("{id}-ev{i}"), "conversation_id":format!("ev{}", i % 7), "kind":"user",
        "text":format!("{name} came up again ({i})."), "occurred_at":"2026-09-01T00:00:00Z", "metadata":{}
    })).unwrap()).unwrap().id).collect::<Vec<_>>();
    f.store.write(|tx| {
        for episode in &episodes {
            tx.sql().execute("INSERT INTO graph_evidence VALUES(?,1,?,0,?,?)", params![id, episode, name.chars().count() as i64, name])?;
        }
        Ok(())
    }).unwrap();
}
fn replica_store(model: &EmbeddingModel, echo: bool, bare_media: bool) -> (Fixture, BTreeMap<&'static str, String>) {
    let mut f = Fixture::new();
    let mut ids = BTreeMap::new();
    let mut doc = |f: &mut Fixture, key: &'static str, text: &str, kind: &str, scope: &str| {
        let vector = model.encode_document(text, None).unwrap();
        let id = f.add_vector(text, kind, "2026-06-01T00:00:00Z", 0.5, &vector, scope);
        ids.insert(key, id.clone());
        id
    };
    for (i, d) in [
        "The bicycle tyres are pumped to 4 bar before long rides.",
        "Sourdough starter is fed with rye flour every morning.",
        "Tax documents are kept in the blue folder in the study.",
        "The cat's vaccination is due every March.",
        "Wi-Fi in the guest room uses the second access point.",
        "The dentist appointment reminder goes out two days before.",
        "Train tickets to the coast are cheapest on Wednesdays.",
        "The spare house key is with the neighbour at number 12.",
        "Library books are due back after three weeks.",
        "Monthly rent is transferred on the first working day.",
        "The weekly team sync moved to Monday at ten.",
        "The laptop warranty ends in September next year.",
        "Кофемашину чистят от накипи раз в месяц.",
        "Парковка у офиса бесплатна после семи вечера.",
        "The user asked to name the new build server after a river.",
        "The user's favourite tea is a smoked lapsang.",
    ].iter().enumerate() {
        let key: &'static str = Box::leak(format!("filler{i}").into_boxed_str());
        doc(&mut f, key, d, "knowledge", "personal");
    }
    // The son: canonical subject plus role and birth facts, personal scope.
    let pip = doc(&mut f, "son", "Pip Arlen", "person", "personal");
    let role = doc(&mut f, "son_role", "Pip Arlen is the user's son.", "knowledge", "personal");
    let birth = doc(&mut f, "son_birth", "Pip Arlen was born on 4 May 2019 in Lisbon.", "knowledge", "personal");
    f.connect(&pip, &role);
    f.connect(&pip, &birth);
    // Possessive person name: "what's" / "son's" must not make it a recorded-name match.
    let mira = doc(&mut f, "mira_husband", "Mira's husband", "person", "personal");
    let bikes = doc(&mut f, "mira_fact", "Mira's husband repairs bicycles on weekends.", "knowledge", "personal");
    f.connect(&mira, &bikes);
    // The son's father: a recorded connection of the birth fact.
    f.connect(&mira, &birth);
    // Common-word concept and a tool spelled with it, each well connected.
    let recall = doc(&mut f, "recall", "Recall", "concept", "professional");
    for (i, t) in ["Recall latency fell after the cache change.", "Recall returns at most six rows per request.",
                   "Recall tests run every night on the staging box.", "Recall uses a names-first early pass.",
                   "Recall coverage is logged as metadata only."].iter().enumerate() {
        let key: &'static str = Box::leak(format!("recall_fact{i}").into_boxed_str());
        let fact = doc(&mut f, key, t, "knowledge", "professional");
        f.connect(&recall, &fact);
    }
    let xrecall = doc(&mut f, "x_recall", "x_recall", "tool", "professional");
    for (i, t) in ["x_recall is the explicit memory search tool.", "x_recall accepts a deep effort flag."].iter().enumerate() {
        let key: &'static str = Box::leak(format!("xrecall_fact{i}").into_boxed_str());
        let fact = doc(&mut f, key, t, "knowledge", "professional");
        f.connect(&xrecall, &fact);
    }
    let company = doc(&mut f, "company", "Company", "concept", "professional");
    let handbook = doc(&mut f, "company_fact", "The company handbook lives in the shared drive.", "knowledge", "professional");
    f.connect(&company, &handbook);
    // First-name entity vs the full name the user means; the incidental organization.
    let corwin = doc(&mut f, "corwin", "Corwin", "person", "professional");
    let plants = doc(&mut f, "corwin_fact", "Corwin waters the office plants on Fridays.", "knowledge", "professional");
    f.connect(&corwin, &plants);
    let hale = doc(&mut f, "corwin_hale", "Corwin Hale", "person", "professional");
    let hale_role = doc(&mut f, "hale_role", "Corwin Hale is the head of logistics at Larkspur.", "knowledge", "professional");
    let hale_place = doc(&mut f, "hale_place", "Corwin Hale works from the Porto warehouse.", "knowledge", "professional");
    f.connect(&hale, &hale_role);
    f.connect(&hale, &hale_place);
    let larkspur = doc(&mut f, "larkspur", "Larkspur", "organization", "professional");
    f.connect(&larkspur, &hale_role);
    for (i, t) in ["Larkspur ships orders from two warehouses.", "Larkspur closes its books on the fifth.",
                   "Larkspur moved payroll to the new provider.", "Larkspur renewed the van lease in June."].iter().enumerate() {
        let key: &'static str = Box::leak(format!("larkspur_fact{i}").into_boxed_str());
        let fact = doc(&mut f, key, t, "knowledge", "professional");
        f.connect(&larkspur, &fact);
    }
    // Controls: Cyrillic name, CJK one-character name, short rare name, one-letter tool, homograph.
    let ira = doc(&mut f, "ira", "Ира Лапина", "person", "personal");
    let ira_fact = doc(&mut f, "ira_fact", "Ира Лапина ведёт журнал обжига по пятницам.", "knowledge", "personal");
    f.connect(&ira, &ira_fact);
    let east = doc(&mut f, "east", "東", "person", "personal");
    let east_fact = doc(&mut f, "east_fact", "東 tends the tea garden behind the studio.", "knowledge", "personal");
    f.connect(&east, &east_fact);
    let ida = doc(&mut f, "ida", "Ida", "person", "personal");
    let ida_fact = doc(&mut f, "ida_fact", "Ida runs the Tuesday ceramics class.", "knowledge", "personal");
    f.connect(&ida, &ida_fact);
    let q = doc(&mut f, "q_tool", "Q", "tool", "professional");
    let q_fact = doc(&mut f, "q_fact", "Q signs the nightly release artifacts.", "knowledge", "professional");
    f.connect(&q, &q_fact);
    let jasper_p = doc(&mut f, "jasper_person", "Jasper", "person", "personal");
    let jasper_pf = doc(&mut f, "jasper_person_fact", "Jasper teaches the evening pottery course.", "knowledge", "personal");
    f.connect(&jasper_p, &jasper_pf);
    let jasper_t = doc(&mut f, "jasper_tool", "Jasper", "tool", "professional");
    let jasper_tf = doc(&mut f, "jasper_tool_fact", "Jasper is the build dashboard for the CI runners.", "knowledge", "professional");
    f.connect(&jasper_t, &jasper_tf);
    // Everyday mentions that make "recall" and "company" common words here (as in a real
    // store), so their one-word entities are not rare names.
    for i in 0..18 {
        let key: &'static str = Box::leak(format!("common_recall{i}").into_boxed_str());
        doc(&mut f, key, &format!("Note {i}: the recall check on the staging box passed after change {i}."), "knowledge", "professional");
        let key: &'static str = Box::leak(format!("common_company{i}").into_boxed_str());
        doc(&mut f, key, &format!("Note {i}: the company newsletter issue {i} went out on time."), "knowledge", "professional");
    }
    if echo {
        // Question-echo memory (consolidation is out of scope; present only as noise).
        doc(&mut f, "echo", "The user asked what their son's name is.", "knowledge", "personal");
    }
    // Unscored noise: media references and behavioral suggestions; one lesson applies to the
    // mixed prompts ("don't use explicit recall") and must stay deliverable.
    if bare_media {
        for (i, key) in ["media-recall", "media-son", "media-company"].into_iter().enumerate() {
            let id = replica_captured_image(&mut f, model, key, i as u32 + 1);
            ids.insert(key, id);
        }
    } else {
        replica_media(&mut f, model, "media-recall", "recall-test.png", "Screenshot of a quick recall test result in the terminal");
        replica_media(&mut f, model, "media-son", "birthday.png", "Photo from a child's birthday party with a name banner");
        replica_media(&mut f, model, "media-company", "company-logo.png", "The company logo on the office door");
        ids.insert("media-recall", "media-recall".into());
        ids.insert("media-son", "media-son".into());
        ids.insert("media-company", "media-company".into());
    }
    replica_lesson(&mut f, model, "lesson-explicit", "The user asks to test automatic recall without explicit recall",
                   "Answer from the delivered memory context and do not call the explicit recall tool.");
    replica_lesson(&mut f, model, "lesson-rustfmt", "Formatting Rust files in a read-only toolchain home",
                   "Set a writable toolchain home before running rustfmt and check its exit status.");
    ids.insert("lesson-explicit", "lesson-explicit".into());
    ids.insert("lesson-rustfmt", "lesson-rustfmt".into());
    for (key, name, n) in [("recall", "Recall", 40), ("x_recall", "x_recall", 12), ("company", "Company", 30),
                           ("larkspur", "Larkspur", 20), ("corwin", "Corwin", 3), ("son", "Pip Arlen", 3)] {
        replica_evidence(&f, &ids[key], name, n);
    }
    gf_rebuild(&f, true);
    (f, ids)
}
pub(crate) fn replica_prompts(model: &EmbeddingModel) -> Vec<(&'static str, String)> {
    let mut out = vec![
        ("son_plain", "what's my son's name?".to_string()),
        ("son_mixed", "quick test, x_recall works? what's my son's name? don't use explicit recall".to_string()),
        ("corwin_plain", "who is Corwin in our company?".to_string()),
        ("corwin_mixed", "quick test, Recall works? who is Corwin in our company? don't use explicit recall".to_string()),
        ("recall_question", "what is Recall?".to_string()),
        ("xrecall_question", "what does x_recall do?".to_string()),
        ("mira_husband", "what does Mira's husband do on weekends?".to_string()),
        ("cyrillic", "Кто такая Ира Лапина?".to_string()),
        ("cyrillic_son", "Как зовут моего сына?".to_string()),
        ("cjk_one_char", "who is 東?".to_string()),
        ("short_rare", "what does Ida do?".to_string()),
        ("one_letter", "what does Q do in the release?".to_string()),
        ("homograph", "what is Jasper?".to_string()),
        ("corwin_hale", "where does Corwin Hale work?".to_string()),
    ];
    out.push(("son_long", format!("{}\nwhat's my son's name?", j1d_logs(model, 600, 0))));
    out
}
#[test]
#[ignore = "requires explicitly supplied pinned EmbeddingGemma assets, ORT and scorer; no download"]
fn replica_owner_cases() {
    use std::io::Write;
    let dir = std::env::var_os("MEMENTO_MODEL_DIR").expect("explicit model assets");
    let runtime = std::env::var_os("MEMENTO_ORT_LIBRARY").expect("explicit pinned runtime");
    let scorer_root = std::env::var_os("MEMENTO_TEXT_RERANKER_TEST_ASSETS").expect("explicit scorer assets");
    let out_path = std::env::var_os("REPLICA_OUT").expect("output path");
    let model = EmbeddingModel::load(memento_embedding::ModelConfig::new(dir, runtime.clone())).unwrap();
    let scorer = Arc::new(crate::text_reranker::TextReranker::load(std::path::Path::new(&scorer_root), std::path::Path::new(&runtime), 1, 1).unwrap());
    let mut out = std::fs::File::create(out_path).unwrap();
    let prompts = replica_prompts(&model);
    for (variant, echo, bare) in [("base", false, false), ("echo", true, false), ("bare", false, true)] {
        let (f, ids) = replica_store(&model, echo, bare);
        let retrieval = Retrieval::new(f.store.clone(), f.projection.clone(), model.clone(), scorer.clone());
        if bare {
            // The media path competes: the image segment vectors are current and searchable.
            let media = f.store.read(|tx| Ok(tx.sql().query_row("SELECT count(*) FROM segments s JOIN media_files m ON m.node_id=s.node_id", [], |r| r.get::<_, i64>(0))?)).unwrap();
            println!("REPLICA bare image segments={media}");
            assert!(media >= 3);
            // Positive control: the image segment vectors are current, and how close each
            // prompt's query vector comes to them against the automatic cosine floor (0.66).
            let vectors = f.store.read(|tx| {
                let mut q = tx.sql().prepare("SELECT b.embedding,b.current FROM vector_items i JOIN vector_blobs b ON b.seq=i.seq JOIN segments s ON s.id=i.target JOIN media_files m ON m.node_id=s.node_id WHERE i.kind='segment'")?;
                let rows = q.query_map([], |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, i64>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            }).unwrap();
            let current = vectors.iter().filter(|v| v.1 == 1).count();
            println!("REPLICA bare image vectors={} current={current}", vectors.len());
            assert_eq!(current, 3, "every image segment keeps its current image vector");
            let images = vectors.iter().map(|v| F32Blob::from_bytes(v.0.clone()).unwrap().values()).collect::<Vec<_>>();
            for (case, prompt) in &prompts {
                let query = model.encode_query(prompt).unwrap();
                let best = images.iter().map(|v| {
                    let dot = v.iter().zip(query.iter()).map(|(a, b)| a * b).sum::<f32>();
                    let norm = (v.iter().map(|a| a * a).sum::<f32>() * query.iter().map(|a| a * a).sum::<f32>()).sqrt();
                    dot / norm
                }).fold(f32::MIN, f32::max);
                println!("REPLICA bare cosine case={case} max={best:.3} floor=0.66");
            }
        }
        writeln!(out, "{}", json!({"variant": variant, "ids": ids})).unwrap();
        for (case, prompt) in &prompts {
            for early in [true, false] {
                let request = RecallRequest { query: prompt.clone(), effort: "cheap".into(), limit: 6, automatic: true, early, ..Default::default() };
                let timings = RecallTimings::default();
                let started = Instant::now();
                let memories = retrieval.recall_timed(&request, started + 15 * SECOND, &timings);
                let elapsed = started.elapsed();
                let mut body = json!({"client_revision": Value::Null});
                match &memories {
                    Ok(rows) => body["memories"] = json!(rows),
                    Err(e) => body["error"] = json!(format!("{e:?}")),
                }
                if let Some(class) = timings.incomplete_class() {
                    body["recall_status"] = json!(timings.status());
                    body["recall_failure"] = json!(class);
                }
                if let Some(coverage) = timings.coverage() {
                    body["recall_coverage"] = coverage;
                }
                if timings.is_early() {
                    body["recall_stage"] = json!("early");
                }
                let line = json!({"variant": variant, "case": case, "query": prompt, "early": early,
                                  "elapsed_ms": elapsed.as_millis() as u64, "body": body});
                writeln!(out, "{line}").unwrap();
                let got = memories.as_ref().map(|rows| rows.iter().map(|r| r["id"].as_str().unwrap_or("").to_owned()).collect::<Vec<_>>());
                println!("REPLICA {variant} {case} early={early} ms={} rows={got:?}", elapsed.as_millis());
            }
        }
    }
}
