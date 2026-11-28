// J1 cap fixture: real pinned EmbeddingGemma 2 vectors over synthetic memories, the real
// automatic two-cut path (`Retrieval::passes`), and the same request embedded uncapped
// (today's text) and token-bounded at 64/96/128. A hit is a delivered connected offer:
// the target fact as a row or a cited connection; `via` records how (a row's `match`, or
// `connection`), since name and lexical paths read the full prompt in every variant. The
// scorer is constant (no reranker assets), identical for every variant, so the bounded
// text's effect on the reranker is NOT measured here. Debug build: tokenizer timings are
// debug-slow, ORT inference is the native library. Run:
// `MEMENTO_MODEL_DIR=… MEMENTO_ORT_LIBRARY=… cargo test -p memento-server j1_query_cap -- --ignored --nocapture`.
fn j1_log_line(i: usize) -> String {
    format!(
        "2026-03-{:02} 12:{:02}:{:02} INFO worker-{} processed batch {i} in {} ms queue depth {}",
        i % 28 + 1,
        i % 60,
        (i * 7) % 60,
        i % 5,
        20 + (i * 13) % 300,
        (i * 3) % 40
    )
}
// Log lines until the text holds at least `tokens` EmbeddingGemma tokens.
fn j1_logs(model: &EmbeddingModel, tokens: usize, from: usize) -> String {
    let mut text = String::new();
    let mut i = from;
    while model.tokens(&text).unwrap() < tokens {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&j1_log_line(i));
        i += 1;
    }
    text
}
struct J1Case {
    case: String,
    query: String,
    context: String,
    target: String,
    target_text: &'static str,
    // A case whose uncapped query must deliver, or the fixture itself is broken.
    baseline: bool,
}
#[test]
#[ignore = "requires explicitly supplied pinned EmbeddingGemma assets and ORT; no download"]
fn j1_query_cap_fixture() {
    let dir = std::env::var_os("MEMENTO_MODEL_DIR").expect("explicit model assets");
    let runtime = std::env::var_os("MEMENTO_ORT_LIBRARY").expect("explicit pinned runtime");
    let model = EmbeddingModel::load(memento_embedding::ModelConfig::new(dir, runtime)).unwrap();
    let mut f = Fixture::new();
    let doc = |f: &mut Fixture, text: &str, kind: &str| {
        let vector = model.encode_document(text, None).unwrap();
        f.add_vector(text, kind, "2026-01-02T00:00:00Z", 0.5, &vector, "personal")
    };
    for d in [
        "The bicycle tyres are pumped to 4 bar before long rides.",
        "Sourdough starter is fed with rye flour every morning.",
        "The rental car must be returned with a full tank.",
        "Tax documents are kept in the blue folder in the study.",
        "The cat's vaccination is due every March.",
        "Wi-Fi in the guest room uses the second access point.",
        "Running shoes are replaced after about 800 kilometres.",
        "The dentist appointment reminder goes out two days before.",
        "The balcony tomatoes are watered every evening in July.",
        "Train tickets to the coast are cheapest on Wednesdays.",
        "The spare house key is with the neighbour at number 12.",
        "Library books are due back after three weeks.",
        "The printer cartridge model is listed on the inside cover.",
        "Monthly rent is transferred on the first working day.",
        "The garden hose connector leaks unless tightened by hand.",
        "Кофемашину чистят от накипи раз в месяц.",
        "Парковка у офиса бесплатна после семи вечера.",
        "Ключи от подвала висят в прихожей.",
        "The weekly team sync moved to Monday at ten.",
        "The laptop warranty ends in September next year.",
        "Worker batch processing logs are rotated every Sunday.",
    ] {
        doc(&mut f, d, "knowledge");
    }
    const GLAZE: &str = "The stoneware glaze is fired at 1240 degrees Celsius in the back kiln.";
    const INVOICE: &str = "The quarterly invoice for the greenhouse sensors is paid from the facilities budget.";
    const CHOIR: &str = "Choir rehearsal in the parish hall starts at 19:00 on Thursdays.";
    const JOURNAL: &str = "Журнал обжига ведёт Брин Кэллоуэй каждую пятницу.";
    const ROTA: &str = "Orla Venn manages the kiln rota for the studio.";
    let glaze = doc(&mut f, GLAZE, "knowledge");
    let invoice = doc(&mut f, INVOICE, "knowledge");
    let choir = doc(&mut f, CHOIR, "knowledge");
    let journal = doc(&mut f, JOURNAL, "knowledge");
    let bryn = doc(&mut f, "Брин Кэллоуэй", "person");
    f.connect(&bryn, &journal);
    let rota = doc(&mut f, ROTA, "knowledge");
    let orla = doc(&mut f, "Orla Venn", "person");
    f.connect(&orla, &rota);
    gf_rebuild(&f, false);
    let case = |case: String, query: String, context: String, target: &str, target_text, baseline| J1Case {
        case,
        query,
        context,
        target: target.to_owned(),
        target_text,
        baseline,
    };
    let ask = "Which budget pays the quarterly greenhouse sensor invoice?";
    let mut cases = vec![
        case("unnamed_semantic".into(), "How hot does the kiln get for the stoneware glaze?".into(), String::new(), &glaze, GLAZE, true),
        case("cyrillic".into(), "Кто ведёт журнал обжига по пятницам?".into(), String::new(), &journal, JOURNAL, true),
        case("short_intent".into(), ask.into(), String::new(), &invoice, INVOICE, true),
    ];
    // Length bands around and above the cap, intent at head, middle and tail.
    for band in [120, 200, 400, 1000] {
        let half = j1_logs(&model, band / 2, 0);
        let other = j1_logs(&model, band / 2, 500);
        cases.push(case(format!("head_{band}"), format!("{ask}\n{half}\n{other}"), String::new(), &invoice, INVOICE, false));
        cases.push(case(format!("middle_{band}"), format!("{half}\n{ask}\n{other}"), String::new(), &invoice, INVOICE, false));
        cases.push(case(format!("tail_{band}"), format!("{half}\n{other}\n{ask}"), String::new(), &invoice, INVOICE, false));
    }
    // Follow-ups: the previous message names the referent 20-40 tokens before its end.
    let referent = "We talked about the choir rehearsal in the parish hall on Thursdays, and then about who \
                    brings the sheet music, the folding chairs and the tea urn for the break.";
    cases.push(case("follow_up_short".into(), "and what time does it start?".into(), referent.into(), &choir, CHOIR, true));
    cases.push(case(
        "follow_up_long_context".into(),
        "and what time does it start?".into(),
        format!("{}\n{referent}", j1_logs(&model, 300, 0)),
        &choir,
        CHOIR,
        false,
    ));
    cases.push(case(
        "named_in_long_middle".into(),
        format!("{}\nWhat does Orla Venn handle at the studio?\n{}", j1_logs(&model, 200, 0), j1_logs(&model, 200, 500)),
        String::new(),
        &rota,
        ROTA,
        false,
    ));
    // One long paste, for timing.
    cases.push(case("timing_4000".into(), format!("{}\n{ask}", j1_logs(&model, 4000, 0)), String::new(), &invoice, INVOICE, false));
    let score = |documents: &[&str], _: Instant| Ok(vec![1.; documents.len()]);
    let variants = ["uncapped", "cap64", "cap96", "cap128"];
    let mut hits = std::collections::BTreeMap::<&str, Vec<String>>::new();
    for case in &cases {
        let target_vector = model.encode_document(case.target_text, None).unwrap();
        for name in variants {
            let started = Instant::now();
            let text = match name.strip_prefix("cap") {
                None => automatic_query(&case.query, &case.context),
                Some(cap) => bounded_automatic_query(&model, &case.query, &case.context, cap.parse().unwrap()).unwrap(),
            };
            let cut = started.elapsed();
            let mut timing = memento_embedding::QueryTiming::default();
            let vector = model.foreground().encode_query_timed(&text, &mut timing).unwrap();
            let cosine: f32 = vector.iter().zip(target_vector.iter()).map(|(a, b)| a * b).sum();
            let request = RecallRequest {
                query: case.query.clone(),
                context: case.context.clone(),
                effort: "cheap".into(),
                limit: 6,
                automatic: true,
                ..Default::default()
            };
            let rows = Retrieval::passes(&f.projection, &request, &vector, Instant::now() + 10 * SECOND, &score, &RecallTimings::default())
                .unwrap();
            let via = rows.iter().find_map(|r| {
                if r["id"] == case.target.as_str() {
                    Some(r["match"].as_str().unwrap_or("row").to_owned())
                } else {
                    gf_connections(r).contains(&case.target).then(|| "connection".to_owned())
                }
            });
            if via.is_some() {
                hits.entry(name).or_default().push(case.case.clone());
            }
            println!(
                "J1_CAP {}",
                json!({
                    "case": case.case, "variant": name, "hit": via.is_some(), "via": via, "cosine": cosine,
                    "above_floor": f64::from(cosine) >= AUTO_FLOOR, "query_tokens": timing.tokens,
                    "cut_us": cut.as_micros(), "lane_wait_us": timing.lane_wait.as_micros(),
                    "tokenize_us": timing.tokenize.as_micros(), "inference_us": timing.inference.as_micros(),
                    "rows": rows.len(),
                })
            );
        }
    }
    println!("J1_SUMMARY {}", json!(hits));
    let base = hits.get("uncapped").cloned().unwrap_or_default();
    for case in cases.iter().filter(|c| c.baseline) {
        assert!(base.contains(&case.case), "fixture broken: uncapped misses {}: {hits:?}", case.case);
    }
    // Goal check at the chosen cap: every case the uncapped query delivers is still delivered.
    let chosen = format!("cap{AUTO_QUERY_TOKENS}");
    let got = hits.get(chosen.as_str()).cloned().unwrap_or_default();
    for case in &base {
        assert!(got.contains(case), "{chosen} loses {case}: {hits:?}");
    }
}
