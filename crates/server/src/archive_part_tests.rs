// The archive's part of an explicit recall runs beside the rest and for a limited time.
// Whatever keeps it from finishing costs its rows, never the result, and the result says so.
struct ArchivePart {
    f: Fixture,
    memory: String,
    // Messages: archived ones only their words or only their meaning can find, and a recent one.
    by_words: String,
    by_meaning: String,
    recent: String,
}
fn ap_fixture(built: bool) -> ArchivePart {
    let mut f = Fixture::new();
    let memory = f.add("The quartz calibration runs weekly.", "knowledge", "2026-10-20T00:00:00Z", 0.5, 0.9, "personal");
    let point = |event: &str, text: &str, tier, vector: &[f32; 768], seq| {
        raw_point_at(&f, event, ("synthetic", "user", text), json!({}), vector, tier, seq).chunk
    };
    let by_words = point("ap-words", "Moved the quartz crate to the shed", Tier::Cold, &ap_vector(0.2), 90_001);
    let by_meaning = point("ap-meaning", "The crystal is tuned every Monday", Tier::Cold, &ap_vector(0.85), 90_002);
    let recent = point("ap-recent", "Crystal tuning moved to noon", Tier::Hot, &ap_vector(0.8), 90_003);
    gf_rebuild(&f, built);
    ArchivePart { f, memory, by_words, by_meaning, recent }
}
fn ap_vector(cosine: f32) -> [f32; 768] {
    let mut vector = [0f32; 768];
    vector[0] = cosine;
    vector[1] = (1. - cosine * cosine).sqrt();
    vector
}
// A deep recall of "quartz": the ids it returns, its timings and what it took.
fn ap_deep(p: &ArchivePart, budget: std::time::Duration, score: &TextScore<'_>) -> (Vec<String>, Value, std::time::Duration) {
    let request = RecallRequest { query: "quartz".into(), effort: "deep".into(), limit: 10, ..Default::default() };
    let timings = RecallTimings::default();
    let started = Instant::now();
    let rows = Retrieval::passes(&p.f.projection, &request, &fp_vector(), started + budget, score, &timings);
    let took = started.elapsed();
    let value = timings.json_outcome(&request, took, rows.as_ref().err());
    let ids = rows.unwrap().iter().map(|r| r["id"].as_str().unwrap().to_owned()).collect();
    (ids, value, took)
}
fn ap_pass(documents: &[&str], _: Instant) -> Result<Vec<f32>> {
    Ok(vec![1.; documents.len()])
}
fn ap_label(t: &Value) -> [&str; 3] {
    ["status", "failure", "failure_tier"].map(|key| t[key].as_str().unwrap_or("-"))
}

#[test]
fn deep_recall_without_a_readable_archive_keeps_everything_else_and_says_so() {
    let has = |ids: &[String], wanted: &[&String]| wanted.iter().all(|id| ids.contains(id));
    let p = ap_fixture(true);
    let (ids, t, _) = ap_deep(&p, 20 * SECOND, &ap_pass);
    assert!(has(&ids, &[&p.memory, &p.by_words, &p.by_meaning, &p.recent]), "{ids:?}");
    assert_eq!(ap_label(&t), ["complete", "-", "-"], "{t}");
    // An archive change that cannot be indexed while another reader holds the archive.
    raw_point(&p.f, "ap-new", ("synthetic", "user", "Later crystal note"), json!({}), 0.86, 90_004);
    let (held, release) = (std::sync::mpsc::channel::<()>(), std::sync::mpsc::channel::<()>());
    let projection = p.f.projection.clone();
    let stuck = std::thread::scope(|scope| {
        scope.spawn(move || {
            projection.snapshot_until(false, true, Instant::now() + 20 * SECOND, |_, _| {
                held.0.send(()).unwrap();
                let _ = release.1.recv_timeout(20 * SECOND);
                Ok(())
            })
        });
        held.1.recv().unwrap();
        raw_point(&p.f, "ap-newer", ("synthetic", "user", "Latest crystal note"), json!({}), 0.87, 90_005);
        let stuck = ap_deep(&p, 3 * SECOND, &ap_pass);
        release.0.send(()).unwrap();
        stuck
    });
    let unbuilt = ap_fixture(false);
    let missing = ap_deep(&unbuilt, 20 * SECOND, &ap_pass);
    for (p, (ids, t, took), failure, limit) in
        [(&p, stuck, "deadline", 3 * SECOND), (&unbuilt, missing, "index_unavailable", 20 * SECOND)]
    {
        assert!(has(&ids, &[&p.memory, &p.by_words, &p.recent]), "{failure}: {ids:?}");
        assert!(!ids.contains(&p.by_meaning), "{failure}: {ids:?}");
        assert_eq!(ap_label(&t), ["archive_incomplete", failure, "cold"], "{t}");
        assert_eq!(t["cuts"][0]["ok"], true, "{t}");
        assert!(took < limit, "{failure}: {took:?}");
    }
}

#[test]
fn deep_recall_keeps_its_memories_when_reading_raw_passages_runs_out_of_time() {
    let p = ap_fixture(true);
    let raw = |documents: &[&str]| documents.iter().any(|d| d.to_lowercase().contains("crystal"));
    let slow = |documents: &[&str], until: Instant| {
        if !raw(documents) {
            return ap_pass(documents, until);
        }
        std::thread::sleep(until.saturating_duration_since(Instant::now()));
        Err(Error::Unavailable("Text passage scoring deadline expired"))
    };
    let (ids, t, took) = ap_deep(&p, 2 * SECOND, &slow);
    assert_eq!(ids, [p.memory.clone()]);
    assert_eq!(ap_label(&t), ["archive_incomplete", "deadline", "cold"], "{t}");
    assert!(took < 2 * SECOND, "{took:?}");
    // Any other failure still fails the recall.
    let broken = |documents: &[&str], until: Instant| {
        if !raw(documents) {
            return ap_pass(documents, until);
        }
        Err(Error::Unavailable("Text passage scoring returned invalid logits"))
    };
    let request = RecallRequest { query: "quartz".into(), effort: "deep".into(), limit: 10, ..Default::default() };
    let rows = Retrieval::passes(&p.f.projection, &request, &fp_vector(), Instant::now() + 20 * SECOND, &broken, &RecallTimings::default());
    assert!(matches!(rows, Err(Error::Unavailable("Text passage scoring returned invalid logits"))), "{rows:?}");
}

#[test]
fn explicit_lag_status_comes_from_the_cut_that_answered() {
    let p = ap_fixture(true);
    od2_lag(&p.f);
    while !p.f.projection.synchronize(Tier::Cold).unwrap() {}
    // No exact keyword hit. Rejecting the Hot passage forces a second cut.
    let request = RecallRequest { query: "mineral".into(), effort: "normal".into(), limit: 6, ..Default::default() };
    for catch_up in [false, true] {
        let timings = RecallTimings::default();
        let score = |documents: &[&str], _: Instant| {
            if catch_up {
                while !p.f.projection.follow(Tier::Hot)? {}
            }
            Ok(vec![-100.; documents.len()])
        };
        let start = Instant::now();
        Retrieval::passes(&p.f.projection, &request, &fp_vector(), start + 2 * SECOND, &score, &timings).unwrap();
        let outcome = timings.json_outcome(&request, start.elapsed(), None);
        assert_eq!(outcome["pass"], "archive", "{outcome}");
        let expected = if catch_up { ["complete", "-", "-"] } else { ["index_behind", "index_lag", "hot"] };
        assert_eq!(ap_label(&outcome), expected, "{outcome}");
    }
}

#[test]
fn a_tool_reply_says_when_the_archive_part_is_missing() {
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let reply = |p: &ArchivePart, query: &str, effort: &str| {
        use tower::ServiceExt;
        let mut state = crate::AppState::new(p.f.store.clone()).unwrap();
        state.recall = Some(Arc::new(TimedRecall(p.f.projection.clone())));
        let request = axum::http::Request::post("/mcp/")
            .header("host", "127.0.0.1:8765")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .body(axum::body::Body::from(
                json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
                    "name":"recall","arguments":{"query":query,"effort":effort}}})
                .to_string(),
            ))
            .unwrap();
        runtime.block_on(async {
            let response = crate::router(state).oneshot(request).await.unwrap();
            let bytes = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
            serde_json::from_slice::<Value>(&bytes).unwrap()["result"].clone()
        })
    };
    let p = ap_fixture(true);
    let mut state = crate::AppState::new(p.f.store.clone()).unwrap();
    state.recall = Some(Arc::new(TimedRecall(p.f.projection.clone())));
    od2_lag(&p.f);
    let response = runtime.block_on(call(&state, "GET", "/recall?q=quartz&effort=normal&limit=6", None));
    assert_eq!(response["recall_status"], "index_behind", "{response}");
    assert_eq!(response["recall_failure"], "index_lag");
    assert!(!response["memories"].as_array().unwrap().is_empty());
    let empty = runtime.block_on(call(&state, "GET", "/recall?q=quartz&scope=professional&effort=normal", None));
    assert_eq!(empty["memories"], json!([]), "{empty}");
    assert_eq!(empty["recall_status"], "index_behind");
    assert_eq!(empty["recall_failure"], "index_lag");
    // Deep asks both tiers. Report Hot lag even if Cold is also behind.
    let value = reply(&p, "quartz", "deep");
    assert_eq!(value["isError"], false, "{value}");
    assert!(value["content"][0]["text"].as_str().unwrap().contains(&p.memory));
    assert_eq!(value["structuredContent"]["recall_status"], "index_behind");
    assert_eq!(value["structuredContent"]["recall_failure"], "index_lag");
    assert!(value["content"][0]["text"].as_str().unwrap().contains("Repeat the search in a few seconds."));
    assert!(value["content"][0]["text"].as_str().unwrap().contains("archive of older conversations"));
    let (_, both, _) = ap_deep(&p, 5 * SECOND, &ap_pass);
    assert_eq!(ap_label(&both), ["index_behind", "index_lag", "hot"]);
    assert_eq!(both["cold_failure"], "index_lag");
    while !p.f.projection.synchronize(Tier::Hot).unwrap() {}
    let value = reply(&p, "quartz", "deep");
    assert_eq!(value["structuredContent"]["recall_status"], "archive_incomplete", "{value}");
    assert_eq!(value["structuredContent"]["recall_failure"], "index_lag");

    let label = "Partial result: the archive of older conversations was not searched in full, so something may be missing.";
    for (built, partial) in [(true, false), (false, true)] {
        let p = ap_fixture(built);
        let value = reply(&p, "quartz", "deep");
        let text = value["content"][0]["text"].as_str().unwrap();
        assert_eq!(value["isError"], false, "{value}");
        assert!(text.contains(&p.memory) && text.contains(&p.by_words), "{text}");
        assert_eq!(text.lines().last() == Some(label), partial, "{text}");
        // Without an answering memory an ordinary question needs the archive too, and says how
        // to search it in full.
        let ordinary = reply(&p, "zeppelin mooring", "normal");
        let ordinary = ordinary["content"][0]["text"].as_str().unwrap();
        let hint = format!("{label} Ask with effort=deep for the full search.");
        assert_eq!(ordinary.lines().last() == Some(hint.as_str()), partial, "{ordinary}");
        let fields = &value["structuredContent"];
        let shown = [&fields["recall_status"], &fields["recall_failure"]];
        let expected = if partial { [json!("archive_incomplete"), json!("index_unavailable")] } else { [Value::Null, Value::Null] };
        assert_eq!(shown, [&expected[0], &expected[1]], "{value}");
    }
}

// Rows of an ordinary question no memory answers, both ways of reading the archive's passages.
#[test]
fn an_ordinary_question_reads_only_the_passages_the_scorer_takes() {
    let f = Fixture::new();
    for n in 0..60 {
        // Every fourth holds the words asked for; the others are only near.
        let text = if n % 4 == 0 { format!("zeppelin mooring mast {n}") } else { format!("Airship note {n}") };
        let tier = if n % 5 == 0 { Tier::Hot } else { Tier::Cold };
        let text = if n % 9 == 7 { " ".to_owned() } else { text };
        // Two at each distance; some conversations are parked, one message is forgotten.
        let point = raw_point_at(&f, &format!("ship-{n}"), ("synthetic", "user", &text), json!({}), &ap_vector(0.95 - (n / 2) as f32 / 100.), tier, 91_000 + n);
        f.store.write(|tx| {
            if n % 7 == 3 {
                tx.sql().execute("INSERT INTO historical_parking(source,conversation_id,parked_through,live_seq,live_offset) \
                    SELECT source,conversation_id,seq,seq,0 FROM episodes WHERE id=?", [&point.episode])?;
                tx.touch_conversation("synthetic", &format!("ship-{n}"))?;
            } else if n == 5 {
                tx.sql().execute("INSERT INTO forgotten_sources VALUES('synthetic','ship-5','tree','fixture')", [])?;
            }
            Ok(())
        }).unwrap();
    }
    gf_rebuild(&f, true);
    for (limit, strict) in [(1, 12.), (3, 16.), (10, 12.), (10, 16.), (15, 19.)] {
        let run = |every: bool| {
            let request = RecallRequest { query: "zeppelin mooring".into(), effort: "normal".into(), limit, explain: limit == 10, ..Default::default() };
            READ_EVERY_HIT.with(|on| on.set(every));
            HYDRATE_CALLS.with(|n| n.set(0));
            let rows = Retrieval::passes(&f.projection, &request, &fp_vector(), Instant::now() + 20 * SECOND, &wr_score(strict), &RecallTimings::default());
            READ_EVERY_HIT.with(|on| on.set(false));
            (rows.unwrap().iter().map(wr_stable).collect::<Vec<_>>(), HYDRATE_CALLS.with(std::cell::Cell::get))
        };
        let ((old, all), (new, read)) = (run(true), run(false));
        assert_eq!(new, old, "limit {limit}");
        assert!(!new.is_empty() && read <= all, "limit {limit}: {read} of {all}");
        assert!(limit != 10 || read * 2 < all, "{read} of {all}");
    }
}

#[test]
fn an_ordinary_question_gives_the_archive_only_its_part_and_keeps_what_was_scored() {
    let f = Fixture::new();
    let near: Vec<String> = (0..25)
        .map(|n| raw_point_at(&f, &format!("ship-{n}"), ("synthetic", "user", &format!("Airship note {n}")), json!({}), &ap_vector(0.9 - n as f32 / 100.), Tier::Cold, 92_000 + n).chunk)
        .collect();
    gf_rebuild(&f, true);
    let request = RecallRequest { query: "zeppelin mooring".into(), effort: "normal".into(), limit: 25, ..Default::default() };
    // The first ten are scored. Then the time is over, and the scorer notices it late.
    let (started, calls, latest) = (Instant::now(), std::cell::Cell::new(0), std::cell::Cell::new(Duration::ZERO));
    let score = |documents: &[&str], until: Instant| {
        latest.set(latest.get().max(until - started));
        calls.set(calls.get() + 1);
        if calls.get() == 1 {
            return ap_pass(documents, until);
        }
        std::thread::sleep(until.saturating_duration_since(Instant::now()) + Duration::from_millis(100));
        Err(Error::Unavailable("Text passage scoring deadline expired"))
    };
    let timings = RecallTimings::default();
    let rows = Retrieval::passes(&f.projection, &request, &fp_vector(), started + 15 * SECOND, &score, &timings).unwrap();
    let told = timings.json_outcome(&request, started.elapsed(), None);
    assert_eq!(ap_label(&told), ["archive_incomplete", "deadline", "cold"], "{told}");
    // Three batches were read, the third is not sent to the scorer any more.
    let (rows, mut scored) = (ids(&rows), near[..10].to_vec());
    scored.sort();
    assert_eq!({ let mut rows = rows.clone(); rows.sort(); rows }, scored);
    assert_eq!(calls.get(), 2);
    // The whole request had 15 seconds, the archive's part 8.
    assert!(latest.get() < 9 * SECOND, "{:?}", latest.get());
}

#[test]
fn a_slow_disk_ends_reading_raw_passages_in_time_and_what_was_read_is_scored() {
    let f = Fixture::new();
    // Forty that hold the words asked for and forty that are only near.
    for n in 0..80 {
        let text = if n % 2 == 0 { format!("zeppelin mooring mast {n}") } else { format!("Airship note {n}") };
        raw_point_at(&f, &format!("ship-{n}"), ("synthetic", "user", &text), json!({}), &ap_vector(0.95 - n as f32 / 400.), Tier::Cold, 93_000 + n);
    }
    gf_rebuild(&f, true);
    for effort in ["normal", "deep"] {
        let request = RecallRequest { query: "zeppelin mooring".into(), effort: effort.into(), limit: 40, ..Default::default() };
        let (timings, near) = (RecallTimings::default(), std::cell::Cell::new(0));
        let score = |documents: &[&str], until: Instant| {
            near.set(near.get() + documents.iter().filter(|d| d.contains("Airship")).count());
            ap_pass(documents, until)
        };
        READ_PAUSE.with(|pause| pause.set(Duration::from_millis(150)));
        let started = Instant::now();
        let rows = Retrieval::passes(&f.projection, &request, &fp_vector(), started + 4 * SECOND, &score, &timings);
        READ_PAUSE.with(|pause| pause.set(Duration::ZERO));
        let took = started.elapsed();
        let told = timings.json_outcome(&request, took, rows.as_ref().err());
        assert_eq!(ap_label(&told), ["archive_incomplete", "deadline", "cold"], "{effort}: {told}");
        assert!(!rows.unwrap().is_empty() && near.get() > 0, "{effort}: {told}");
        assert!(took < 4 * SECOND, "{effort}: {took:?}");
    }
}
