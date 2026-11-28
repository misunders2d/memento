// Delivered-offer differential cases (fix pass 2, recheck-B). Built only from the test
// fixture API that exists on main (416cdb7) and on this branch, so the same cases run on
// both: main's delivered rows are the oracle (pinned in `dc_expected`). Each case runs the
// real automatic two-cut path (`Retrieval::passes`) and reports delivered rows by role.
// Build-specific hooks: `dc_prepare` (name index readiness) and `dc_status`.
struct DcCase {
    case: &'static str,
    f: Fixture,
    roles: Vec<(String, &'static str)>,
    query: String,
    limit: usize,
}
fn dc_commit(f: &Fixture) {
    f.store
        .write(|tx| {
            tx.sql().execute(
                "INSERT INTO graph_commits SELECT 'dc-c','dc-c','{}','{}','owner','Differential fixture','2026-01-01T00:00:00Z' WHERE NOT EXISTS(SELECT 1 FROM graph_commits WHERE id='dc-c')",
                [],
            )?;
            Ok(())
        })
        .unwrap();
}
// `n` extra evidence rows: the anchor ordering prefers better-evidenced durable entities.
fn dc_evidence(f: &Fixture, id: &str, n: usize) {
    f.store
        .write(|tx| {
            let (episode, quote): (String, String) = tx.sql().query_row(
                "SELECT episode_id,quote FROM graph_evidence WHERE target=? LIMIT 1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            for i in 1..=n {
                let part: String = quote.chars().take(i).collect();
                tx.sql().execute(
                    "INSERT INTO graph_evidence VALUES(?,1,?,0,?,?)",
                    params![id, episode, part.chars().count() as i64, part],
                )?;
            }
            Ok(())
        })
        .unwrap();
}
// Merged source entity `source` (alias spelling `alias`) -> current `target`.
fn dc_alias(f: &Fixture, source: &str, target: &str, alias: &str) {
    dc_commit(f);
    f.store
        .write(|tx| {
            tx.sql().execute(
                "INSERT INTO node_versions VALUES(?1,1,'dc-c','organization',?2,'merged',NULL,NULL,?3,0,'[\"personal\"]')",
                params![source, alias, target],
            )?;
            tx.sql().execute("INSERT INTO entity_merges VALUES(?,?,'dc-c')", params![source, target])?;
            tx.sql().execute("INSERT INTO alias_fts(id,text) VALUES(?,?)", params![source, alias])?;
            Ok(())
        })
        .unwrap();
}
// A parked (historical) pending entity candidate.
fn dc_parked_entity(f: &mut Fixture, id: &str, name: &str) {
    dc_commit(f);
    f.seq += 1;
    let episode = f
        .store
        .capture(
            serde_json::from_value(json!({
                "source":"synthetic","event_id":format!("dc-run-{id}"),"conversation_id":"dc",
                "kind":"user","text":name,"occurred_at":"2020-06-01T00:00:00Z","metadata":{}
            }))
            .unwrap(),
        )
        .unwrap();
    f.store
        .write(|tx| {
            let db = tx.sql();
            db.execute(
                "INSERT INTO extraction_runs VALUES(?1,'dc-c',?2,'v1','fixture','[]','{}','2020-06-01T00:00:00Z')",
                params![format!("run-{id}"), episode.id],
            )?;
            db.execute(
                "INSERT INTO candidates VALUES(?1,?2,'entity','person',?3,'Synthetic fixture candidate',NULL,NULL,0.8,NULL,NULL,'[\"personal\"]')",
                params![id, format!("run-{id}"), name],
            )?;
            db.execute("INSERT INTO historical_parked_candidates VALUES(?,NULL)", [id])?;
            Ok(())
        })
        .unwrap();
}
fn dc_filler(n: usize) -> String {
    (0..n).map(|i| format!("filler{i:03}")).collect::<Vec<_>>().join(" ")
}
fn dc_entity(f: &mut Fixture, name: &str, kind: &str, evidence: usize) -> String {
    let id = f.add(name, kind, "2026-01-01T00:00:00Z", 0.5, 0.1, "personal");
    dc_evidence(f, &id, evidence);
    id
}
fn dc_cases() -> Vec<DcCase> {
    let mut out = Vec::new();
    let date = "2026-01-02T00:00:00Z";
    // 1. limit 1, nothing meaningful in Hot, an eligible Cold passage, and one exact name
    //    found only beyond the old 64-token window.
    {
        let mut f = Fixture::new();
        let late = dc_entity(&mut f, "Quist Ferry", "person", 0);
        let cold = raw_point(&f, "dc-cold-1", ("synthetic", "user", "The harbour pilot logbook says tide tables moved to Tuesday"), json!({}), 0.9, 900);
        let roles = vec![(late, "late_name"), (cold.chunk, "cold_passage")];
        let query = format!("harbour pilot logbook {} Quist Ferry", dc_filler(70));
        out.push(DcCase { case: "limit1_cold_passage_late_name", f, roles, query, limit: 1 });
    }
    // 2. limit 1, a held parked exact-name label and an eligible Cold passage.
    {
        let mut f = Fixture::new();
        dc_parked_entity(&mut f, "dc-park-1", "Brin Calloway");
        let cold = raw_point(&f, "dc-cold-2", ("synthetic", "user", "The harbour pilot logbook says tide tables moved to Tuesday"), json!({}), 0.9, 900);
        let roles = vec![("dc-park-1".to_owned(), "parked_name"), (cold.chunk, "cold_passage")];
        out.push(DcCase { case: "limit1_held_parked_label", f, roles, query: "Brin Calloway harbour pilot logbook".into(), limit: 1 });
    }
    // 3. The target matches by an early alias and by its late canonical spelling; two other
    //    early names compete for the two anchor slots.
    {
        let mut f = Fixture::new();
        let target = dc_entity(&mut f, "Wren Hollow Estate", "organization", 6);
        dc_alias(&f, "dc-alias-src", &target, "Hollowmere");
        let a = dc_entity(&mut f, "Brisk Tarn", "person", 3);
        let b = dc_entity(&mut f, "Coyle Marsh", "person", 2);
        let roles = vec![(target, "alias_target"), (a, "early_a"), (b, "early_b")];
        let query = format!("Hollowmere Brisk Tarn Coyle Marsh {} Wren Hollow Estate", dc_filler(70));
        out.push(DcCase { case: "early_alias_late_canonical", f, roles, query, limit: 6 });
    }
    // 4. An early name outside main's bm25 top 64 (crowded by 70 non-contained rows that
    //    repeat its token) is better evidenced than the two names main delivers.
    {
        let mut f = Fixture::new();
        let crowded = dc_entity(&mut f, "Quillon", "person", 6);
        for i in 0..70 {
            f.add(&format!("Quillon Quillon Quillon Quillon Quillon Zed{i:02}"), "person", date, 0.5, 0.1, "personal");
        }
        let a = dc_entity(&mut f, "Brisk Tarn", "person", 3);
        let b = dc_entity(&mut f, "Coyle Marsh", "person", 2);
        let roles = vec![(crowded, "bm25_crowded"), (a, "early_a"), (b, "early_b")];
        out.push(DcCase { case: "bm25_crowded_early_token", f, roles, query: "Quillon Brisk Tarn Coyle Marsh".into(), limit: 6 });
    }
    // 5. Recheck shape: a useful semantic fact (cosine 0.90) and ten OR-only kiln hits
    //    (cosine 0.75, rejected by the scorer) behind 30 ineligible rows of the old window.
    {
        let mut f = Fixture::new();
        for i in 0..30 {
            f.add(&format!("Kiln is related to Barn {i}"), "knowledge", date, 0.5, 0.1, "personal");
        }
        let mut roles = Vec::new();
        for i in 0..10 {
            let id = f.add(&format!("Noisy kiln chatter item {i} about the barn"), "knowledge", date, 0.5, 0.75, "personal");
            roles.push((id, "noisy_or_hit"));
        }
        let fact = f.add("The glaze firing temperature is logged after each run", "knowledge", date, 0.5, 0.9, "personal");
        roles.push((fact, "useful_fact"));
        out.push(DcCase { case: "or_hits_behind_window_vs_090_fact", f, roles, query: "kiln barn".into(), limit: 6 });
    }
    // 6. Refill after rejection: 120 scorer-rejected semantic rows above the floor fill the
    //    shortlist; the useful row (cosine 0.67, outside the ANN top 120) is reachable only by
    //    lexical discovery behind 30 ineligible rows of the old window.
    {
        let mut f = Fixture::new();
        for i in 0..30 {
            f.add(&format!("Kiln is related to Barn {i}"), "knowledge", date, 0.5, 0.1, "personal");
        }
        for i in 0..120 {
            f.add(&format!("Noisy semantic neighbour number {i}"), "knowledge", date, 0.5, 0.8, "personal");
        }
        let target = f.add("The kiln firing schedule is pinned inside the barn ledger", "knowledge", date, 0.5, 0.67, "personal");
        let roles = vec![(target, "lexical_beyond_window")];
        out.push(DcCase { case: "refill_after_rejection_beyond_window", f, roles, query: "kiln barn".into(), limit: 6 });
    }
    // 7. The same useful row behind 130 ineligible rows: beyond any bounded scan.
    {
        let mut f = Fixture::new();
        for i in 0..130 {
            f.add(&format!("Kiln is related to Barn {i}"), "knowledge", date, 0.5, 0.1, "personal");
        }
        for i in 0..120 {
            f.add(&format!("Noisy semantic neighbour number {i}"), "knowledge", date, 0.5, 0.8, "personal");
        }
        let target = f.add("The kiln firing schedule is pinned inside the barn ledger", "knowledge", date, 0.5, 0.67, "personal");
        let roles = vec![(target, "lexical_beyond_row_100")];
        out.push(DcCase { case: "match_beyond_row_100", f, roles, query: "kiln barn".into(), limit: 6 });
    }
    // 8. One early exact anchor, one partial anchor, spare result slots and a late name.
    {
        let mut f = Fixture::new();
        let exact = dc_entity(&mut f, "Orla Venn", "person", 0);
        let partial = f.add("Leonid North", "person", "2020-01-01T00:00:00Z", 0.5, 0.7948922, "personal");
        let bio = f.add("Leonid is the family member with a long retained biography", "knowledge", "2020-01-01T00:00:00Z", 0.5, 0.77928543, "personal");
        let late = dc_entity(&mut f, "Quist Ferry", "person", 0);
        let roles = vec![(exact, "exact"), (partial, "partial"), (bio, "bio"), (late, "late_name")];
        let query = format!("Orla Venn and Leonid biography {} Quist Ferry", dc_filler(70));
        out.push(DcCase { case: "exact_partial_late_contexts", f, roles, query, limit: 6 });
    }
    // 9. One early exact anchor with a connected fact and a late name with free slots.
    {
        let mut f = Fixture::new();
        let exact = dc_entity(&mut f, "Orla Venn", "person", 0);
        let fact = f.add("Orla Venn maintains the kiln rota", "knowledge", date, 0.5, 0.2, "personal");
        f.connect(&exact, &fact);
        let late = dc_entity(&mut f, "Quist Ferry", "person", 0);
        let roles = vec![(exact, "exact"), (fact, "connected_fact"), (late, "late_name")];
        let query = format!("What should I tell Orla Venn? {} log: Quist Ferry", dc_filler(70));
        out.push(DcCase { case: "late_name_with_free_slots", f, roles, query, limit: 6 });
    }
    out
}
// One automatic request (cheap) over both cuts; the scorer rejects passages saying "Noisy".
fn dc_run(case: &DcCase) -> (Result<Vec<Value>>, RecallTimings) {
    let f = &case.f;
    f.projection.rebuild(Tier::Hot, &AtomicBool::new(false)).unwrap();
    f.projection.rebuild(Tier::Cold, &AtomicBool::new(false)).unwrap();
    dc_prepare(f);
    let score = |documents: &[&str], _: Instant| {
        Ok(documents.iter().map(|d| if d.contains("Noisy") { -10. } else { 1. }).collect())
    };
    let request = RecallRequest {
        query: case.query.clone(),
        effort: "cheap".into(),
        limit: case.limit,
        automatic: true,
        ..Default::default()
    };
    let mut vector = [0f32; 768];
    vector[0] = 1.;
    let timings = RecallTimings::default();
    let rows = Retrieval::passes(
        &f.projection,
        &request,
        &vector,
        Instant::now() + std::time::Duration::from_secs(10),
        &score,
        &timings,
    );
    (rows, timings)
}
// Delivered rows by role (rows in order; `reach` adds every cited connection).
fn dc_describe(case: &DcCase, rows: &Result<Vec<Value>>, status: &str) -> Value {
    let role = |id: &str| {
        case.roles
            .iter()
            .find(|(r, _)| r == id)
            .map_or_else(|| "other".to_owned(), |(_, role)| (*role).to_owned())
    };
    let empty = Vec::new();
    let delivered = rows.as_ref().unwrap_or(&empty);
    let listed: Vec<String> = delivered.iter().map(|r| role(r["id"].as_str().unwrap_or(""))).collect();
    let mut reach = std::collections::BTreeSet::new();
    for r in delivered {
        reach.insert(role(r["id"].as_str().unwrap_or("")));
        for c in r["connections"].as_array().into_iter().flatten() {
            reach.insert(role(c["id"].as_str().unwrap_or("")));
        }
    }
    json!({
        "case": case.case,
        "status": status,
        "rows": listed,
        "contexts": delivered.iter().filter(|r| r["category"] == "entity_context").count(),
        "reach": reach.into_iter().collect::<Vec<_>>(),
    })
}
#[test]
fn differential_cases_report() {
    for case in dc_cases() {
        let (rows, timings) = dc_run(&case);
        let status = dc_status(&timings, &rows);
        println!("DIFF_CASE {}", dc_describe(&case, &rows, &status));
    }
}
