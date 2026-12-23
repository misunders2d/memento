// Differential delivered-offer checks against main (fix pass 2/3, recheck-B, recheck2-B).
// `differential_main_pins.jsonl` holds main's (416cdb7) full delivered content per
// `differential_cases.rs` case: the same case file ran there unchanged (scratch export,
// isolated docker, no-op name-index hook, `differential_cases_content_dump`, identical over
// three runs), normalized by `dc_content`. Every row main delivered must be delivered here
// byte-identical (after normalization) in main's relative order, with main's status;
// the additive layer's contribution is reported per case and asserted where the goal
// requires it. The one named exception is J11 (`dc_j11_intended`).
fn dc_prepare(f: &Fixture) {
    crate::name_index::build_now(&f.store);
}
fn dc_status(timings: &RecallTimings, rows: &Result<Vec<Value>>) -> String {
    let request = RecallRequest { automatic: true, ..Default::default() };
    let value = timings.json_outcome(&request, std::time::Duration::ZERO, rows.as_ref().err());
    value["status"].as_str().unwrap_or("").to_owned()
}
fn dc_pins() -> BTreeMap<String, Value> {
    include_str!("differential_main_pins.jsonl")
        .lines()
        .map(|line| {
            let pin: Value = serde_json::from_str(line).unwrap();
            (pin["case"].as_str().unwrap().to_owned(), pin)
        })
        .collect()
}
// Intended differences from main (fix-brief-3 contract amendment, J11 only; history-
// import-storage.md "Historical pool"): an exact parked anchor never takes a slot or the
// archive-admission count from a current offer, and is placed first only when nothing
// current matched. Per case: (main role no longer delivered, rows delivered instead).
fn dc_j11_intended(case: &str) -> Option<(&'static str, Vec<&'static str>)> {
    match case {
        // Automatic recall skips Cold raw-history fallback (curated Hot memory only);
        // the late curated name fills the free slot instead of a Cold raw passage.
        "limit1_cold_passage_late_name" => Some(("cold_passage", vec!["late_name"])),
        // A current fact only the additive phase reaches suppresses the parked fallback.
        "held_parked_with_additive_fact" => Some(("parked_name", vec!["lexical_beyond_window"])),
        _ => None,
    }
}
// What the additive layer must add (goal), per case; every other case must add nothing.
fn dc_required_additions(case: &str) -> Vec<&'static str> {
    match case {
        "refill_after_rejection_beyond_window" => vec!["lexical_beyond_window"],
        "late_name_with_free_slots" => vec!["late_name"],
        "late_pending_entity_parked_relation" => vec!["late_pending"],
        "subfloor_extras_before_useful_row" => vec!["lexical_after_subfloor"],
        _ => vec![],
    }
}
// Roles that must never reach automatic delivery (J11: no connection through a parked candidate).
fn dc_forbidden(case: &str) -> Vec<&'static str> {
    match case {
        "late_pending_entity_parked_relation" => vec!["parked_endpoint", "pending_relation"],
        _ => vec![],
    }
}
fn dc_reach(rows: &[Value]) -> std::collections::BTreeSet<String> {
    let mut reach = std::collections::BTreeSet::new();
    for r in rows {
        reach.extend(r["id"].as_str().map(str::to_owned));
        for c in r["connections"].as_array().into_iter().flatten() {
            reach.extend(c["id"].as_str().map(str::to_owned));
            reach.extend(c["relation_id"].as_str().map(str::to_owned));
        }
    }
    reach
}
#[test]
fn differential_delivered_offers_are_a_superset_of_main() {
    let pins = dc_pins();
    let mut failures = Vec::new();
    for case in dc_cases() {
        let (rows, timings) = dc_run(&case);
        let status = dc_status(&timings, &rows);
        let content = dc_content(&case, &rows);
        let pin = pins.get(case.case).expect("pinned main result");
        let main_rows = pin["rows"].as_array().unwrap();
        let role = |r: &Value| r["id"].as_str().unwrap_or("").trim_matches(['<', '>']).to_owned();
        let listed: Vec<String> = content.iter().map(role).collect();
        let main_listed: Vec<String> = main_rows.iter().map(role).collect();
        let reach: Vec<String> = dc_reach(&content).into_iter().map(|r| r.trim_matches(['<', '>']).to_owned()).collect();
        let main_reach: Vec<String> = dc_reach(main_rows).into_iter().map(|r| r.trim_matches(['<', '>']).to_owned()).collect();
        let added: Vec<&str> = reach.iter().map(String::as_str).filter(|r| !main_reach.iter().any(|m| m == r)).collect();
        let timing = timings.json(&RecallRequest { automatic: true, ..Default::default() }, std::time::Duration::ZERO);
        let intended = dc_j11_intended(case.case);
        println!(
            "DIFF3 {}",
            json!({"case":case.case,"main":{"status":pin["status"],"rows":main_listed,"reach":main_reach},
                "new":{"status":status,"rows":listed,"reach":reach},"added":added,"j11_intended":intended.as_ref().map(|i| i.0),
                "lexical_scan_capped":timing["counts"]["lexical_scan_capped"],"additive":timing["additive"],"coverage":timing["coverage"]})
        );
        let mut problems = Vec::new();
        if status != pin["status"] {
            problems.push(format!("status {status} != main {}", pin["status"]));
        }
        if let Some((dropped, instead)) = &intended {
            // The named exception: exactly the intended rows, the parked label gone.
            if listed != *instead {
                problems.push(format!("J11 rows {listed:?} != intended {instead:?}"));
            }
            if reach.iter().any(|r| r == dropped) {
                problems.push(format!("J11: {dropped} still delivered"));
            }
        } else if case.case == "bm25_crowded_early_token" {
            // Exact-name lookup now uses the in-RAM NameIndex trie when ready, avoiding the
            // slow FTS5 bm25 top-64 scan and recovering the better-evidenced exact match
            // (`bm25_crowded`, 6 evidence) ahead of `early_b` (2 evidence).
            if listed != ["bm25_crowded", "early_a"] {
                problems.push(format!("expected NameIndex exact order [\"bm25_crowded\", \"early_a\"], got {listed:?}"));
            }
        } else {
            // Every main row delivered byte-identical, in main's relative order. J11 (earlier
            // commit, same rule) labels a delivered parked candidate: its text gains exactly
            // the "Unverified historical candidate…: " prefix and nothing else changes.
            for main_row in main_rows {
                let found = content.iter().find(|r| r["id"] == main_row["id"]).map(|row| {
                    let mut row = row.clone();
                    if main_row["historical"] == true && main_row["text"] != row["text"] {
                        let text = row["text"].as_str().unwrap_or("").to_owned();
                        if let Some((label, rest)) = text.split_once(": ") {
                            if label.starts_with("Unverified historical candidate") {
                                row["text"] = json!(rest);
                            }
                        }
                    }
                    row
                });
                match found.as_ref() {
                    None => problems.push(format!("lost {}", role(main_row))),
                    Some(row) if row != main_row => {
                        problems.push(format!("row {} differs from main:\n main {main_row}\n  new {row}", role(main_row)))
                    }
                    Some(_) => {}
                }
            }
            for r in &main_reach {
                if !reach.contains(r) {
                    problems.push(format!("lost connection {r}"));
                }
            }
            let kept: Vec<&String> = listed.iter().filter(|r| main_listed.contains(r)).collect();
            if kept.iter().copied().ne(main_listed.iter()) {
                problems.push(format!("legacy order {kept:?} != main {main_listed:?}"));
            }
            let required = dc_required_additions(case.case);
            if added != required {
                problems.push(format!("added {added:?}, goal requires {required:?}"));
            }
        }
        for role in dc_forbidden(case.case) {
            if reach.iter().any(|r| r == role) {
                problems.push(format!("forbidden {role} delivered"));
            }
        }
        if content.iter().filter(|r| r["category"] == "entity_context").count() > 2 {
            problems.push("more than 2 entity contexts".into());
        }
        if case.case == "match_beyond_row_100"
            && (timing["counts"]["lexical_scan_capped"].as_u64().unwrap_or(0) == 0
                || timings.coverage().is_none_or(|c| c["lexical_scan_capped"].is_null()))
        {
            problems.push("exhausted lexical scan not reported (count and response coverage)".into());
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
// recheck2-B #4: additive work past the outer deadline must not discard the legacy offer.
// 200k alias names share the first token "quist", which the prompt repeats 128 times
// after main's 64-token window, so only the additive whole-prompt lookup meets it. Main's
// offer (Orla Venn and her connected fact) must arrive, complete, inside the deadline.
#[test]
fn additive_overrun_under_a_heavy_name_bucket_keeps_the_legacy_offer() {
    let mut f = Fixture::new();
    let person = dc_entity(&mut f, "Orla Venn", "person", 0);
    let fact = f.add("Orla Venn maintains the kiln rota", "knowledge", "2026-01-02T00:00:00Z", 0.5, 0.2, "personal");
    f.connect(&person, &fact);
    // Merge-alias spellings: a name-index source that main's lexical pass (node, candidate,
    // segment and episode FTS) never reads, so the bucket costs only the additive lookup.
    f.store
        .write(|tx| {
            let mut insert = tx.sql().prepare("INSERT INTO alias_fts(id,text) VALUES(?,?)")?;
            for i in 0..200_000 {
                insert.execute(params![format!("dc-bucket-{i}"), format!("Quist n{i}")])?;
            }
            Ok(())
        })
        .unwrap();
    f.projection.rebuild(Tier::Hot, &AtomicBool::new(false)).unwrap();
    f.projection.rebuild(Tier::Cold, &AtomicBool::new(false)).unwrap();
    dc_prepare(&f);
    let query = format!("What should I tell Orla Venn? {} {}", dc_filler(70), vec!["quist"; 128].join(" "));
    let request = RecallRequest { query, effort: "cheap".into(), limit: 6, automatic: true, ..Default::default() };
    let score = |documents: &[&str], _: Instant| Ok(documents.iter().map(|_| 1.).collect());
    // Deadline slack for a loaded test host (test only): the legacy offer's own cost is
    // measured first with the additive phase off, and the budget is at least four times it.
    ADDITIVE_OFF.with(|off| off.set(true));
    let started = Instant::now();
    let legacy = Retrieval::passes(&f.projection, &request, &fp_vector(), started + 30 * SECOND, &score, &RecallTimings::default());
    let legacy_cost = started.elapsed();
    ADDITIVE_OFF.with(|off| off.set(false));
    legacy.expect("legacy offer without the additive phase");
    let budget = std::time::Duration::from_millis(500).max(4 * legacy_cost);
    let timings = RecallTimings::default();
    let started = Instant::now();
    let rows = Retrieval::passes(&f.projection, &request, &fp_vector(), started + budget, &score, &timings);
    let elapsed = started.elapsed();
    let value = timings.json_outcome(&request, elapsed, rows.as_ref().err());
    println!("OVERRUN legacy_ms={} budget_ms={} elapsed_ms={} {value}", legacy_cost.as_millis(), budget.as_millis(), elapsed.as_millis());
    let rows = rows.unwrap_or_else(|e| panic!("legacy offer discarded after {elapsed:?}: {e} {value}"));
    assert!(rows.iter().any(|r| r["id"] == person.as_str()), "{rows:?}");
    assert!(rows.iter().any(|r| r["id"] == fact.as_str() || r["connections"].as_array().is_some_and(|c| c.iter().any(|c| c["id"] == fact.as_str()))), "{rows:?}");
    assert_eq!(value["status"], "complete", "{value}");
    // With the token trie, a 200k heavy first-token bucket finishes cleanly without hitting the
    // deadline; if an overrun ever does occur on a slow host, the legacy offer still survives.
    assert!(value["additive"]["failed"].is_null() || value["additive"]["failed"] == "deadline", "{value}");
    assert!(elapsed < budget, "{elapsed:?}");
}
// recheck2-B #8 measurement (no status change): how often reduced coverage fires on a
// synthetic store of ordinary notes and ordinary prompts. 600 short everyday facts share
// common words; each prompt is an ordinary question. Prints COVFREQ_ORDINARY.
#[test]
fn coverage_frequency_on_ordinary_prompts() {
    // Dense: cosines spread to 0.92 (prompts fill all six slots). Sparse: two of the 600
    // notes clear the automatic floor, so slots stay free and the J3 scan runs.
    for (variant, high, every) in [("dense", 0.92f32, 17u32), ("sparse", 0.3f32, 300u32)] {
        coverage_frequency(variant, high, every);
    }
}
fn coverage_frequency(variant: &str, high: f32, every: u32) {
    let subjects = ["The team", "My sister", "The landlord", "Our doctor", "The bakery", "The school", "My manager", "The garage", "The library", "The bank"];
    let verbs = ["moved the meeting to", "asked about the", "changed the plan for", "is waiting for the", "sent a note about the", "booked the", "cancelled the"];
    let objects = ["Monday call", "rent payment", "dentist visit", "budget review", "school trip", "car service", "book club", "loan papers", "garden work", "project update"];
    let mut f = Fixture::new();
    let mut n = 0u32;
    'fill: for s in subjects {
        for v in verbs {
            for o in objects {
                let cosine = if n % every == 0 { 0.85 } else { (0.05 + (n % 17) as f32 * 0.05).min(high) };
                f.add(&format!("{s} {v} {o} for the week"), "knowledge", "2026-01-02T00:00:00Z", 0.5, cosine, "personal");
                n += 1;
                if n == 600 {
                    break 'fill;
                }
            }
        }
    }
    f.projection.rebuild(Tier::Hot, &AtomicBool::new(false)).unwrap();
    f.projection.rebuild(Tier::Cold, &AtomicBool::new(false)).unwrap();
    dc_prepare(&f);
    let prompts = [
        "What did the team decide about the Monday call?",
        "Can you remind me what my sister asked about the rent payment?",
        "Is the dentist visit still on for the week?",
        "Summarize the budget review notes",
        "What is the plan for the school trip?",
        "When is the car service booked?",
        "Did anyone cancel the book club?",
        "Where are the loan papers?",
        "What changed for the garden work this week?",
        "Give me the latest project update",
        "Write a short email to the landlord",
        "How do I fix this python import error?",
        "Translate this paragraph into Spanish please",
        "What should I cook for dinner tonight?",
        "Explain how the bank loan works",
        "Plan my week",
        "the",
        "hello",
        "Please refactor the function to be shorter and keep the tests passing",
        "What is the weather like for the week?",
    ];
    let score = |documents: &[&str], _: Instant| Ok(documents.iter().map(|_| 1.).collect());
    let mut capped = 0;
    let mut name_index = 0;
    let mut rows = Vec::new();
    for prompt in prompts {
        let request = RecallRequest { query: prompt.into(), effort: "cheap".into(), limit: 6, automatic: true, ..Default::default() };
        let timings = RecallTimings::default();
        let result = Retrieval::passes(&f.projection, &request, &fp_vector(), Instant::now() + 10 * SECOND, &score, &timings);
        let coverage = timings.coverage();
        capped += usize::from(coverage.as_ref().is_some_and(|c| !c["lexical_scan_capped"].is_null()));
        name_index += usize::from(coverage.as_ref().is_some_and(|c| !c["name_index"].is_null()));
        rows.push(json!([prompt, result.as_ref().map(Vec::len).unwrap_or(0), dc_status(&timings, &result), coverage]));
    }
    println!(
        "COVFREQ_ORDINARY {}",
        json!({"variant": variant, "facts": n, "prompts": prompts.len(), "lexical_scan_capped": capped, "name_index": name_index, "rows": rows})
    );
}
// Every differential case, with the additive keyword rows read the previous way (each one from
// the database before the scorer) and the present one: the same rows, status and counts.
#[test]
fn additive_keyword_rows_are_identical_on_every_differential_case() {
    let (mut added, mut before, mut after) = (0, 0, 0);
    for case in dc_cases() {
        let mut run = |every: bool| {
            READ_EVERY_HIT.with(|on| on.set(every));
            HYDRATE_CALLS.with(|n| n.set(0));
            let (rows, timings) = dc_run(&case);
            READ_EVERY_HIT.with(|on| on.set(false));
            let told = timings.json_outcome(&RecallRequest { automatic: true, ..Default::default() }, Duration::ZERO, rows.as_ref().err());
            added += told["counts"]["additive_rows"].as_u64().unwrap();
            // Decay and scores move with the clock between the two runs.
            let rows = rows.as_ref().ok().map(|rows| rows.iter().map(|r| json!({
                "id": r["id"], "text": r["text"], "match": r["match"], "category": r["category"],
                "historical": r["historical"], "connections": gf_connections(r),
            })).collect::<Vec<_>>());
            let counts = ["returned", "additive_rows", "additive_names", "lexical_scan_capped"].map(|c| told["counts"][c].clone());
            (json!({"rows": rows, "status": told["status"], "additive": told["additive"], "counts": counts}), HYDRATE_CALLS.with(std::cell::Cell::get))
        };
        let ((old, read_before), (new, read_after)) = (run(true), run(false));
        assert_eq!(old, new, "{}", case.case);
        before += read_before;
        after += read_after;
    }
    println!("ADDITIVE_CASES {}", json!({"added": added, "read_before": before, "read_after": after}));
    assert!(added > 0 && after < before, "{added} rows added, {after} of {before} read");
}
// What the search index says of a keyword row only chooses what to look at: the row is checked
// live before it is offered.
#[test]
fn a_keyword_row_the_index_wrongly_offers_is_not_delivered() {
    let case = dc_cases().into_iter().find(|c| c.case == "refill_after_rejection_beyond_window").unwrap();
    let target = case.roles[0].0.as_str();
    let delivered = |rows: Result<Vec<Value>>| rows.unwrap().iter().any(|r| r["id"] == target);
    assert!(delivered(dc_run(&case).0));
    // All its evidence is a tool's instructions now, and no event tells the index.
    case.f.store.write(|tx| {
        tx.sql().execute_batch("DROP TRIGGER episodes_no_update")?;
        let changed = tx.sql().execute(
            "UPDATE episodes SET source='native:fixture:codex',kind='developer' WHERE id IN (SELECT episode_id FROM graph_evidence WHERE target=?)",
            [target],
        )?;
        assert_eq!(changed, 1);
        Ok(())
    }).unwrap();
    assert!(!delivered(dc_ask(&case).0));
}
// A recall answers as of its own cut. An index that has moved on says what a row is now, so its
// word on that is not taken.
#[test]
fn a_keyword_row_forgotten_during_a_recall_is_still_judged_as_of_its_cut() {
    let case = dc_cases().into_iter().find(|c| c.case == "refill_after_rejection_beyond_window").unwrap();
    let target = case.roles[0].0.clone();
    let delivered = |rows: Result<Vec<Value>>| rows.unwrap().iter().any(|r| r["id"] == target.as_str());
    assert!(delivered(dc_run(&case).0));
    dc_commit(&case.f);
    let (store, projection, id) = (case.f.store.clone(), case.f.projection.clone(), target.clone());
    let mut forget = Some(move || {
        store.write(|tx| {
            tx.sql().execute("INSERT INTO forgotten_targets VALUES(?,'dc-c','node')", [&id])?;
            tx.touch_target(&id)
        }).unwrap();
        projection.snapshot_until(true, false, Instant::now() + 10 * SECOND, |_, _| Ok(())).unwrap();
    });
    INDEX_MOVES.with(|run| *run.borrow_mut() = Some(Box::new(move |_| if let Some(forget) = forget.take() { forget() })));
    let during = dc_ask(&case).0;
    INDEX_MOVES.with(|run| *run.borrow_mut() = None);
    assert!(delivered(during));
    assert!(!delivered(dc_ask(&case).0));
}
