// MEL-740 scale fixture: synthetic-only, never production data. Builds a store of
// `SC_NODES` latest nodes (default 150k), one older version for each, retired and
// forgotten nodes, captured media (some hidden), two scopes, entities whose names use
// common words, and landing-page competitors around one known landing-page record.
// Vectors are synthetic (cosine to the query vector set per record), and the passage
// scorer is constant, so semantic quality of the real encoder and scorer is NOT measured.
// Latencies exclude query embedding. Run (release):
// `TMPDIR=<disk dir> SC_NODES=150000 cargo test --release -p memento-server --lib recall_scale
// -- --ignored --nocapture --test-threads 1`.
struct ScaleFixture {
    f: Fixture,
    known: String,
}
fn sc_rng(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}
fn sc_unit(state: &mut u64) -> f64 {
    (sc_rng(state) >> 11) as f64 / (1u64 << 53) as f64
}
// A unit vector whose cosine to e0 (the query vector) is `cosine`.
fn sc_vector(state: &mut u64, cosine: f64) -> [f32; 768] {
    let mut v = [0f32; 768];
    let mut norm = 0.;
    for x in v.iter_mut().skip(1) {
        let r = sc_unit(state) * 2. - 1.;
        *x = r as f32;
        norm += r * r;
    }
    let scale = (1. - cosine * cosine).sqrt() / norm.sqrt();
    for x in v.iter_mut().skip(1) {
        *x = (*x as f64 * scale) as f32;
    }
    v[0] = cosine as f32;
    v
}
const SC_COMMON: &[&str] = &[
    "the", "we", "to", "and", "for", "on", "with", "about", "project", "team", "meeting", "page",
    "site", "update", "plan", "decided", "use", "new", "call", "review", "design", "copy", "launch",
    "customer", "price", "email", "order", "report", "week", "budget", "task", "notes", "draft",
];
const SC_LANDING: &[&str] = &[
    "Reviewed the landing page analytics for {r}; bounce rate fell after the {r} test.",
    "The signup button on the {r} mobile app crashes on older phones.",
    "Landing page copy for the {r} campaign still needs a headline review.",
    "Agency sent three hero headline drafts for the {r} site redesign.",
    "Signup form on the {r} page now asks for company size.",
    "We moved the {r} landing page to the new hosting plan last week.",
    "Button colors on the {r} checkout page follow the brand guide.",
    "Decided to test a shorter headline on the {r} newsletter page.",
];
// Fixed entity names built from common words, so partial-name rarity must read the population.
const SC_ENTITIES: &[(&str, &str)] = &[
    ("Landing Page Studio", "organization"),
    ("Page Design Team", "organization"),
    ("Signup Flow Project", "project"),
    ("Headline Review Board", "organization"),
    ("Site Launch Plan", "project"),
];
fn sc_build(nodes: usize, known_cosine: f64) -> ScaleFixture {
    let f = Fixture::new();
    let mut state = 0x9e3779b97f4a7c15u64;
    let started = Instant::now();
    let known = "sc-known".to_owned();
    let media_every: i64 = std::env::var("SC_MEDIA_EVERY").ok().and_then(|s| s.parse().ok()).unwrap_or(150);
    let episode = f
        .store
        .capture(
            serde_json::from_value(json!({
                "source":"synthetic","event_id":"sc-media","conversation_id":"sc",
                "kind":"user","text":"Scale fixture media source","metadata":{}
            }))
            .unwrap(),
        )
        .unwrap()
        .id;
    f.store
        .write(|tx| {
            let db = tx.sql();
            db.execute(
                "INSERT INTO graph_commits VALUES('sc-c','sc-c','{}','{}','owner','Scale fixture','2026-01-01T00:00:00Z')",
                [],
            )?;
            let mut node = db.prepare("INSERT INTO node_versions VALUES(?1,?2,'sc-c',?3,?4,?5,NULL,NULL,NULL,0,?6)")?;
            let mut item = db.prepare("INSERT INTO vector_items VALUES(?1,?2,'node',?3)")?;
            let mut blob = db.prepare("INSERT INTO vector_blobs VALUES(?1,?2,1,0,'hot')")?;
            let mut seq = 0i64;
            let mut vector = |db: &mut rusqlite::Statement<'_>, b: &mut rusqlite::Statement<'_>, id: &str, version: i64, v: &[f32; 768]| -> Result<()> {
                seq += 1;
                db.execute(params![seq, id, version])?;
                b.execute(params![seq, memento_core::F32Blob::from_values(v)?.as_bytes()])?;
                Ok(())
            };
            for i in 0..nodes {
                let id = format!("sc-{i:06}");
                // Landing competitors (i % 100 == 0) take the scope pattern of i / 100.
                let scope = match if i % 100 == 0 { (i / 100) % 10 } else { i % 10 } {
                    0..=6 => "[\"personal\"]",
                    7 | 8 => "[\"professional\"]",
                    _ => "[\"personal\",\"professional\"]",
                };
                let landing = i % 100 == 0;
                let entity = i % 20 == 1;
                let (kind, text, cosine) = if landing {
                    let template = SC_LANDING[(i / 100) % SC_LANDING.len()];
                    let r = format!("kv{}", sc_rng(&mut state) % 50_000);
                    ("knowledge", template.replace("{r}", &r), 0.60 + sc_unit(&mut state) * 0.16)
                } else if entity {
                    let (name, kind) = SC_ENTITIES[(i / 20) % SC_ENTITIES.len()];
                    // Same-spelling entities in different stores/scopes are distinct nodes.
                    let text = if (i / 20) < SC_ENTITIES.len() { name.to_owned() } else { format!("{name} kv{}", sc_rng(&mut state) % 50_000) };
                    (kind, text, 0.45 + sc_unit(&mut state) * 0.30)
                } else {
                    let mut words = Vec::new();
                    for _ in 0..12 {
                        if sc_rng(&mut state) % 3 == 0 {
                            words.push(format!("kv{}", sc_rng(&mut state) % 50_000));
                        } else {
                            // Zipf-like: earlier common words appear more often.
                            let a = sc_rng(&mut state) as usize % SC_COMMON.len();
                            let b = sc_rng(&mut state) as usize % SC_COMMON.len();
                            words.push(SC_COMMON[a.min(b)].to_owned());
                        }
                    }
                    ("knowledge", words.join(" "), 0.30 + sc_unit(&mut state) * 0.38)
                };
                // Every node has an older version; 4% end retired (newer inactive version).
                node.execute(params![id, 1, kind, format!("{text} (earlier draft)"), "active", scope])?;
                let state_now = if i % 25 == 3 { "retired" } else { "active" };
                node.execute(params![id, 2, kind, text, state_now, scope])?;
                if state_now == "active" {
                    let v = sc_vector(&mut state, cosine);
                    vector(&mut item, &mut blob, &id, 2, &v)?;
                }
            }
            let text = "Final decision for the Halcyon landing page: the hero headline reads Ship calmer releases and the signup button stays teal, approved on the Thursday call.";
            node.execute(params![known, 1, "knowledge", text, "active", "[\"professional\"]"])?;
            let v = sc_vector(&mut state, known_cosine);
            vector(&mut item, &mut blob, &known, 1, &v)?;
            // Forgotten targets: 1 in 300 nodes.
            db.execute(
                "INSERT INTO forgotten_targets SELECT id,'sc-c','node' FROM node_versions WHERE version=2 AND CAST(substr(id,4) AS INTEGER)%300=7",
                [],
            )?;
            // Captured media for 1 in `media_every` nodes; a third of them hidden (no live reference).
            db.execute(
                "INSERT INTO captured_media SELECT printf('%064d',CAST(substr(id,4) AS INTEGER)),'image','x.png','indexed',NULL,id,NULL FROM node_versions WHERE version=2 AND CAST(substr(id,4) AS INTEGER)%?1=11",
                [media_every],
            )?;
            db.execute(
                "INSERT INTO captured_media_refs SELECT sha256,?1,0,1,'x' FROM captured_media WHERE (CAST(substr(node_id,4) AS INTEGER)/?2)%3<>0",
                params![episode, media_every],
            )?;
            Ok(())
        })
        .unwrap();
    println!("SC_BUILD {}", json!({"nodes": nodes, "media_every": media_every, "insert_ms": started.elapsed().as_millis()}));
    let at = Instant::now();
    crate::name_index::build_now(&f.store);
    f.projection.rebuild(Tier::Hot, &AtomicBool::new(false)).unwrap();
    println!("SC_INDEX {}", json!({"index_ms": at.elapsed().as_millis()}));
    ScaleFixture { f, known }
}
fn sc_request(query: &str, automatic: bool, scope: Option<&str>) -> RecallRequest {
    RecallRequest {
        query: query.into(),
        effort: if automatic { "cheap".into() } else { "normal".into() },
        limit: if automatic { 6 } else { 10 },
        automatic,
        scope: scope.map(str::to_owned),
        ..Default::default()
    }
}
fn sc_run(s: &ScaleFixture, label: &str, request: &RecallRequest) -> Vec<Value> {
    let mut vector = [0f32; 768];
    vector[0] = 1.;
    let scored_known = std::cell::Cell::new(false);
    let score = |documents: &[&str], _: Instant| {
        if documents.iter().any(|d| d.contains("Halcyon")) {
            scored_known.set(true);
        }
        Ok(vec![1.; documents.len()])
    };
    let timings = RecallTimings::default();
    HYDRATE_CALLS.with(|n| n.set(0));
    let started = Instant::now();
    let rows = Retrieval::passes(&s.f.projection, request, &vector, started + std::time::Duration::from_secs(30), &score, &timings);
    let hydrate_calls = HYDRATE_CALLS.with(std::cell::Cell::get);
    let elapsed = started.elapsed();
    let value = timings.json_outcome(request, elapsed, rows.as_ref().err());
    let rows = rows.unwrap_or_default();
    let ids = rows.iter().map(|r| r["id"].as_str().unwrap_or("").to_owned()).collect::<Vec<_>>();
    let nonzero = value["stages_us"]
        .as_object()
        .map(|o| o.iter().filter(|(_, v)| v.as_u64().unwrap_or(0) >= 1000).map(|(k, v)| (k.clone(), v.clone())).collect::<serde_json::Map<_, _>>())
        .unwrap_or_default();
    println!(
        "SC_RUN {}",
        json!({
            "case": label, "automatic": request.automatic, "scope": request.scope,
            "total_ms": elapsed.as_millis(), "status": value["status"], "failure": value["failure"],
            "known_rank": ids.iter().position(|id| *id == s.known), "known_scored": scored_known.get(),
            "hydrate_calls": hydrate_calls, "memo_off": HYDRATION_MEMO_OFF.with(std::cell::Cell::get),
            "returned": ids.len(), "categories": rows.iter().map(|r| r["category"].clone()).collect::<Vec<_>>(),
            "stages_us_ge_1ms": nonzero, "counts": value["counts"],
        })
    );
    rows
}
// Where the known record stands at each candidate-generation stage of one request.
fn sc_trace(s: &ScaleFixture, request: &RecallRequest) {
    let mut vector = [0f32; 768];
    vector[0] = 1.;
    let limit = if request.automatic { request.limit.min(6) } else { request.limit };
    let n = if request.automatic { (limit * 20).clamp(24, 120) } else { (limit * 20).min(1000) };
    let k = (limit * 4).min(100);
    s.f.projection
        .snapshot_until(true, false, Instant::now() + std::time::Duration::from_secs(30), |tx, view| {
            let pool = if request.automatic { Pool::Automatic } else { Pool::Ordinary };
            let ann = view.search(Tier::Hot, &vector, n, "node", pool, request.scope.as_deref(), None)?;
            let ann_rank = ann.iter().position(|h| h.target == s.known);
            let known_cosine: f64 = {
                let blob: Vec<u8> = tx.sql().query_row(
                    "SELECT b.embedding FROM vector_items i JOIN vector_blobs b ON b.seq=i.seq WHERE i.target=?",
                    [&s.known],
                    |r| r.get(0),
                )?;
                memento_core::F32Blob::from_bytes(blob)?.values()[0] as f64
            };
            let and = keyword_ids(tx, &literal(&request.query, false), k, request.scope.as_deref(), None)?;
            let or = keyword_ids(tx, &literal(&request.query, true), k, request.scope.as_deref(), None)?;
            let or_wide = keyword_ids(tx, &literal(&request.query, true), 1000, request.scope.as_deref(), None)?;
            let floor_value = if request.automatic { AUTO_FLOOR } else { TEXT_FLOOR };
            // Rank the known cosine would hold among all current node vectors (exact, not ANN).
            let above: i64 = {
                let mut q = tx.sql().prepare("SELECT b.embedding FROM vector_blobs b JOIN vector_items i ON i.seq=b.seq WHERE b.current=1 AND i.kind='node'")?;
                let mut rows = q.query([])?;
                let mut count = 0;
                while let Some(row) = rows.next()? {
                    let bytes: Vec<u8> = row.get(0)?;
                    if f32::from_le_bytes(bytes[0..4].try_into().unwrap()) as f64 > known_cosine {
                        count += 1;
                    }
                }
                count
            };
            println!(
                "SC_TRACE {}",
                json!({
                    "automatic": request.automatic, "n_ann": n, "k_lexical": k, "known_cosine": known_cosine,
                    "floor": floor_value, "clears_floor": known_cosine >= floor_value,
                    "validation_cap": crate::text_reranker::MAX_CANDIDATES.max(limit).min(100),
                    "ann_rank": ann_rank, "exact_vectors_above_known": above,
                    "and_rank": and.iter().position(|r| r.1 == s.known),
                    "or_window_rank": or.iter().position(|r| r.1 == s.known),
                    "or_rank_top1000": or_wide.iter().position(|r| r.1 == s.known),
                })
            );
            Ok(())
        })
        .unwrap();
}
const SC_LANDING_QUERY: &str = "what did we decide about the landing page headline and signup button";
const SC_PARTIAL_QUERY: &str = "any update from the page design team?";
const SC_EMPTY_QUERY: &str = "zebra quartz lasagna orbit";
#[test]
#[ignore = "MEL-740 synthetic scale fixture; minutes in release, needs disk-backed TMPDIR"]
fn recall_scale_fixture() {
    let nodes = std::env::var("SC_NODES").ok().and_then(|s| s.parse().ok()).unwrap_or(150_000);
    let known_cosine = std::env::var("SC_KNOWN_COSINE").ok().and_then(|s| s.parse().ok()).unwrap_or(0.70);
    let s = sc_build(nodes, known_cosine);
    // Exact population: counter path against the full predicate it replaces, with timings.
    s.f.store
        .read(|tx| {
            let db = tx.sql();
            for scope in [None, Some("personal"), Some("professional")] {
                let at = Instant::now();
                let counter = anchors::eligible_population(db, scope)?;
                let counter_us = at.elapsed().as_micros();
                let at = Instant::now();
                let full: i64 = db.query_row(
                    &format!(
                        "SELECT count(*) FROM node_versions n WHERE n.state IS 'active' AND n.state='active' AND n.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=n.id) AND {} AND NOT EXISTS(SELECT 1 FROM forgotten_targets f WHERE f.target=n.id) AND (?1 IS NULL OR EXISTS(SELECT 1 FROM json_each(n.scope) WHERE value=?1))",
                        memento_ann::eligibility::visible_sql("n.id")
                    ),
                    params![scope],
                    |r| r.get(0),
                )?;
                println!("SC_POPULATION {}", json!({"scope": scope, "counter": counter, "full": full, "counter_us": counter_us, "full_scan_us": at.elapsed().as_micros()}));
                assert_eq!(counter, full);
            }
            Ok(())
        })
        .unwrap();
    // Open-time readiness check and a full rebuild, timed on the idle writer's file.
    {
        let raw = rusqlite::Connection::open(s.f.store.data_dir().join("memory.sqlite")).unwrap();
        let at = Instant::now();
        let ready: bool = raw
            .query_row("SELECT (SELECT active FROM recall_population_v1 WHERE kind=2 AND scope='')=(SELECT count(*) FROM node_versions)", [], |r| r.get(0))
            .unwrap();
        let check_us = at.elapsed().as_micros();
        let at = Instant::now();
        raw.execute_batch(&format!("BEGIN IMMEDIATE; {} COMMIT;", include_str!("../../core/src/recall_population.sql"))).unwrap();
        println!("SC_COUNTER {}", json!({"ready": ready, "open_check_us": check_us, "rebuild_ms": at.elapsed().as_millis()}));
        assert!(ready);
    }
    for automatic in [false, true] {
        HYDRATION_MEMO_OFF.with(|off| off.set(true));
        sc_run(&s, "landing_memo_off", &sc_request(SC_LANDING_QUERY, automatic, None));
        HYDRATION_MEMO_OFF.with(|off| off.set(false));
        sc_run(&s, "landing_memo_on", &sc_request(SC_LANDING_QUERY, automatic, None));
    }
    for (label, query) in [("partial", SC_PARTIAL_QUERY), ("landing", SC_LANDING_QUERY), ("empty", SC_EMPTY_QUERY)] {
        for automatic in [false, true] {
            for scope in [None, Some("professional")] {
                // Cold then warm.
                sc_run(&s, &format!("{label}_cold"), &sc_request(query, automatic, scope));
                sc_run(&s, &format!("{label}_warm"), &sc_request(query, automatic, scope));
            }
        }
    }
    for automatic in [false, true] {
        for scope in [None, Some("professional")] {
            sc_trace(&s, &sc_request(SC_LANDING_QUERY, automatic, scope));
        }
    }
}
