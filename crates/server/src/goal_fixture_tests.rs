// Goal fixture (debate Phase 0): synthetic-only cases over the real two-cut automatic
// recall path (`Retrieval::passes`). Query vectors are synthetic, so semantic quality
// of the real encoder is NOT measured here; latencies are synthetic-scale, never
// production numbers. Each case prints one `GOAL_FIXTURE {json}` line (run with
// `--nocapture`). Hard asserts cover only outcomes that already hold; recorded gaps
// become asserts in the commit that closes them.
struct GoalCase {
    case: &'static str,
    entity: Option<String>,
    connected: Vec<String>,
    forbidden: Vec<String>,
}
fn gf_commit(f: &Fixture) {
    f.store
        .write(|tx| {
            tx.sql().execute(
                "INSERT INTO graph_commits SELECT 'gf-c','gf-c','{}','{}','owner','Goal fixture','2026-01-01T00:00:00Z' WHERE NOT EXISTS(SELECT 1 FROM graph_commits WHERE id='gf-c')",
                [],
            )?;
            Ok(())
        })
        .unwrap();
}
// A raw node version in the fixture commit; merged/refined rows point at `superseded`.
fn gf_node(f: &Fixture, id: &str, kind: &str, text: &str, state: &str, superseded: Option<&str>, scope: &str) {
    gf_commit(f);
    f.store
        .write(|tx| {
            tx.sql().execute(
                "INSERT INTO node_versions VALUES(?1,1,'gf-c',?2,?3,?4,NULL,NULL,?5,0,?6)",
                params![id, kind, text, state, superseded, format!("[\"{scope}\"]")],
            )?;
            Ok(())
        })
        .unwrap();
}
fn gf_merge(f: &Fixture, source: &str, target: &str, alias: Option<&str>) {
    f.store
        .write(|tx| {
            tx.sql().execute("INSERT INTO entity_merges VALUES(?,?,'gf-c')", params![source, target])?;
            if let Some(alias) = alias {
                tx.sql().execute("INSERT INTO alias_fts(id,text) VALUES(?,?)", params![source, alias])?;
            }
            Ok(())
        })
        .unwrap();
}
// A pending candidate from one synthetic extraction run; `parked` adds it to the historical pool.
fn gf_candidate(
    f: &mut Fixture,
    id: &str,
    kind: &str,
    memory_type: &str,
    text: &str,
    ends: (Option<&str>, Option<&str>),
    scope: &str,
    parked: bool,
) {
    gf_commit(f);
    f.seq += 1;
    let episode = f
        .store
        .capture(
            serde_json::from_value(json!({
                "source":"synthetic",
                "event_id":format!("gf-run-{id}"),
                "conversation_id":"goal-fixture",
                "kind":"user",
                "text":text,
                "occurred_at":"2020-06-01T00:00:00Z",
                "metadata":{}
            }))
            .unwrap(),
        )
        .unwrap();
    f.store
        .write(|tx| {
            let db = tx.sql();
            db.execute(
                "INSERT INTO extraction_runs VALUES(?1,'gf-c',?2,'v1','fixture','[]','{}','2020-06-01T00:00:00Z')",
                params![format!("run-{id}"), episode.id],
            )?;
            db.execute(
                "INSERT INTO candidates VALUES(?1,?2,?3,?4,?5,'Synthetic fixture candidate',?6,?7,0.8,NULL,NULL,?8)",
                params![id, format!("run-{id}"), kind, memory_type, text, ends.0, ends.1, format!("[\"{scope}\"]")],
            )?;
            if parked {
                db.execute("INSERT INTO historical_parked_candidates VALUES(?,NULL)", [id])?;
            }
            Ok(())
        })
        .unwrap();
}
fn gf_rebuild(f: &Fixture, cold: bool) {
    // The service builds the whole-prompt name index at startup; the fixture does the same.
    crate::name_index::build_now(&f.store);
    f.projection.rebuild(Tier::Hot, &AtomicBool::new(false)).unwrap();
    if cold {
        f.projection.rebuild(Tier::Cold, &AtomicBool::new(false)).unwrap();
    }
}
fn gf_filler(n: usize) -> String {
    (0..n).map(|i| format!("filler{i:03}")).collect::<Vec<_>>().join(" ")
}
// One automatic request as the bridge sends it (cheap, limit 6) over both cuts.
fn gf_recall(
    f: &Fixture,
    query: &str,
    context: &str,
    scope: Option<&str>,
    budget: std::time::Duration,
) -> (Result<Vec<Value>>, Value) {
    let score = |documents: &[&str], _: Instant| Ok(vec![1.; documents.len()]);
    gf_recall_scored(f, query, context, scope, budget, &score)
}
// `gf_recall` with a caller-supplied passage scorer.
fn gf_recall_scored(
    f: &Fixture,
    query: &str,
    context: &str,
    scope: Option<&str>,
    budget: std::time::Duration,
    score: &TextScore<'_>,
) -> (Result<Vec<Value>>, Value) {
    let mut vector = [0f32; 768];
    vector[0] = 1.;
    let request = RecallRequest {
        query: query.into(),
        context: context.into(),
        effort: "cheap".into(),
        limit: 6,
        automatic: true,
        scope: scope.map(str::to_owned),
        ..Default::default()
    };
    // Differential layer (fix pass 2): the same request with the additive phase off first.
    let legacy = GF_DIFF.with(std::cell::Cell::get).then(|| {
        ADDITIVE_OFF.with(|off| off.set(true));
        let timings = RecallTimings::default();
        let started = Instant::now();
        let rows = Retrieval::passes(&f.projection, &request, &vector, started + budget, score, &timings);
        ADDITIVE_OFF.with(|off| off.set(false));
        let value = timings.json_outcome(&request, started.elapsed(), rows.as_ref().err());
        (rows, value)
    });
    let timings = RecallTimings::default();
    let started = Instant::now();
    let rows = Retrieval::passes(&f.projection, &request, &vector, started + budget, score, &timings);
    let value = timings.json_outcome(&request, started.elapsed(), rows.as_ref().err());
    if let Some((old, old_t)) = legacy {
        let reach = |rows: &Result<Vec<Value>>| -> std::collections::BTreeSet<String> {
            rows.as_ref().map_or_else(|_| Default::default(), |rows| rows.iter().flat_map(|r| {
                let mut v = gf_connections(r);
                v.extend(r["id"].as_str().map(str::to_owned));
                v
            }).collect())
        };
        let (was, now) = (reach(&old), reach(&rows));
        GF_DIFF_LOG.with(|log| log.borrow_mut().push(json!({
            "query_chars": query.chars().count(),
            "legacy_status": old_t["status"], "status": value["status"],
            "lost": was.difference(&now).collect::<Vec<_>>(),
            "added": now.difference(&was).count(),
        })));
    }
    (rows, value)
}
thread_local! {
    static GF_DIFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static GF_DIFF_LOG: std::cell::RefCell<Vec<Value>> = const { std::cell::RefCell::new(Vec::new()) };
}
// Every goal-fixture request run twice, additive phase off (main's selection) then on: the
// delivered offer (rows and cited connections) and status may only grow.
#[test]
fn goal_fixture_differential_additive_never_loses_a_legacy_offer() {
    GF_DIFF.with(|d| d.set(true));
    let reports = gf_cases();
    GF_DIFF.with(|d| d.set(false));
    let log = GF_DIFF_LOG.with(|log| log.take());
    assert_eq!(log.len(), reports.len(), "one pair per case");
    let mut added = 0;
    for (report, pair) in reports.iter().zip(&log) {
        println!("GF_DIFF {} {pair}", report["case"]);
        assert!(pair["lost"].as_array().unwrap().is_empty(), "{} lost a legacy offer: {pair}", report["case"]);
        assert_eq!(pair["legacy_status"], pair["status"], "{} status changed: {pair}", report["case"]);
        added += pair["added"].as_u64().unwrap();
    }
    assert!(added > 0, "the additive layer must contribute on the past-token-64 and J3 cases");
}
fn gf_connections(row: &Value) -> Vec<String> {
    row["connections"]
        .as_array()
        .map(|c| c.iter().filter_map(|c| c["id"].as_str().map(str::to_owned)).collect())
        .unwrap_or_default()
}
fn gf_parked(row: &Value) -> bool {
    row["historical"] == true || row["text"].as_str().is_some_and(|t| t.starts_with("Unverified historical"))
}
// Scores one case; prints and returns its report object.
fn gf_report(spec: &GoalCase, rows: &Result<Vec<Value>>, timings: &Value) -> Value {
    let empty = Vec::new();
    let delivered = rows.as_ref().unwrap_or(&empty);
    let ids: Vec<&str> = delivered.iter().filter_map(|r| r["id"].as_str()).collect();
    let entity_row = spec.entity.as_ref().and_then(|e| {
        delivered.iter().find(|r| r["id"] == e.as_str() && r["category"] == "entity_context")
    });
    let reachable: HashSet<String> = delivered
        .iter()
        .flat_map(|r| {
            let mut v = gf_connections(r);
            v.extend(r["id"].as_str().map(str::to_owned));
            v
        })
        .collect();
    let connected = spec.connected.iter().filter(|c| reachable.contains(*c)).count();
    let stage = |s: &str| timings["stages_us"][s].clone();
    let report = json!({
        "case": spec.case,
        "ok": rows.is_ok(),
        "status": timings["status"],
        "failure": timings["failure"],
        "failure_tier": timings["failure_tier"],
        "pass": timings["pass"],
        "entity_expected": spec.entity.is_some(),
        "entity_hit": entity_row.is_some(),
        "connected_expected": spec.connected.len(),
        "connected_hit": connected,
        "forbidden_present": spec.forbidden.iter().filter(|x| ids.contains(&x.as_str())).count(),
        "parked_delivered": delivered.iter().filter(|r| gf_parked(r)).count(),
        "parked_labelled": delivered.iter().filter(|r| gf_parked(r) && r["text"].as_str().is_some_and(|t| t.starts_with("Unverified historical"))).count(),
        "returned": delivered.iter().map(|r| json!({
            "category": r["category"], "tier": r["tier"], "historical": r["historical"].as_bool().unwrap_or(false),
            "connections": gf_connections(r).len(), "same_name_count": r["same_name_count"],
        })).collect::<Vec<_>>(),
        "total_us": timings["total_us"],
        "stages_us": {
            "first_pass": stage("first_pass"), "archive_pass": stage("archive_pass"),
            "name_anchors": stage("name_anchors"), "lexical": stage("lexical"),
            "validation": stage("validation"), "fallback": stage("fallback"),
            "partial_anchors": stage("partial_anchors"),
        },
        "cuts": timings["cuts"],
        "coverage": timings["coverage"],
    });
    println!("GOAL_FIXTURE {report}");
    report
}
// Person `name` with one connected fact; returns (person, fact).
fn gf_person_with_fact(f: &mut Fixture, name: &str, fact: &str, scope: &str) -> (String, String) {
    let person = f.add(name, "person", "2026-01-01T00:00:00Z", 0.5, 0.1, scope);
    let fact = f.add(fact, "knowledge", "2026-01-02T00:00:00Z", 0.5, 0.2, scope);
    f.connect(&person, &fact);
    (person, fact)
}
const SECOND: std::time::Duration = std::time::Duration::from_secs(1);
fn gf_cases() -> Vec<Value> {
    let mut out = Vec::new();
    // named: entity + connected fact, Hot answer, Cold available.
    {
        let mut f = Fixture::new();
        let (p, fact) = gf_person_with_fact(&mut f, "Orla Venn", "Orla Venn maintains the kiln rota", "personal");
        gf_rebuild(&f, true);
        let (rows, t) = gf_recall(&f, "What should I tell Orla Venn tomorrow?", "", None, 5 * SECOND);
        out.push(gf_report(&GoalCase { case: "named", entity: Some(p), connected: vec![fact], forbidden: vec![] }, &rows, &t));
    }
    // semantic_only: unnamed prompt, one strongly similar fact.
    {
        let mut f = Fixture::new();
        let fact = f.add("Greenhouse sensors report humidity hourly", "knowledge", "2026-01-01T00:00:00Z", 0.5, 0.9, "personal");
        gf_rebuild(&f, true);
        let (rows, t) = gf_recall(&f, "how often do the plant monitors check moisture", "", None, 5 * SECOND);
        out.push(gf_report(&GoalCase { case: "semantic_only", entity: None, connected: vec![fact], forbidden: vec![] }, &rows, &t));
    }
    // long prompts: the name after 64 distinct tokens (tail) and in the middle.
    for (case, query) in [
        ("long_tail_name_after_token64", format!("{} please ask Brannoch Quill", gf_filler(80))),
        ("long_middle_name_after_token64", format!("{} Brannoch Quill {}", gf_filler(70), gf_filler(10).replace("filler", "tail"))),
        ("long_name_before_token64", format!("ask Brannoch Quill {}", gf_filler(80))),
    ] {
        let mut f = Fixture::new();
        let (p, fact) = gf_person_with_fact(&mut f, "Brannoch Quill", "Brannoch Quill owns the ferry ledger", "personal");
        gf_rebuild(&f, true);
        let (rows, t) = gf_recall(&f, &query, "", None, 5 * SECOND);
        out.push(gf_report(&GoalCase { case, entity: Some(p), connected: vec![fact], forbidden: vec![] }, &rows, &t));
    }
    // follow-up: the antecedent names the entity, the current message does not.
    {
        let mut f = Fixture::new();
        let (p, fact) = gf_person_with_fact(&mut f, "Orla Venn", "Orla Venn maintains the kiln rota", "personal");
        gf_rebuild(&f, true);
        let (rows, t) = gf_recall(&f, "what about it?", "We were discussing Orla Venn and the kiln.", None, 5 * SECOND);
        out.push(gf_report(&GoalCase { case: "follow_up_antecedent_name", entity: Some(p), connected: vec![fact], forbidden: vec![] }, &rows, &t));
    }
    // Cyrillic short name.
    {
        let mut f = Fixture::new();
        let (p, fact) = gf_person_with_fact(&mut f, "Ия Лис", "Ия Лис ведёт календарь поставок", "personal");
        gf_rebuild(&f, true);
        let (rows, t) = gf_recall(&f, "Напомни, что сказала Ия Лис", "", None, 5 * SECOND);
        out.push(gf_report(&GoalCase { case: "cyrillic_short_name", entity: Some(p), connected: vec![fact], forbidden: vec![] }, &rows, &t));
    }
    // homonyms: two distinct people spelled alike stay distinct and labelled.
    {
        let mut f = Fixture::new();
        let (a, fa) = gf_person_with_fact(&mut f, "Sam Rook", "Sam Rook repairs harbour cranes", "personal");
        let (b, fb) = gf_person_with_fact(&mut f, "Sam Rook", "Sam Rook teaches violin", "personal");
        gf_rebuild(&f, true);
        let (rows, t) = gf_recall(&f, "Sam Rook called again", "", None, 5 * SECOND);
        let mut report = gf_report(&GoalCase { case: "homonyms", entity: Some(a.clone()), connected: vec![fa, fb], forbidden: vec![] }, &rows, &t);
        let rows = rows.unwrap_or_default();
        report["both_distinct"] = json!([&a, &b].iter().all(|id| rows.iter().any(|r| r["id"] == id.as_str())));
        report["same_name_labelled"] = json!(rows.iter().filter(|r| r["same_name_count"] == 2).count());
        println!("GOAL_FIXTURE {report}");
        out.push(report);
    }
    // alias + two-hop merge chain: alias on A, A merged into B, B refined into C.
    {
        let mut f = Fixture::new();
        let (c, fact) = gf_person_with_fact(&mut f, "Kestrel Works", "Kestrel Works builds tidal pumps", "personal");
        gf_node(&f, "gf-a", "organization", "Kestrel Robotics", "merged", Some("gf-b"), "personal");
        gf_node(&f, "gf-b", "organization", "Kestrel Labs", "refined", Some(&c), "personal");
        gf_merge(&f, "gf-a", "gf-b", Some("Kestrel Robotics"));
        gf_rebuild(&f, true);
        let (rows, t) = gf_recall(&f, "any news from Kestrel Robotics", "", None, 5 * SECOND);
        out.push(gf_report(&GoalCase { case: "alias_multi_hop_merge", entity: Some(c), connected: vec![fact], forbidden: vec!["gf-a".into(), "gf-b".into()] }, &rows, &t));
    }
    // J11: parked entity candidates reached through exact name anchors.
    {
        let mut f = Fixture::new();
        gf_candidate(&mut f, "gf-park-1", "entity", "person", "Tamsin Hollow", (None, None), "personal", true);
        gf_rebuild(&f, true);
        let (rows, t) = gf_recall(&f, "did Tamsin Hollow reply", "", None, 5 * SECOND);
        out.push(gf_report(&GoalCase { case: "parked_one", entity: Some("gf-park-1".into()), connected: vec![], forbidden: vec![] }, &rows, &t));
    }
    {
        let mut f = Fixture::new();
        for (id, name) in [("gf-park-1", "Tamsin Hollow"), ("gf-park-2", "Ivo Marsh"), ("gf-park-3", "Pell Arden")] {
            gf_candidate(&mut f, id, "entity", "person", name, (None, None), "personal", true);
        }
        gf_rebuild(&f, true);
        let (rows, t) = gf_recall(&f, "Tamsin Hollow, Ivo Marsh and Pell Arden met", "", None, 5 * SECOND);
        out.push(gf_report(&GoalCase { case: "parked_multiple", entity: None, connected: vec![], forbidden: vec![] }, &rows, &t));
    }
    {
        let mut f = Fixture::new();
        gf_candidate(&mut f, "gf-park-1", "entity", "person", "Tamsin Hollow", (None, None), "personal", true);
        gf_candidate(&mut f, "gf-park-2", "entity", "project", "Lantern Survey", (None, None), "personal", true);
        gf_candidate(&mut f, "gf-park-rel", "relation", "works_on", "Tamsin Hollow works on Lantern Survey", (Some("gf-park-1"), Some("gf-park-2")), "personal", true);
        gf_rebuild(&f, true);
        let (rows, t) = gf_recall(&f, "what is Tamsin Hollow doing", "", None, 5 * SECOND);
        out.push(gf_report(&GoalCase { case: "parked_connection", entity: Some("gf-park-1".into()), connected: vec!["gf-park-2".into()], forbidden: vec![] }, &rows, &t));
    }
    {
        let mut f = Fixture::new();
        let (p, fact) = gf_person_with_fact(&mut f, "Tamsin Hollow", "Tamsin Hollow leads the archive move", "personal");
        gf_candidate(&mut f, "gf-park-1", "entity", "person", "Tamsin Hollow", (None, None), "personal", true);
        gf_rebuild(&f, true);
        let (rows, t) = gf_recall(&f, "did Tamsin Hollow reply", "", None, 5 * SECOND);
        out.push(gf_report(&GoalCase { case: "parked_vs_current_fact", entity: Some(p), connected: vec![fact], forbidden: vec![] }, &rows, &t));
    }
    // Explicit scope filter (existing request parameter): unscoped (what every agent sends;
    // OD1 rejected per-client scope binding) vs an explicitly scoped request.
    for (case, scope) in [("mixed_scope_unscoped", None), ("mixed_scope_personal", Some("personal"))] {
        let mut f = Fixture::new();
        let personal = f.add("Weekend hiking gear list", "knowledge", "2026-01-01T00:00:00Z", 0.5, 0.9, "personal");
        let professional = f.add("Quarterly supplier gear audit", "knowledge", "2026-01-01T00:00:00Z", 0.5, 0.9, "professional");
        gf_rebuild(&f, true);
        let (rows, t) = gf_recall(&f, "gear list", "", scope, 5 * SECOND);
        let forbidden = if scope.is_some() { vec![professional.clone()] } else { vec![] };
        let mut report = gf_report(&GoalCase { case, entity: None, connected: vec![personal.clone()], forbidden }, &rows, &t);
        report["other_scope_present"] = json!(rows.as_ref().map_or(false, |r| r.iter().any(|r| r["id"] == professional.as_str())));
        println!("GOAL_FIXTURE {report}");
        out.push(report);
    }
    // Cold down: labels-only Hot (named entity, no meaningful fact) forces the archive cut.
    {
        let mut f = Fixture::new();
        let p = f.add("Odile Brack", "person", "2026-01-01T00:00:00Z", 0.5, 0.1, "personal");
        gf_rebuild(&f, false);
        let (rows, t) = gf_recall(&f, "has Odile Brack written", "", None, 5 * SECOND);
        out.push(gf_report(&GoalCase { case: "cold_down_hot_labels_only", entity: Some(p), connected: vec![], forbidden: vec![] }, &rows, &t));
    }
    // Cold down with a useful Hot fact: no archive cut needed.
    {
        let mut f = Fixture::new();
        let fact = f.add("Greenhouse sensors report humidity hourly", "knowledge", "2026-01-01T00:00:00Z", 0.5, 0.9, "personal");
        gf_rebuild(&f, false);
        let (rows, t) = gf_recall(&f, "plant moisture checks", "", None, 5 * SECOND);
        out.push(gf_report(&GoalCase { case: "cold_down_hot_useful", entity: None, connected: vec![fact], forbidden: vec![] }, &rows, &t));
    }
    // Cold down with nothing relevant in Hot: must never read as healthy-empty.
    {
        let mut f = Fixture::new();
        f.add("Unrelated harbor schedule note", "knowledge", "2026-01-01T00:00:00Z", 0.5, 0.2, "personal");
        gf_rebuild(&f, false);
        let (rows, t) = gf_recall(&f, "zyxw unmatched request", "", None, 5 * SECOND);
        out.push(gf_report(&GoalCase { case: "cold_down_hot_empty", entity: None, connected: vec![], forbidden: vec![] }, &rows, &t));
    }
    // Cold stall (fault-injected, deterministic): the archive cut fails as a Cold lock wait
    // reaching the deadline does, on both differential sides alike. The real lock stall is
    // `j4_real_cold_stall_keeps_hot_labels`.
    {
        let mut f = Fixture::new();
        let p = f.add("Odile Brack", "person", "2026-01-01T00:00:00Z", 0.5, 0.1, "personal");
        gf_rebuild(&f, true);
        COLD_STALL.with(|c| c.set(true));
        let (rows, t) = gf_recall(&f, "has Odile Brack written", "", None, 5 * SECOND);
        COLD_STALL.with(|c| c.set(false));
        out.push(gf_report(&GoalCase { case: "cold_stall_hot_labels_only", entity: Some(p), connected: vec![], forbidden: vec![] }, &rows, &t));
    }
    // Hot contention: another reader holds Hot past the request deadline.
    {
        let mut f = Fixture::new();
        let (p, fact) = gf_person_with_fact(&mut f, "Orla Venn", "Orla Venn maintains the kiln rota", "personal");
        gf_rebuild(&f, true);
        let (held, release) = (std::sync::mpsc::channel::<()>(), std::sync::mpsc::channel::<()>());
        let projection = f.projection.clone();
        let holder = std::thread::spawn(move || {
            projection
                .snapshot_until(true, false, Instant::now() + 10 * SECOND, |_, _| {
                    held.0.send(()).unwrap();
                    let _ = release.1.recv_timeout(10 * SECOND);
                    Ok(())
                })
                .unwrap();
        });
        held.1.recv().unwrap();
        let (rows, t) = gf_recall(&f, "What should I tell Orla Venn tomorrow?", "", None, SECOND);
        release.0.send(()).unwrap();
        holder.join().unwrap();
        out.push(gf_report(&GoalCase { case: "hot_contention", entity: Some(p), connected: vec![fact], forbidden: vec![] }, &rows, &t));
    }
    // Projection lag beyond the 512-event foreground admission.
    {
        let mut f = Fixture::new();
        let (p, fact) = gf_person_with_fact(&mut f, "Orla Venn", "Orla Venn maintains the kiln rota", "personal");
        gf_rebuild(&f, true);
        f.store
            .write(|tx| {
                let seq: i64 = tx.sql().query_row("SELECT max(seq) FROM vector_blobs", [], |r| r.get(0))?;
                for _ in 0..600 {
                    tx.touch_vector(seq, Tier::Hot)?;
                }
                Ok(())
            })
            .unwrap();
        let (rows, t) = gf_recall(&f, "What should I tell Orla Venn tomorrow?", "", None, 5 * SECOND);
        out.push(gf_report(&GoalCase { case: "lag_over_512", entity: Some(p), connected: vec![fact], forbidden: vec![] }, &rows, &t));
    }
    // J3: a lexically matching fact outside the ANN top-n, behind more ineligible
    // (relation-shaped) rows than the lexical top-k; the scorer rejects the ANN rows.
    {
        let mut f = Fixture::new();
        for i in 0..125 {
            f.add(&format!("Unrelated harbour note number {i} about tides"), "knowledge", "2026-01-01T00:00:00Z", 0.5, 0.95, "personal");
        }
        for i in 0..40 {
            f.add(&format!("Kiln is related to Barn {i}"), "knowledge", "2026-01-01T00:00:00Z", 0.5, 0.1, "personal");
        }
        let fact = f.add("The kiln firing schedule is pinned inside the barn ledger beside the seed trays", "knowledge", "2026-01-01T00:00:00Z", 0.5, 0.7, "personal");
        gf_rebuild(&f, true);
        let score = |documents: &[&str], _: Instant| {
            Ok(documents.iter().map(|d| if d.starts_with("Unrelated") { -10. } else { 5. }).collect())
        };
        let (rows, t) = gf_recall_scored(&f, "kiln", "", None, 5 * SECOND, &score);
        out.push(gf_report(&GoalCase { case: "lexical_behind_ineligible", entity: None, connected: vec![fact], forbidden: vec![] }, &rows, &t));
    }
    out
}
fn gf_case<'a>(reports: &'a [Value], case: &str) -> &'a Value {
    reports.iter().rev().find(|r| r["case"] == case).unwrap_or_else(|| panic!("missing case {case}"))
}
#[test]
fn goal_fixture_report() {
    let reports = gf_cases();
    // recheck2-B #8: how often reduced coverage (status unchanged) fires on the fixture.
    let reduced: Vec<&Value> = reports.iter().filter(|r| !r["coverage"].is_null()).collect();
    println!(
        "COVFREQ_GOAL {}",
        json!({"cases": reports.len(), "reduced": reduced.len(),
            "lexical_scan_capped": reduced.iter().filter(|r| !r["coverage"]["lexical_scan_capped"].is_null()).count(),
            "name_index": reduced.iter().filter(|r| !r["coverage"]["name_index"].is_null()).count(),
            "which": reduced.iter().map(|r| json!([r["case"], r["coverage"]])).collect::<Vec<_>>()})
    );
    // Outcomes that already hold on the unchanged code.
    for case in ["named", "long_name_before_token64", "cyrillic_short_name", "alias_multi_hop_merge"] {
        let r = gf_case(&reports, case);
        assert_eq!((r["ok"].as_bool(), r["entity_hit"].as_bool(), r["connected_hit"].as_u64()), (Some(true), Some(true), Some(1)), "{r}");
    }
    let r = gf_case(&reports, "alias_multi_hop_merge");
    assert_eq!(r["forbidden_present"], 0, "{r}");
    let r = gf_case(&reports, "semantic_only");
    assert_eq!((r["ok"].as_bool(), r["connected_hit"].as_u64()), (Some(true), Some(1)), "{r}");
    let r = gf_case(&reports, "homonyms");
    assert_eq!((r["both_distinct"].as_bool(), r["same_name_labelled"].as_u64()), (Some(true), Some(2)), "{r}");
    let r = gf_case(&reports, "mixed_scope_personal");
    assert_eq!((r["ok"].as_bool(), r["forbidden_present"].as_u64(), r["connected_hit"].as_u64()), (Some(true), Some(0), Some(1)), "{r}");
    let r = gf_case(&reports, "cold_down_hot_useful");
    assert_eq!((r["ok"].as_bool(), r["connected_hit"].as_u64()), (Some(true), Some(1)), "{r}");
    // Never healthy-empty when the archive tier needed for completeness is down.
    let r = gf_case(&reports, "cold_down_hot_empty");
    assert_eq!(r["ok"], false, "{r}");
    // J4: a failed or stalled archive cut keeps the Hot entity context, marked incomplete.
    for (case, class) in [("cold_down_hot_labels_only", "index_unavailable"), ("cold_stall_hot_labels_only", "deadline")] {
        let r = gf_case(&reports, case);
        assert_eq!(
            (r["ok"].as_bool(), r["entity_hit"].as_bool(), r["status"].as_str(), r["failure"].as_str(), r["failure_tier"].as_str()),
            (Some(true), Some(true), Some("archive_incomplete"), Some(class), Some("cold")),
            "{r}"
        );
    }
    // Complete answers stay complete.
    for case in ["named", "semantic_only", "cold_down_hot_useful"] {
        assert_eq!(gf_case(&reports, case)["status"], "complete");
    }
    // J2: a name past the old 64-token window anchors its entity and connected fact.
    for case in ["long_tail_name_after_token64", "long_middle_name_after_token64"] {
        let r = gf_case(&reports, case);
        assert_eq!((r["entity_hit"].as_bool(), r["connected_hit"].as_u64()), (Some(true), Some(1)), "{r}");
    }
    // J11: automatic delivery holds at most one parked candidate, always labelled,
    // and none when a current fact matched; anchors and connections included.
    for case in ["parked_one", "parked_multiple", "parked_connection"] {
        let r = gf_case(&reports, case);
        assert_eq!((r["parked_delivered"].as_u64(), r["parked_labelled"].as_u64()), (Some(1), Some(1)), "{r}");
    }
    let r = gf_case(&reports, "parked_one");
    assert_eq!(r["entity_hit"], true, "{r}");
    // J3: a lexical match hidden behind ineligible rows past the top-k is delivered.
    let r = gf_case(&reports, "lexical_behind_ineligible");
    assert_eq!((r["ok"].as_bool(), r["status"].as_str(), r["connected_hit"].as_u64()), (Some(true), Some("complete"), Some(1)), "{r}");
    let r = gf_case(&reports, "parked_vs_current_fact");
    assert_eq!(
        (r["parked_delivered"].as_u64(), r["entity_hit"].as_bool(), r["connected_hit"].as_u64()),
        (Some(0), Some(true), Some(1)),
        "{r}"
    );
}
// J4 with a real Cold lock stall: another reader holds Cold past the request deadline.
// One timed call (no differential pair); the Hot entity context survives, incomplete.
// Opt-in: a real lock stall against a 1 s wall-clock budget; under full-suite CPU load the
// Hot re-render can miss its share of the budget (1 failure in 3 loaded runs). The
// deterministic fault-injected `cold_stall` goal case covers the same outcome by default.
#[test]
#[ignore = "wall-clock real lock stall; run alone with --ignored"]
fn j4_real_cold_stall_keeps_hot_labels() {
    let mut f = Fixture::new();
    let p = f.add("Odile Brack", "person", "2026-01-01T00:00:00Z", 0.5, 0.1, "personal");
    gf_rebuild(&f, true);
    let (held, release) = (std::sync::mpsc::channel::<()>(), std::sync::mpsc::channel::<()>());
    let projection = f.projection.clone();
    let holder = std::thread::spawn(move || {
        projection
            .snapshot_until(false, true, Instant::now() + 10 * SECOND, |_, _| {
                held.0.send(()).unwrap();
                let _ = release.1.recv_timeout(10 * SECOND);
                Ok(())
            })
            .unwrap();
    });
    held.1.recv().unwrap();
    let (rows, t) = gf_recall(&f, "has Odile Brack written", "", None, SECOND);
    release.0.send(()).unwrap();
    holder.join().unwrap();
    let r = gf_report(&GoalCase { case: "cold_stall_real", entity: Some(p), connected: vec![], forbidden: vec![] }, &rows, &t);
    assert_eq!(
        (r["ok"].as_bool(), r["entity_hit"].as_bool(), r["status"].as_str(), r["failure"].as_str(), r["failure_tier"].as_str()),
        (Some(true), Some(true), Some("archive_incomplete"), Some("deadline"), Some("cold")),
        "{r}"
    );
}
#[test]
fn j11_explicit_recall_still_returns_parked_anchors_unchanged() {
    let mut f = Fixture::new();
    for (id, name) in [("gf-park-1", "Tamsin Hollow"), ("gf-park-2", "Ivo Marsh")] {
        gf_candidate(&mut f, id, "entity", "person", name, (None, None), "personal", true);
    }
    gf_rebuild(&f, true);
    let mut vector = [0f32; 768];
    vector[0] = 1.;
    let request = RecallRequest {
        query: "Tamsin Hollow and Ivo Marsh".into(),
        effort: "cheap".into(),
        limit: 6,
        automatic: false,
        ..Default::default()
    };
    let score = |documents: &[&str], _: Instant| Ok(vec![1.; documents.len()]);
    let rows = Retrieval::passes(&f.projection, &request, &vector, Instant::now() + 5 * SECOND, &score, &RecallTimings::default()).unwrap();
    let parked = rows.iter().filter(|r| r["historical"] == true).count();
    assert_eq!(parked, 2, "explicit recall must keep every parked anchor: {rows:?}");
}
#[test]
fn j4_kept_hot_rows_are_revalidated_against_forget_and_revision() {
    let mut f = Fixture::new();
    let (p, fact) = gf_person_with_fact(&mut f, "Odile Brack", "Odile Brack keeps the tide tables", "personal");
    let other = f.add("Odile Brack", "person", "2026-01-01T00:00:00Z", 0.5, 0.1, "personal");
    // A semantic row the scorer sees (and rejects) inside the Hot cut.
    f.add("Ferry timetable printed weekly", "knowledge", "2026-01-04T00:00:00Z", 0.5, 0.9, "personal");
    gf_rebuild(&f, false);
    let reject = |documents: &[&str], _: Instant| Ok(vec![-10.; documents.len()]);
    let (rows, t) = gf_recall_scored(&f, "has Odile Brack written", "", None, 5 * SECOND, &reject);
    let rows = rows.unwrap();
    assert_eq!(t["status"], "archive_incomplete", "{t}");
    assert!(rows.iter().any(|r| r["id"] == p.as_str() && gf_connections(r).contains(&fact)));
    assert!(rows.iter().any(|r| r["id"] == other.as_str()));
    // A forget of one anchor and of the other's connected fact land after the Hot cut
    // pinned its read, before the failed archive cut is handled.
    let fired = std::cell::Cell::new(false);
    let score = |documents: &[&str], _: Instant| {
        if !fired.replace(true) {
            f.store
                .write(|tx| {
                    tx.sql().execute("INSERT INTO forgotten_targets VALUES(?,'gf-c','node')", [&other])?;
                    tx.sql().execute("INSERT INTO forgotten_targets VALUES(?,'gf-c','node')", [&fact])?;
                    tx.touch_target(&other)?;
                    tx.touch_target(&fact)?;
                    Ok(())
                })
                .unwrap();
        }
        Ok(vec![-10.; documents.len()])
    };
    gf_commit(&f);
    let (kept, t) = gf_recall_scored(&f, "has Odile Brack written", "", None, 5 * SECOND, &score);
    assert!(fired.get());
    let kept = kept.unwrap();
    assert_eq!(t["status"], "archive_incomplete", "{t}");
    assert!(kept.iter().all(|r| r["id"] != other.as_str()));
    let anchor = kept.iter().find(|r| r["id"] == p.as_str()).unwrap();
    assert!(!gf_connections(anchor).contains(&fact));
    assert!(!anchor["text"].as_str().unwrap().contains("tide tables"), "{anchor}");
    // Explicit (non-automatic) recall keeps today's failure on the same Cold outage.
    let mut vector = [0f32; 768];
    vector[0] = 1.;
    let explicit = RecallRequest { query: "has Odile Brack written".into(), effort: "cheap".into(), limit: 6, ..Default::default() };
    // Rejecting scorer: the decoy is not admitted, so the archive cut runs and fails.
    let score = |documents: &[&str], _: Instant| Ok(vec![-10.; documents.len()]);
    let result = Retrieval::passes(&f.projection, &explicit, &vector, Instant::now() + 5 * SECOND, &score, &RecallTimings::default());
    assert!(result.is_err());
}
