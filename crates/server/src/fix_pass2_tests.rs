// Fix pass 2 (recheck-B.md). Differential delivered-offer checks against main.
// `dc_expected` pins what main (416cdb7) delivered for each `differential_cases.rs` case:
// the same file ran there unchanged (scratch export, isolated docker) with a no-op name
// index hook. Delivered roles and status here must be a superset of main's; the additive
// layer's contribution is reported per case and asserted where the goal requires it.
fn dc_prepare(f: &Fixture) {
    crate::name_index::build_now(&f.store);
}
fn dc_status(timings: &RecallTimings, rows: &Result<Vec<Value>>) -> String {
    let request = RecallRequest { automatic: true, ..Default::default() };
    let value = timings.json_outcome(&request, std::time::Duration::ZERO, rows.as_ref().err());
    value["status"].as_str().unwrap_or("").to_owned()
}
// (case, main status, main rows in order, main reach).
fn dc_expected() -> Vec<(&'static str, &'static str, Vec<&'static str>, Vec<&'static str>)> {
    vec![
        ("limit1_cold_passage_late_name", "complete", vec!["cold_passage"], vec!["cold_passage"]),
        ("limit1_held_parked_label", "complete", vec!["parked_name"], vec!["parked_name"]),
        ("early_alias_late_canonical", "complete", vec!["alias_target", "early_a"], vec!["alias_target", "early_a"]),
        ("bm25_crowded_early_token", "complete", vec!["early_a", "early_b"], vec!["early_a", "early_b"]),
        ("or_hits_behind_window_vs_090_fact", "complete", vec!["useful_fact"], vec!["useful_fact"]),
        ("refill_after_rejection_beyond_window", "complete", vec![], vec![]),
        ("match_beyond_row_100", "complete", vec![], vec![]),
        ("exact_partial_late_contexts", "complete", vec!["exact", "bio", "partial"], vec!["bio", "exact", "partial"]),
        ("late_name_with_free_slots", "complete", vec!["exact"], vec!["connected_fact", "exact"]),
    ]
}
// What the additive layer must add (goal), per case; every other case must add nothing.
fn dc_required_additions(case: &str) -> Vec<&'static str> {
    match case {
        "refill_after_rejection_beyond_window" => vec!["lexical_beyond_window"],
        "late_name_with_free_slots" => vec!["late_name"],
        _ => vec![],
    }
}
#[test]
fn differential_delivered_offers_are_a_superset_of_main() {
    let expected = dc_expected();
    let mut failures = Vec::new();
    for case in dc_cases() {
        let (rows, timings) = dc_run(&case);
        let status = dc_status(&timings, &rows);
        let described = dc_describe(&case, &rows, &status);
        let (_, main_status, main_rows, main_reach) =
            expected.iter().find(|(name, ..)| *name == case.case).expect("pinned main result");
        let reach: Vec<&str> = described["reach"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        let listed: Vec<&str> = described["rows"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        let added: Vec<&str> = reach.iter().copied().filter(|r| !main_reach.contains(r)).collect();
        let timing = timings.json(&RecallRequest { automatic: true, ..Default::default() }, std::time::Duration::ZERO);
        println!(
            "DIFF2 {}",
            json!({"case":case.case,"main":{"status":main_status,"rows":main_rows,"reach":main_reach},"new":described,"added":added,
                "lexical_scan_capped":timing["counts"]["lexical_scan_capped"],"additive":timing["additive"]})
        );
        let mut problems = Vec::new();
        if status != *main_status {
            problems.push(format!("status {status} != main {main_status}"));
        }
        for role in main_reach {
            if !reach.contains(role) {
                problems.push(format!("lost {role}"));
            }
        }
        // Legacy rows keep main's relative order (additions only fill after them).
        let kept: Vec<&str> = listed.iter().copied().filter(|r| main_rows.contains(r)).collect();
        if kept != *main_rows {
            problems.push(format!("legacy order {kept:?} != main {main_rows:?}"));
        }
        if described["contexts"].as_u64().unwrap() > 2 {
            problems.push(format!("{} entity contexts > 2", described["contexts"]));
        }
        let required = dc_required_additions(case.case);
        if added != required {
            problems.push(format!("added {added:?}, goal requires {required:?}"));
        }
        if case.case == "match_beyond_row_100" && timing["counts"]["lexical_scan_capped"].as_u64().unwrap_or(0) == 0 {
            problems.push("exhausted lexical scan not reported".into());
        }
        if !problems.is_empty() {
            failures.push(format!("{}: {}", case.case, problems.join("; ")));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}
// Superset holds for time too: a request deadline reached inside the additive phase keeps
// the legacy offer and its status (the phase stops at half of the remaining time, its
// failure is recorded and swallowed), and the cut still completes.
#[test]
fn deadline_inside_the_additive_phase_keeps_the_legacy_offer_and_status() {
    let mut case = dc_cases().into_iter().find(|c| c.case == "refill_after_rejection_beyond_window").unwrap();
    let fact = case.f.add("The glaze firing temperature is logged after each run", "knowledge", "2026-01-02T00:00:00Z", 0.5, 0.9, "personal");
    let f = &case.f;
    f.projection.rebuild(Tier::Hot, &AtomicBool::new(false)).unwrap();
    f.projection.rebuild(Tier::Cold, &AtomicBool::new(false)).unwrap();
    dc_prepare(f);
    let stalled = std::cell::Cell::new(false);
    // Legacy passages score at once; the additive batch (the J3 row) stalls past its bound.
    let score = |documents: &[&str], until: Instant| {
        if documents.iter().any(|d| d.contains("firing schedule")) {
            stalled.set(true);
            std::thread::sleep(until.saturating_duration_since(Instant::now()) + std::time::Duration::from_millis(20));
        }
        Ok(documents.iter().map(|d| if d.contains("Noisy") { -10. } else { 1. }).collect())
    };
    let request = RecallRequest { query: case.query.clone(), effort: "cheap".into(), limit: 6, automatic: true, ..Default::default() };
    let timings = RecallTimings::default();
    let rows = Retrieval::passes(&f.projection, &request, &fp_vector(), Instant::now() + 2 * SECOND, &score, &timings);
    assert!(stalled.get(), "the additive batch must have been scored");
    let rows = rows.expect("the legacy offer must survive an additive-phase deadline");
    assert!(rows.iter().any(|r| r["id"] == fact.as_str()), "legacy fact lost: {rows:?}");
    assert!(rows.iter().all(|r| !r["text"].as_str().unwrap_or("").contains("firing schedule")), "{rows:?}");
    let value = timings.json_outcome(&request, std::time::Duration::ZERO, None);
    assert_eq!(value["status"], "complete", "{value}");
    assert_eq!(value["additive"]["failed"], "deadline", "{value}");
}
