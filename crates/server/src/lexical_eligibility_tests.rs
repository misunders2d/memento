// J3: automatic lexical discovery applies eligibility before its top-k. `discover` is main's
// (identical to the verbatim copy below for both modes); the additive `discover_beyond`
// adds only eligible targets main's top-k hid behind ineligible rows (cosine floor and live
// eligibility applied before a row counts toward k). Parked candidates
// stay searchable.
// Verbatim pre-J3 Retrieval::discover.
#[allow(clippy::too_many_arguments)]
fn discover_before(
    tx: &ReadTxn<'_>,
    query: &str,
    limit: usize,
    scope: Option<&str>,
    allowed: Option<&str>,
    vector: &[f32; 768],
    automatic: bool,
    hits: &mut Vec<SearchHit>,
) -> Result<()> {
    for (kind, id, version) in keyword_ids(tx, query, (limit * 4).min(100), scope, allowed)? {
        let mut statement = tx.sql().prepare(
            "SELECT i.seq,b.embedding,b.generation FROM vector_items i JOIN vector_blobs b ON \
            b.seq=i.seq WHERE i.target=? AND i.kind=? AND i.version=? AND b.current=1",
        )?;
        for row in statement.query_map(params![id, kind, version], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Vec<u8>>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })? {
            let (seq, bytes, generation) = row?;
            let blob = F32Blob::from_bytes(bytes)?;
            let flags = eligibility::payload(
                tx.sql(),
                &memento_ann::ProjectionRow {
                    seq,
                    target: id.clone(),
                    kind: kind.clone(),
                    version,
                    embedding: blob.clone(),
                    current: true,
                    generation,
                },
            )?;
            if flags[if automatic { "automatic" } else { "ordinary" }] != true {
                continue;
            }
            let values = blob.values();
            let dot = values
                .iter()
                .zip(vector)
                .map(|(a, b)| *a as f64 * *b as f64)
                .sum::<f64>();
            let norm = values
                .iter()
                .map(|v| (*v as f64).powi(2))
                .sum::<f64>()
                .sqrt()
                * vector
                    .iter()
                    .map(|v| (*v as f64).powi(2))
                    .sum::<f64>()
                    .sqrt();
            if norm > 0. {
                hits.push(SearchHit {
                    seq,
                    target: id.clone(),
                    kind: kind.clone(),
                    version,
                    cosine: (dot / norm).clamp(-1., 1.) as f32,
                    memory_type: None,
                });
            }
        }
    }
    Ok(())
}

fn j3_parked_candidate(f: &mut Fixture, id: &str, text: &str, cosine: f32) {
    f.seq += 1;
    let episode = f.store.capture(serde_json::from_value(json!({
        "source":"synthetic","event_id":format!("j3-{id}"),"conversation_id":"j3","kind":"user",
        "text":text,"occurred_at":"2020-06-01T00:00:00Z","metadata":{}
    })).unwrap()).unwrap();
    let context = memento_core::CommandContext {command_id:format!("j3-{id}"),actor:"fixture".into(),why:"Exact parked candidate evidence".into()};
    f.store.command(&context, &json!({"op":"fixture_parked"}), |tx, commit| {
        tx.touch_target(id)?;
        tx.sql().execute("INSERT INTO extraction_runs VALUES(?1,?2,?3,'fixture','fixture','[]','{}','2020-06-01T00:00:00Z')", params![format!("run-{id}"), commit, episode.id])?;
        tx.sql().execute("INSERT INTO candidates VALUES(?1,?2,'memory','knowledge',?3,'Synthetic extraction reason',NULL,NULL,0.9,NULL,NULL,'[\"personal\"]')", params![id, format!("run-{id}"), text])?;
        tx.sql().execute("INSERT INTO graph_evidence VALUES(?,1,?,0,?,?)", params![id, episode.id, text.chars().count() as i64, text])?;
        tx.sql().execute("INSERT INTO historical_parked_candidates(candidate_id) VALUES(?)", [id])?;
        Ok(json!({"id":id}))
    }).unwrap();
    let seq = 5000 + f.seq;
    hot_vector(f, id, VectorKind::Candidate, cosine, seq);
}
// Eligible target behind `crowd` ineligible rows that rank ahead of it in bm25.
fn j3_fixture(crowd: usize) -> (Fixture, String, String) {
    let mut f = Fixture::new();
    for i in 0..crowd {
        // Relation-shaped text is never automatic content; short rows rank first in bm25.
        f.add(&format!("Kiln is related to Barn {i}"), "knowledge", "2026-01-01T00:00:00Z", 0.5, 0.1, "personal");
    }
    let target = f.add(
        "The kiln firing schedule is pinned inside the barn ledger beside the seed trays",
        "knowledge", "2026-01-01T00:00:00Z", 0.5, 0.7, "personal",
    );
    let parked = "c_j3_parked".to_owned();
    j3_parked_candidate(&mut f, &parked, "Old kiln note from the parked history about glaze batches", 0.8);
    f.projection.rebuild(Tier::Hot, &AtomicBool::new(false)).unwrap();
    (f, target, parked)
}
fn j3_discover(f: &Fixture, query: &str, automatic: bool, before: bool) -> Vec<(String, i64, u32)> {
    let mut vector = [0f32; 768];
    vector[0] = 1.;
    let mut hits = Vec::new();
    f.store.read(|tx| {
        if before {
            return discover_before(tx, &literal(query, true), 6, None, None, &vector, automatic, &mut hits);
        }
        Retrieval::discover(tx, &literal(query, true), 6, None, None, &vector, automatic, &mut hits)?;
        if automatic {
            // Main's discovery, then the additive rows beyond its window, alike with and without
            // the search index.
            let request = RecallRequest { query: query.into(), effort: "cheap".into(), limit: 6, automatic, ..Default::default() };
            let rows = keyword_ids(tx, &literal(query, true), AUTOMATIC_LEXICAL_SCAN, None, None)?;
            let timings = RecallTimings::default();
            let hydrated = Hydrations::new(&timings);
            let beyond = |index| {
                let inputs = PassInputs {
                    tx, db: tx.sql(), index, request: &request, scope: None, period: &None, limit: 6, vector: &vector,
                    archive: false, at: Utc::now(), deadline: Instant::now() + 60 * SECOND, score: None,
                    timings: &timings, hydrated: &hydrated,
                };
                let (hits, capped) = Retrieval::discover_beyond(&inputs, &rows, &HashSet::new())?;
                Ok::<_, Error>((hits.into_iter().map(|h| (h.target, h.seq, h.cosine.to_bits())).collect::<Vec<_>>(), capped))
            };
            let (read, measured) = (beyond(None)?, beyond(Some(&f.projection))?);
            assert_eq!(read, measured, "{query}");
            hits.extend(measured.0.into_iter().map(|(target, seq, cosine)| SearchHit {
                seq, target, kind: String::new(), version: 1, cosine: f32::from_bits(cosine), memory_type: None,
            }));
        }
        Ok(())
    }).unwrap();
    hits.iter().map(|h| (h.target.clone(), h.seq, h.cosine.to_bits())).collect()
}
#[test]
fn j3_automatic_lexical_eligibility_applies_before_top_k() {
    for crowd in [0, 10, 23, 24, 40, 99, 130] {
        let (f, target, parked) = j3_fixture(crowd);
        for query in ["kiln", "kiln barn", "glaze kiln", "seed trays", "nothing here"] {
            // Ordinary (explicit) discovery: identical to the previous code, parked included.
            let ordinary = j3_discover(&f, query, false, false);
            assert_eq!(ordinary, j3_discover(&f, query, false, true), "{crowd} {query}");
            // Automatic: every previous hit kept, in order; additions are eligible only.
            let (old, new) = (j3_discover(&f, query, true, true), j3_discover(&f, query, true, false));
            assert!(new.starts_with(&old) || old.iter().all(|h| new.contains(h)), "{crowd} {query} {old:?} {new:?}");
            assert!(new.iter().all(|(id, _, _)| *id == target), "only the eligible fact is automatic: {new:?}");
            assert!(new.iter().all(|(id, _, _)| *id != parked));
            if query.contains("kiln") && crowd < 100 {
                // Within the scan bound the hidden eligible fact is always found.
                assert!(new.iter().any(|(id, _, _)| *id == target), "{crowd} {query}");
            }
            if crowd < 24 {
                assert_eq!(old, new, "no ineligible crowding: identical");
            }
        }
        // Added eligibility work, measured (debug build): previous vs new automatic discover.
        if [0, 99].contains(&crowd) {
            let time = |before: bool| {
                (0..3).map(|_| { let at = Instant::now(); j3_discover(&f, "kiln", true, before); at.elapsed() }).min().unwrap()
            };
            eprintln!("J3_DISCOVER_TIMING crowd={crowd} previous={:?} new={:?}", time(true), time(false));
        }
        // Parked history stays searchable on demand.
        let explicit = j3_discover(&f, "glaze batches", false, false);
        assert!(explicit.iter().any(|(id, _, _)| *id == parked), "{crowd}");
        // Crowded past the old top-k, the previous code lost the eligible fact.
        if (24..100).contains(&crowd) {
            assert!(j3_discover(&f, "kiln", true, true).iter().all(|(id, _, _)| *id != target));
        }
    }
}
// J3 check with the real pinned passage scorer at the current logit floor: false
// admissions (irrelevant passage >= floor) and false rejections (relevant passage <
// floor) over synthetic labelled pairs, scored with the query text recall sends
// (`effective_query`). Then the J3 goal case end to end with the real scorer. Run:
// MEMENTO_TEXT_RERANKER_TEST_ASSETS=<dir> MEMENTO_ORT_LIBRARY=<lib> cargo test -p memento-server
//   --lib -- j3_real_scorer --ignored --nocapture
#[test]
#[ignore = "requires explicitly supplied pinned local model assets and ORT; no download"]
fn j3_real_scorer_false_admit_reject_at_current_floor() {
    let root = std::env::var_os("MEMENTO_TEXT_RERANKER_TEST_ASSETS").expect("explicit test assets");
    let runtime = std::env::var_os("MEMENTO_ORT_LIBRARY").expect("explicit pinned runtime");
    let scorer = TextReranker::load(std::path::Path::new(&root), std::path::Path::new(&runtime), 1, 1).unwrap();
    let long_log = "2026-11-28T10:00:00Z INFO worker request id=42 took=12ms cache hit\n".repeat(30);
    let auto = |query: &str, context: &str| {
        effective_query(&RecallRequest { query: query.into(), context: context.into(), automatic: true, ..Default::default() })
    };
    // (category, scorer query, passage, relevant)
    let pairs: Vec<(&str, String, &str, bool)> = vec![
        ("exact_quote", auto("kiln firing schedule", ""), "The kiln firing schedule is pinned inside the barn ledger beside the seed trays", true),
        ("exact_quote", auto("where is the kiln", ""), "The kiln firing schedule is pinned inside the barn ledger beside the seed trays", true),
        ("exact_quote", auto("kiln", ""), "The kiln firing schedule is pinned inside the barn ledger beside the seed trays", true),
        ("paraphrase", auto("when do we fire the pottery oven", ""), "The kiln firing schedule is pinned inside the barn ledger beside the seed trays", true),
        ("paraphrase", auto("how often do the plant monitors check moisture", ""), "Greenhouse sensors report humidity hourly", true),
        ("paraphrase", auto("who keeps the ferry accounts", ""), "Brannoch Quill owns the ferry ledger", true),
        ("common_term", auto("kiln", ""), "Unrelated harbour note number 7 about tides", false),
        ("common_term", auto("how do I deploy the server", ""), "The garden server rack is painted green and sits by the shed", false),
        ("common_term", auto("deploy the recall service", ""), "Deploy the recall service with the pinned image, then check /health/serving", true),
        ("common_term", auto("what is the cache timeout", ""), "Grandma's recipe card says to cache the jam jars in the cellar", false),
        ("common_term", auto("what is the cache timeout", ""), "The recall cache entries expire after a 30 second timeout", true),
        ("cyrillic", auto("Напомни, что сказала Ия Лис", ""), "Ия Лис ведёт календарь поставок", true),
        ("cyrillic", auto("когда приходит поставка", ""), "Ия Лис ведёт календарь поставок", true),
        ("cyrillic", auto("когда приходит поставка", ""), "Кошка спит на подоконнике весь день", false),
        ("long_tail_intent", auto(&format!("{long_log}Why is the cache timeout so short?"), ""), "The recall cache entries expire after a 30 second timeout", true),
        ("long_tail_intent", auto(&format!("{long_log}Why is the cache timeout so short?"), ""), "Unrelated harbour note number 7 about tides", false),
        ("long_middle_intent", auto(&format!("{long_log}Who owns the ferry ledger? {long_log}"), ""), "Brannoch Quill owns the ferry ledger", true),
        ("follow_up", auto("what about it?", "We were discussing Orla Venn and the kiln."), "Orla Venn maintains the kiln rota", true),
        ("follow_up", auto("what about it?", "We were discussing Orla Venn and the kiln."), "The garden server rack is painted green and sits by the shed", false),
        ("unnamed", auto("what did we decide about the glaze batches", ""), "Old kiln note from the parked history about glaze batches", true),
        ("unnamed", auto("what did we decide about the glaze batches", ""), "Kiln is related to Barn 3", false),
    ];
    let deadline = || Instant::now() + std::time::Duration::from_secs(120);
    let mut by: BTreeMap<&str, (usize, usize, usize, usize)> = BTreeMap::new();
    for (category, query, passage, relevant) in &pairs {
        let started = Instant::now();
        let logit = scorer.score(query, &[passage], deadline(), &mut std::time::Duration::default()).unwrap()[0];
        let admitted = f64::from(logit) >= SEMANTIC_TEXT_LOGIT_FLOOR;
        let entry = by.entry(category).or_default();
        match (relevant, admitted) {
            (true, true) => entry.0 += 1,
            (true, false) => entry.1 += 1,
            (false, true) => entry.2 += 1,
            (false, false) => entry.3 += 1,
        }
        eprintln!(
            "J3_SCORER category={category} relevant={relevant} logit={logit:.3} floor={SEMANTIC_TEXT_LOGIT_FLOOR} admitted={admitted} query_chars={} took={:?}",
            query.chars().count(),
            started.elapsed()
        );
    }
    for (category, (ta, fr, fa, tr)) in &by {
        eprintln!("J3_SCORER_SUMMARY {category}: true_admit={ta} false_reject={fr} false_admit={fa} true_reject={tr}");
    }
    // The J3 goal case end to end with the real scorer.
    let mut f = Fixture::new();
    for i in 0..125 {
        f.add(&format!("Unrelated harbour note number {i} about tides"), "knowledge", "2026-01-01T00:00:00Z", 0.5, 0.95, "personal");
    }
    for i in 0..40 {
        f.add(&format!("Kiln is related to Barn {i}"), "knowledge", "2026-01-01T00:00:00Z", 0.5, 0.1, "personal");
    }
    let fact = f.add("The kiln firing schedule is pinned inside the barn ledger beside the seed trays", "knowledge", "2026-01-01T00:00:00Z", 0.5, 0.7, "personal");
    gf_rebuild(&f, true);
    let real = |documents: &[&str], until: Instant| scorer.score("kiln", documents, until, &mut std::time::Duration::default());
    let (rows, t) = gf_recall_scored(&f, "kiln", "", None, 30 * SECOND, &real);
    let rows = rows.unwrap();
    let ids: Vec<&str> = rows.iter().filter_map(|r| r["id"].as_str()).collect();
    let unrelated = rows.iter().filter(|r| r["text"].as_str().is_some_and(|t| t.starts_with("Unrelated"))).count();
    eprintln!(
        "J3_REAL_GOAL lexical_behind_ineligible: fact_delivered={} unrelated_delivered={unrelated} returned={} scored={} status={}",
        ids.contains(&fact.as_str()), ids.len(), t["counts"]["scored_passages"], t["status"]
    );
    assert!(ids.contains(&fact.as_str()), "{rows:?}");
}
