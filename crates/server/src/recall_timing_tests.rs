// HTTP `/recall` stage timings over the real two-cut ranking path.
// Query vectors are synthetic and the passage scorer always passes.
struct TimedRecall(Arc<Projection>);
impl crate::Recall for TimedRecall {
    fn recall(&self, request: &RecallRequest, deadline: Instant) -> Result<Vec<Value>> {
        self.recall_timed(request, deadline, &RecallTimings::default())
    }
    fn recall_timed(&self, request: &RecallRequest, deadline: Instant, timings: &RecallTimings) -> Result<Vec<Value>> {
        let mut vector = [0.; 768];
        vector[0] = 1.;
        let score = |documents: &[&str], _: Instant| Ok(vec![1.; documents.len()]);
        Retrieval::passes(&self.0, request, &vector, deadline, &score, timings)
    }
    fn ready(&self) -> bool { true }
}
fn timed_state(f: &Fixture) -> crate::AppState {
    for tier in [Tier::Hot, Tier::Cold] {
        f.projection.rebuild(tier, &AtomicBool::new(false)).unwrap();
    }
    let mut state = crate::AppState::new(f.store.clone()).unwrap();
    state.recall = Some(Arc::new(TimedRecall(f.projection.clone())));
    state
}
// Names-first early pass double: the bounded query stood in for the prompt.
struct EarlyRecall(Arc<Projection>, bool);
impl crate::Recall for EarlyRecall {
    fn recall(&self, request: &RecallRequest, deadline: Instant) -> Result<Vec<Value>> {
        self.recall_timed(request, deadline, &RecallTimings::default())
    }
    fn recall_timed(&self, request: &RecallRequest, deadline: Instant, timings: &RecallTimings) -> Result<Vec<Value>> {
        if request.early {
            timings.early();
        }
        if self.1 {
            timings.incomplete("archive_incomplete", "deadline");
        }
        TimedRecall(self.0.clone()).recall_timed(request, deadline, timings)
    }
    fn ready(&self) -> bool { true }
}
#[test]
fn early_pass_is_labelled_semantic_pending_never_complete_and_automatic_only() {
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let mut f = Fixture::new();
    f.add("The quartz calibration runs weekly.", "knowledge", "2026-10-20T00:00:00Z", 0.5, 0.9, "personal");
    let mut state = timed_state(&f);
    state.recall = Some(Arc::new(EarlyRecall(f.projection.clone(), false)));
    let path = "/recall?q=quartz&effort=cheap&limit=6&automatic=true&early=true&explain=true";
    let body = runtime.block_on(call(&state, "GET", path, None));
    assert!(!body["memories"].as_array().unwrap().is_empty(), "{body}");
    assert_eq!((&body["recall_stage"], &body["recall_status"], &body["recall_failure"]),
               (&json!("early"), &json!("semantic_pending"), &json!("pending")));
    assert_eq!((&body["timings"]["early"], &body["timings"]["status"], &body["timings"]["failure"]),
               (&json!(true), &json!("semantic_pending"), &json!("pending")));
    // The full request of the same demand is an ordinary automatic request.
    let full = runtime.block_on(call(&state, "GET", "/recall?q=quartz&effort=cheap&limit=6&automatic=true", None));
    assert!(full.get("recall_stage").is_none() && full.get("recall_status").is_none(), "{full}");
    // A failed part keeps its own status on an early pass; the stage still says early.
    state.recall = Some(Arc::new(EarlyRecall(f.projection.clone(), true)));
    let failed = runtime.block_on(call(&state, "GET", path, None));
    assert_eq!((&failed["recall_stage"], &failed["recall_status"]), (&json!("early"), &json!("archive_incomplete")));
    // Explicit recall has no early pass.
    let (status, _) = runtime.block_on(call_status(&state, "GET", "/recall?q=quartz&early=true", None));
    assert_eq!(status, axum::http::StatusCode::UNPROCESSABLE_ENTITY);
}
fn us(timings: &Value, stage: &str) -> u64 {
    timings["stages_us"][stage].as_u64().unwrap()
}

#[test]
fn explain_reports_stage_timings_and_the_log_line_has_no_request_text() {
    use crate::recall_timings::{COUNTS, LOGGED, STAGES};
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let (query, context) = ("Zyxwquartzsentinel", "Qvbnprivatecontextsentinel");
    let mut f = Fixture::new();
    f.add("The quartz calibration runs weekly.", "knowledge", "2026-10-20T00:00:00Z", 0.5, 0.9, "personal");
    let state = timed_state(&f);
    let path = format!("/recall?q={query}&context={context}&effort=cheap&limit=6&automatic=true&scope=personal");
    let plain = runtime.block_on(call(&state, "GET", &path, None));
    assert!(plain.get("timings").is_none());
    let body = runtime.block_on(call(&state, "GET", &format!("{path}&explain=true"), None));
    let timings = &body["timings"];
    let mut keys: Vec<&str> = timings.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["additive", "automatic", "counts", "coverage", "cuts", "early", "effort", "failure", "failure_tier", "index_caught_up", "limit", "pass", "scope", "stages_us", "status", "total_us"]);
    assert_eq!((&timings["failure"], &timings["failure_tier"], &timings["status"]), (&Value::Null, &Value::Null, &json!("complete")));
    assert!(body.get("recall_status").is_none() && plain.get("recall_status").is_none());
    assert_eq!(timings["cuts"].as_array().unwrap().len(), 1);
    assert_eq!((&timings["cuts"][0]["pass"], &timings["cuts"][0]["ok"]), (&json!("hot"), &json!(true)));
    for (group, expected) in [("stages_us", STAGES), ("counts", COUNTS)] {
        let mut names: Vec<&str> = timings[group].as_object().unwrap().keys().map(String::as_str).collect();
        let mut expected = expected.to_vec();
        names.sort_unstable();
        expected.sort_unstable();
        assert_eq!(names, expected, "{group}");
    }
    assert_eq!((&timings["effort"], &timings["automatic"], &timings["limit"], &timings["scope"]), (&json!("cheap"), &json!(true), &json!(6), &json!("personal")));
    assert_eq!(timings["pass"], "hot");
    let counts = &timings["counts"];
    assert_eq!(counts["passes"], 1);
    assert_eq!((&counts["query_chars"], &counts["context_chars"]), (&json!(query.len()), &json!(context.len())));
    assert_eq!(counts["returned"], body["memories"].as_array().unwrap().len());
    assert_eq!(stripped(body["memories"].as_array().unwrap()), stripped(plain["memories"].as_array().unwrap()));
    assert!(counts["ann_hits"].as_u64().unwrap() >= 1 && counts["returned"].as_u64().unwrap() >= 1);
    assert!(counts["scorer_calls"].as_u64().unwrap() >= 1 && counts["scored_passages"].as_u64().unwrap() >= 1);
    // Measured stages are disjoint intervals inside their pass wall; the scorer overlaps validation.
    let outside = ["queue", "embedding", "embedding_lane_wait", "embedding_tokenize", "embedding_inference", "first_pass", "archive_pass", "scorer", "scorer_lock_wait", "keyword_sql",
        "names_posting", "names_alias", "names_load", "names_render", "names_common", "partial_posting", "partial_alias", "partial_population", "partial_df", "partial_vectors", "partial_place",
        "connection_related", "connection_check", "connection_alias", "connection_render"];
    // Debate 2 item 2: the name-SQL families are nested in their stages.
    let nested = |names: &[&str]| names.iter().map(|s| us(timings, s)).sum::<u64>();
    assert!(nested(&["names_posting", "names_alias", "names_load", "names_render", "names_common"]) <= us(timings, "name_anchors"), "{timings}");
    assert!(nested(&["partial_posting", "partial_alias", "partial_population", "partial_df", "partial_vectors", "partial_place"]) <= us(timings, "partial_anchors"), "{timings}");
    assert!(nested(&["connection_related", "connection_check", "connection_render"]) <= us(timings, "rows") + us(timings, "additive"), "{timings}");
    assert!(us(timings, "connection_alias") <= us(timings, "connection_check"), "{timings}");
    // P0: keyword SQL is measured inside the lexical and additive stages.
    assert!(us(timings, "keyword_sql") <= us(timings, "lexical") + us(timings, "additive"), "{timings}");
    let inside: u64 = STAGES.iter().filter(|s| !outside.contains(*s)).map(|s| us(timings, s)).sum();
    assert!(inside <= us(timings, "first_pass"), "{timings}");
    assert!(us(timings, "scorer") <= us(timings, "validation") + us(timings, "fallback"), "{timings}");
    assert!(us(timings, "queue") + us(timings, "first_pass") <= timings["total_us"].as_u64().unwrap(), "{timings}");
    // An unscoped automatic request stays on Hot pass 1 (no archive cut);
    // an unscoped explicit request without a relevant memory takes the archive cut.
    let mut empty = Fixture::new();
    empty.add("Unrelated harbor schedule note.", "knowledge", "2026-10-18T00:00:00Z", 0.5, 0.2, "personal");
    let auto_hot = runtime.block_on(call(&timed_state(&empty), "GET", &format!("/recall?q={query}&automatic=true&explain=true"), None));
    assert_eq!((&auto_hot["timings"]["pass"], &auto_hot["timings"]["counts"]["passes"]), (&json!("hot"), &json!(1)));
    let archive = runtime.block_on(call(&timed_state(&empty), "GET", &format!("/recall?q={query}&automatic=false&explain=true"), None));
    let timings = &archive["timings"];
    assert_eq!((&timings["pass"], &timings["counts"]["passes"], &timings["scope"]), (&json!("archive"), &json!(2), &json!("all")));
    assert!(us(timings, "archive_pass") <= timings["total_us"].as_u64().unwrap());
    let passes: Vec<&Value> = timings["cuts"].as_array().unwrap().iter().map(|c| &c["pass"]).collect();
    assert_eq!(passes, [&json!("hot"), &json!("archive")]);
    // An archive that cannot be searched (never built) makes the result partial, by fixed class
    // and tier only.
    let mut down = Fixture::new();
    down.add("Unrelated harbor schedule note.", "knowledge", "2026-10-18T00:00:00Z", 0.5, 0.2, "personal");
    down.projection.rebuild(Tier::Hot, &AtomicBool::new(false)).unwrap();
    let mut cold_down = crate::AppState::new(down.store.clone()).unwrap();
    cold_down.recall = Some(Arc::new(TimedRecall(down.projection.clone())));
    // A context length no other test uses identifies this request's line in the shared log.
    let marker = "zq".repeat(173);
    let partial = runtime.block_on(call(&cold_down, "GET", &format!("/recall?q={query}&context={marker}&automatic=false&explain=true"), None));
    assert_eq!((&partial["recall_status"], &partial["recall_failure"]), (&json!("archive_incomplete"), &json!("index_unavailable")), "{partial}");
    let line = LOGGED.lock().unwrap().iter()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|line| line["timings"]["counts"]["context_chars"] == marker.len())
        .collect::<Vec<_>>();
    assert_eq!(line.len(), 1, "exactly this request's line: {line:?}");
    let line = &line[0];
    assert_eq!((&line["timings"]["failure"], &line["timings"]["failure_tier"], &line["timings"]["status"]), (&json!("index_unavailable"), &json!("cold"), &json!("archive_incomplete")), "{partial} {line}");
    assert_eq!((&line["ok"], &line["timings"]["cuts"][1]["ok"]), (&json!(true), &json!(true)));
    // The log line is exactly the response object; no request text reaches it.
    let logged = LOGGED.lock().unwrap().clone();
    for expected in [&body["timings"], &archive["timings"]] {
        assert!(logged.iter().any(|line| serde_json::from_str::<Value>(line).unwrap() == json!({"event":"recall_timing","ok":true,"timings":expected})));
    }
    let ids: Vec<&str> = body["memories"].as_array().unwrap().iter().map(|r| r["id"].as_str().unwrap()).collect();
    assert!(!ids.is_empty());
    for line in &logged {
        assert!(!line.contains(query) && !line.contains(context) && !line.contains("quartz") && !line.contains("harbor"), "{line}");
        assert!(ids.iter().all(|id| !line.contains(id)), "{line}");
    }
}
