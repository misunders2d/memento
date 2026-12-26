// J1 under real deadlines (pass 4). Real pinned EmbeddingGemma 2 vectors over synthetic
// memories, the real passage scorer when `MEMENTO_TEXT_RERANKER_TEST_ASSETS` is given (else a
// constant scorer, printed as such), and the real automatic request shape: one 15-second
// deadline (lib.rs) over the query encode and both recall cuts. Variants:
// - `uncapped`: today's text, `encode_query_until` (main's behaviour);
// - `adaptive`: `encode_query_within` (full text unless it cannot finish before the reserve).
// `adaptive_cold` runs first on a fresh lane (no cost observations; the fallback is the
// deadline), `adaptive` after the per-length timings have been observed.
// A hit is the target fact delivered as a row or a cited connection. "Within 3 s" = hit and
// the whole request took at most 3 s (the bridge's wait); "within 15 s" = hit and the request
// finished inside its deadline (the detached worker's late window). Run (release build):
// `MEMENTO_MODEL_DIR=… MEMENTO_ORT_LIBRARY=… [MEMENTO_TEXT_RERANKER_TEST_ASSETS=…] cargo test
// --release -p memento-server --lib j1_deadline -- --ignored --nocapture --test-threads 1`.
fn j1d_log_line(i: usize) -> String {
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
fn j1d_logs(model: &EmbeddingModel, tokens: usize, from: usize) -> String {
    let mut lines = Vec::new();
    let mut i = from;
    // Grow in steps, then trim: one tokenization per step keeps long builds cheap.
    loop {
        let text = lines.join("\n");
        let have = model.tokens(&text).unwrap();
        if have >= tokens {
            return text;
        }
        let step = ((tokens - have) / 40).max(1);
        for _ in 0..step {
            lines.push(j1d_log_line(i));
            i += 1;
        }
    }
}
struct J1dCase {
    case: String,
    query: String,
    context: String,
    target: String,
}
fn j1d_hit(rows: &[Value], target: &str) -> Option<String> {
    rows.iter().find_map(|r| {
        if r["id"] == target {
            Some(r["match"].as_str().unwrap_or("row").to_owned())
        } else {
            gf_connections(r).contains(&target.to_owned()).then(|| "connection".to_owned())
        }
    })
}
#[test]
#[ignore = "requires explicitly supplied pinned EmbeddingGemma assets and ORT; no download"]
fn j1_deadline_fixture() {
    let dir = std::env::var_os("MEMENTO_MODEL_DIR").expect("explicit model assets");
    let runtime = std::env::var_os("MEMENTO_ORT_LIBRARY").expect("explicit pinned runtime");
    let samples: usize = std::env::var("J1D_SAMPLES").ok().and_then(|s| s.parse().ok()).unwrap_or(3);
    let model = EmbeddingModel::load(memento_embedding::ModelConfig::new(dir, runtime.clone())).unwrap();
    let scorer = std::env::var_os("MEMENTO_TEXT_RERANKER_TEST_ASSETS").map(|root| {
        let threads = std::env::var("MEMENTO_TEXT_SCORER_THREADS").ok().and_then(|s| s.parse().ok()).unwrap_or(1);
        crate::text_reranker::TextReranker::load(std::path::Path::new(&root), std::path::Path::new(&runtime), 1, threads).unwrap()
    });
    println!("J1D_SETUP {}", json!({"scorer": if scorer.is_some() { "real" } else { "constant" }, "samples": samples}));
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
    let glaze = doc(&mut f, "The stoneware glaze is fired at 1240 degrees Celsius in the back kiln.", "knowledge");
    let invoice = doc(&mut f, "The quarterly invoice for the greenhouse sensors is paid from the facilities budget.", "knowledge");
    let choir = doc(&mut f, "Choir rehearsal in the parish hall starts at 19:00 on Thursdays.", "knowledge");
    let journal = doc(&mut f, "Журнал обжига ведёт Брин Кэллоуэй каждую пятницу.", "knowledge");
    let bryn = doc(&mut f, "Брин Кэллоуэй", "person");
    f.connect(&bryn, &journal);
    let rota = doc(&mut f, "Orla Venn manages the kiln rota for the studio.", "knowledge");
    let orla = doc(&mut f, "Orla Venn", "person");
    f.connect(&orla, &rota);
    gf_rebuild(&f, true);
    let case = |case: String, query: String, context: String, target: &str| J1dCase { case, query, context, target: target.to_owned() };
    let ask = "Which budget pays the quarterly greenhouse sensor invoice?";
    let mut cases = vec![
        case("unnamed_semantic".into(), "How hot does the kiln get for the stoneware glaze?".into(), String::new(), &glaze),
        case("cyrillic".into(), "Кто ведёт журнал обжига по пятницам?".into(), String::new(), &journal),
        case("short_intent".into(), ask.into(), String::new(), &invoice),
    ];
    for band in [120, 200, 400, 1000] {
        let half = j1d_logs(&model, band / 2, 0);
        let other = j1d_logs(&model, band / 2, 500);
        cases.push(case(format!("head_{band}"), format!("{ask}\n{half}\n{other}"), String::new(), &invoice));
        cases.push(case(format!("middle_{band}"), format!("{half}\n{ask}\n{other}"), String::new(), &invoice));
        cases.push(case(format!("tail_{band}"), format!("{half}\n{other}\n{ask}"), String::new(), &invoice));
    }
    let referent = "We talked about the choir rehearsal in the parish hall on Thursdays, and then about who \
                    brings the sheet music, the folding chairs and the tea urn for the break.";
    cases.push(case("follow_up_short".into(), "and what time does it start?".into(), referent.into(), &choir));
    cases.push(case(
        "follow_up_long_context".into(),
        "and what time does it start?".into(),
        format!("{}\n{referent}", j1d_logs(&model, 300, 0)),
        &choir,
    ));
    let named = |tokens: usize| format!("{}\nWhat does Orla Venn handle at the studio?\n{}", j1d_logs(&model, tokens / 2, 0), j1d_logs(&model, tokens / 2, 500));
    cases.push(case("named_in_long_middle".into(), named(400), String::new(), &rota));
    // Very long pastes: intent at the tail (bounded keeps it), named middle (names read the
    // full prompt), unnamed middle (bounded loses it; uncapped cannot finish).
    cases.push(case("tail_4000".into(), format!("{}\n{ask}", j1d_logs(&model, 4000, 0)), String::new(), &invoice));
    cases.push(case("named_middle_4000".into(), named(4000), String::new(), &rota));
    // Unnamed middle intent around the full-encode threshold (just under / just over the budget).
    for band in [2000, 3000, 4000] {
        cases.push(case(format!("middle_{band}"), format!("{}\n{ask}\n{}", j1d_logs(&model, band / 2, 0), j1d_logs(&model, band / 2, 500)), String::new(), &invoice));
    }
    let constant = |documents: &[&str], _: Instant| Ok(vec![1.; documents.len()]);
    let run = |case: &J1dCase, variant: &str, sample: usize| -> (bool, bool) {
        let request = RecallRequest {
            query: case.query.clone(),
            context: case.context.clone(),
            effort: "cheap".into(),
            limit: 6,
            automatic: true,
            ..Default::default()
        };
        let started = Instant::now();
        let deadline = started + 15 * SECOND;
        let text = effective_query(&request);
        let mut timing = memento_embedding::QueryTiming::default();
        let encoded = if variant == "uncapped" {
            model.foreground().encode_query_until(&text, Some(deadline), &mut timing).map(|v| (v, text.clone()))
        } else {
            let fallback = || bounded_automatic_query(&model, &request.query, &request.context, AUTO_QUERY_TOKENS);
            model
                .foreground()
                .encode_query_within(&text, &fallback, deadline, AUTO_ENCODE_RESERVE, &mut timing)
                .map(|(v, bounded)| (v, bounded.unwrap_or(text.clone())))
        };
        let encode_us = started.elapsed().as_micros();
        let timings = RecallTimings::default();
        let rows = encoded.map_err(|e| format!("{e:?}")).and_then(|(vector, query)| {
            let real = |documents: &[&str], until: Instant| {
                let mut waited = Duration::ZERO;
                scorer.as_ref().unwrap().score(&query, documents, until, &mut waited)
            };
            let score: &TextScore<'_> = if scorer.is_some() { &real } else { &constant };
            Retrieval::passes(&f.projection, &request, &vector, deadline, score, &timings).map_err(|e| format!("{e:?}"))
        });
        let total = started.elapsed();
        let via = rows.as_ref().ok().and_then(|rows| j1d_hit(rows, &case.target));
        let (in3, in15) = (via.is_some() && total <= 3 * SECOND, via.is_some() && total <= 15 * SECOND);
        println!(
            "J1D_CASE {}",
            json!({
                "case": case.case, "variant": variant, "sample": sample, "hit": via.is_some(), "via": via,
                "within_3s": in3, "within_15s": in15, "ok": rows.is_ok(), "error": rows.as_ref().err(),
                "status": timings.status(), "total_us": total.as_micros(), "encode_us": encode_us,
                "bounded": timing.bounded, "tokens": timing.tokens, "full_tokens": timing.full_tokens,
                "lane_wait_us": timing.lane_wait.as_micros(), "tokenize_us": timing.tokenize.as_micros(),
                "inference_us": timing.inference.as_micros(),
            })
        );
        (in3, in15)
    };
    let mut score = std::collections::BTreeMap::<String, [usize; 2]>::new();
    let mut tally = |variant: &str, case: &str, (in3, in15): (bool, bool)| {
        let entry = score.entry(format!("{variant}/{case}")).or_default();
        entry[0] += usize::from(in3);
        entry[1] += usize::from(in15);
    };
    // 1. Fresh lane: no cost observations yet (the deadline fallback is all it has).
    for case in &cases {
        let got = run(case, "adaptive_cold", 0);
        tally("adaptive_cold", &case.case, got);
    }
    // 2. Per-length encode timings (no deadline), release build, `samples` each.
    for band in [16, 120, 250, 500, 1000, 2000, 3000, 4000] {
        let text = if band == 16 { ask.to_owned() } else { j1d_logs(&model, band, 900) };
        for sample in 0..samples {
            let mut timing = memento_embedding::QueryTiming::default();
            model.foreground().encode_query_timed(&text, &mut timing).unwrap();
            println!(
                "J1D_TIMING {}",
                json!({"band": band, "sample": sample, "tokens": timing.tokens, "tokenize_us": timing.tokenize.as_micros(), "inference_us": timing.inference.as_micros()})
            );
        }
    }
    // 3. Uncapped and warm adaptive, interleaved per case and sample.
    for sample in 0..samples {
        for case in &cases {
            for variant in ["uncapped", "adaptive"] {
                let got = run(case, variant, sample);
                tally(variant, &case.case, got);
            }
        }
    }
    println!("J1D_SUMMARY {}", json!(score));
    let total = |variant: &str, i: usize| score.iter().filter(|(k, _)| k.starts_with(&format!("{variant}/"))).map(|(_, v)| v[i]).sum::<usize>();
    let lost: Vec<_> = cases
        .iter()
        .filter(|c| (0..2).any(|i| score[&format!("adaptive/{}", c.case)][i] < score[&format!("uncapped/{}", c.case)][i]))
        .map(|c| c.case.clone())
        .collect();
    println!(
        "J1D_GATE {}",
        json!({
            "uncapped_within_3s": total("uncapped", 0), "adaptive_within_3s": total("adaptive", 0),
            "uncapped_within_15s": total("uncapped", 1), "adaptive_within_15s": total("adaptive", 1),
            "cases_x_samples": cases.len() * samples, "adaptive_cold_within_3s": total("adaptive_cold", 0),
            "adaptive_cold_within_15s": total("adaptive_cold", 1), "cases": cases.len(),
            "cases_adaptive_below_uncapped": lost,
        })
    );
}
