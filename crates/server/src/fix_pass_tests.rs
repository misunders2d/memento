// Review-B fix pass: real-path reproductions over `Retrieval::passes` (the automatic
// two-cut path the HTTP handler and bridge use). Assertions read what delivery carries:
// each row's rendered `text`, its citations (ids, edge ids) and the request outcome.

fn fp_edge(f: &Fixture, a: &str, b: &str) -> String {
    f.store
        .read(|tx| {
            Ok(tx.sql().query_row(
                "SELECT id FROM edge_versions WHERE (src=?1 AND dst=?2) OR (src=?2 AND dst=?1) LIMIT 1",
                [a, b],
                |r| r.get::<_, String>(0),
            )?)
        })
        .unwrap()
}
// Everything a delivered row cites or says, for "never delivered" checks.
fn fp_delivered(rows: &[Value]) -> String {
    rows.iter().map(|r| r.to_string()).collect::<Vec<_>>().join("\n")
}
fn fp_automatic(query: &str, limit: usize) -> RecallRequest {
    RecallRequest { query: query.into(), effort: "cheap".into(), limit, automatic: true, ..Default::default() }
}
fn fp_vector() -> [f32; 768] {
    let mut vector = [0f32; 768];
    vector[0] = 1.;
    vector
}

// #1: a forget and an edge retirement that commit after the Hot cut but before the failed
// archive cut is handled must not survive in the delivered partial context: not in the
// rendered sentence, not as a citation.
#[test]
fn fix1_partial_context_is_rendered_from_a_fresh_cut_after_forget_and_retirement() {
    let mut f = Fixture::new();
    let (p, fact) = gf_person_with_fact(&mut f, "Odile Brack", "Odile Brack keeps the tide tables", "personal");
    let lease = f.add("Odile Brack signed the dock lease", "knowledge", "2026-01-03T00:00:00Z", 0.5, 0.2, "personal");
    f.connect(&p, &lease);
    // A semantic row the scorer rejects: the scorer runs inside the Hot cut.
    f.add("Ferry timetable printed weekly", "knowledge", "2026-01-04T00:00:00Z", 0.5, 0.9, "personal");
    gf_commit(&f);
    gf_rebuild(&f, false); // Cold never built: the archive cut fails.
    let (fact_edge, lease_edge) = (fp_edge(&f, &p, &fact), fp_edge(&f, &p, &lease));
    let fired = std::cell::Cell::new(false);
    let score = |documents: &[&str], _: Instant| {
        if !fired.replace(true) {
            // Lands after the Hot cut pinned its read and before the archive cut fails.
            let preview = f.graph.forget_preview(&fact).unwrap();
            f.graph
                .forget(memento_domain::dto::Forget {
                    command_id: "fp-forget".into(),
                    actor: "owner".into(),
                    why: "Synthetic forget during a stalled archive cut".into(),
                    target: fact.clone(),
                    token: preview["token"].as_str().unwrap().into(),
                })
                .unwrap();
            f.store
                .write(|tx| {
                    tx.sql().execute(
                        "INSERT INTO edge_versions SELECT id,version+1,'gf-c',src,rel,dst,'inactive' FROM edge_versions WHERE id=? ORDER BY version DESC LIMIT 1",
                        [&lease_edge],
                    )?;
                    tx.touch_target(&lease)?;
                    Ok(())
                })
                .unwrap();
        }
        Ok(vec![-10.; documents.len()])
    };
    let (rows, t) = gf_recall_scored(&f, "has Odile Brack written", "", None, 5 * SECOND, &score);
    assert!(fired.get(), "the scorer must run inside the Hot cut");
    let rows = rows.unwrap();
    // Automatic recall stays on curated Hot memory only and never enters a Cold archive cut.
    assert_eq!(t["status"], "complete", "{t}");
    assert!(t["cuts"].as_array().unwrap().iter().all(|c| c["pass"] != "archive"), "{t}");
    assert!(rows.iter().any(|r| r["id"] == p.as_str()), "entity still delivered");
    // A subsequent request sees the committed forget and retirement on its fresh Hot cut.
    let (next, t2) = gf_recall_scored(&f, "has Odile Brack written", "", None, 5 * SECOND, &|d, _| Ok(vec![-10.; d.len()]));
    let next = next.unwrap();
    assert_eq!(t2["status"], "complete", "{t2}");
    let anchor = next.iter().find(|r| r["id"] == p.as_str()).expect("entity still delivered");
    let text = anchor["text"].as_str().unwrap();
    let delivered = fp_delivered(&next);
    for gone in ["tide tables", fact.as_str(), fact_edge.as_str(), "dock lease", lease_edge.as_str()] {
        assert!(!delivered.contains(gone), "{gone:?} delivered after forget/retirement: {text}\n{delivered}");
    }
}

// OD2 (owner decision, pass 4; replaces the earlier "lag stays a distinct failure" default):
// with the projection more than 512 events behind in both tiers, automatic recall searches
// the index as last synchronized plus the live SQLite keyword/name rows, labelled
// `index_behind` (never complete). Live fences hold for rows changed after the index cursor:
// a forgotten fact, a superseded version, a parked candidate and another scope are never
// delivered; a fact written after the cursor arrives through the name path. A labels-only
// Hot answer whose archive cut reads a lagging Cold index is labelled the same way.
// Explicit recall also reports partial coverage, including in MCP.
fn od2_lag(f: &Fixture) {
    f.store
        .write(|tx| {
            let seq: i64 = tx.sql().query_row("SELECT max(seq) FROM vector_blobs", [], |r| r.get(0))?;
            for _ in 0..600 {
                tx.touch_vector(seq, Tier::Hot)?;
                tx.touch_vector(seq, Tier::Cold)?;
            }
            Ok(())
        })
        .unwrap();
}
#[test]
fn od2_file_parts_follow_the_live_scope_when_hot_lags() {
    let f = Fixture::new();
    let id = ranking_media_point(&f, "text", 0.98);
    let text = "Synthetic attachment provenance";
    let source = f.store.read(|tx| Ok(tx.sql().query_row(
        "SELECT episode_id FROM graph_evidence WHERE target=?", [&id], |r| r.get::<_, String>(0),
    )?)).unwrap();
    let reclassify = |scope: &str| f.graph.supersede(serde_json::from_value(json!({
        "command_id":scope, "actor":"owner", "why":"Correct file scope", "old":id, "kind":"correction",
        "new":{"type":"media","text":text,"scope":[scope]},
        "evidence":[{"episode_id":source,"quote":text}]
    })).unwrap()).unwrap();
    assert_eq!(reclassify("professional")["version"], 2);
    gf_rebuild(&f, true);
    assert_eq!(reclassify("personal")["version"], 3);
    od2_lag(&f);
    // The query matches only by vector. The old index can still propose this
    // part for its former scope, and cannot yet find it by its new scope.
    let found = |automatic, scope: Option<&str>| {
        let request = RecallRequest {
            query: "quartz".into(), effort: "cheap".into(), limit: 6, automatic,
            scope: scope.map(str::to_owned), ..Default::default()
        };
        let timings = RecallTimings::default();
        let rows = Retrieval::passes(&f.projection, &request, &fp_vector(), Instant::now() + 5 * SECOND, &ap_pass, &timings).unwrap();
        (ids(&rows).contains(&id), timings.status())
    };
    for automatic in [false, true] {
        assert_eq!(found(automatic, None), (true, "index_behind"));
        assert_eq!(found(automatic, Some("professional")), (false, "index_behind"));
        assert_eq!(found(automatic, Some("personal")), (false, "index_behind"));
    }
    while !f.projection.synchronize(Tier::Hot).unwrap() {}
    for automatic in [false, true] {
        assert_eq!(found(automatic, Some("personal")), (true, "complete"));
        assert_eq!(found(automatic, Some("professional")), (false, "complete"));
    }
}
#[test]
fn od2_index_behind_delivers_labelled_partial_with_live_fences() {
    let mut f = Fixture::new();
    let (p, kept) = gf_person_with_fact(&mut f, "Orla Venn", "Orla Venn maintains the kiln rota", "personal");
    let forgotten = f.add("Orla Venn keeps the glaze ledger", "knowledge", "2026-01-02T00:00:00Z", 0.5, 0.95, "personal");
    f.connect(&p, &forgotten);
    let superseded = f.add("Orla Venn opens the studio at nine", "knowledge", "2026-01-02T00:00:00Z", 0.5, 0.95, "personal");
    f.connect(&p, &superseded);
    let professional = f.add("Orla Venn audits supplier invoices", "knowledge", "2026-01-02T00:00:00Z", 0.5, 0.95, "professional");
    f.connect(&p, &professional);
    gf_candidate(&mut f, "od2-cand", "entity", "person", "Orla Venn", (None, None), "personal", false);
    gf_rebuild(&f, true);
    // Everything below commits after the index cursor.
    f.store
        .write(|tx| {
            tx.sql().execute("INSERT INTO forgotten_targets VALUES(?,'gf-c','node')", [&forgotten])?;
            tx.touch_target(&forgotten)?;
            tx.sql().execute(
                "INSERT INTO node_versions SELECT id,version+1,'gf-c',type,'Orla Venn opens the studio at ten',state,\
                    valid_from,valid_to,NULL,pinned,scope FROM node_versions WHERE id=?",
                [&superseded],
            )?;
            tx.touch_target(&superseded)?;
            tx.sql().execute("INSERT INTO historical_parked_candidates VALUES('od2-cand',NULL)", [])?;
            tx.touch_target("od2-cand")?;
            Ok(())
        })
        .unwrap();
    let fresh = f.add("Orla Venn books the ferry crossing", "knowledge", "2026-01-03T00:00:00Z", 0.5, 0.95, "personal");
    f.connect(&p, &fresh);
    gf_commit(&f);
    od2_lag(&f);
    let query = "What should I tell Orla Venn tomorrow?";
    let (rows, t) = gf_recall(&f, query, "", None, 5 * SECOND);
    let rows = rows.unwrap_or_else(|e| panic!("lag still fails automatic recall: {e:?} {t}"));
    assert_eq!((t["status"].as_str(), t["failure"].as_str()), (Some("index_behind"), Some("index_lag")), "{t}");
    let delivered = fp_delivered(&rows);
    assert!(rows.iter().any(|r| r["id"] == p.as_str()), "entity lost: {delivered}");
    for present in [kept.as_str(), fresh.as_str(), "studio at ten"] {
        assert!(delivered.contains(present), "{present:?} missing: {delivered}");
    }
    for gone in [forgotten.as_str(), "glaze ledger", "studio at nine"] {
        assert!(!delivered.contains(gone), "{gone:?} delivered from a lagging index: {delivered}");
    }
    // The parked candidate is never delivered as a row or connection (J11 with a current fact).
    assert!(rows.iter().all(|r| r["id"] != "od2-cand" && !gf_connections(r).contains(&"od2-cand".to_string())), "{delivered}");
    let (scoped, t) = gf_recall(&f, query, "", Some("personal"), 5 * SECOND);
    assert_eq!(t["status"], "index_behind", "{t}");
    let scoped = fp_delivered(&scoped.unwrap());
    assert!(!scoped.contains(&professional) && !scoped.contains("supplier invoices"), "scope leak: {scoped}");
    // Explicit results use the same live checks for forgotten and superseded facts.
    let explicit = RecallRequest { query: query.into(), effort: "cheap".into(), limit: 6, ..Default::default() };
    let timings = RecallTimings::default();
    let score = |documents: &[&str], _: Instant| Ok(vec![1.; documents.len()]);
    let rows = Retrieval::passes(&f.projection, &explicit, &fp_vector(), Instant::now() + SECOND, &score, &timings).unwrap();
    assert_eq!((timings.status(), timings.incomplete_class()), ("index_behind", Some("index_lag")));
    let delivered = fp_delivered(&rows);
    assert!(delivered.contains(&fresh), "{delivered}");
    // J11 keeps explicit parked anchors, with their current historical label.
    assert!(rows.iter().any(|r| r["id"] == "od2-cand" && r["historical"] == true));
    for gone in [forgotten.as_str(), "glaze ledger", "studio at nine"] {
        assert!(!delivered.contains(gone), "{delivered}");
    }
    let scoped = RecallRequest { scope: Some("personal".into()), ..explicit };
    let rows = Retrieval::passes(&f.projection, &scoped, &fp_vector(), Instant::now() + SECOND, &score, &RecallTimings::default()).unwrap();
    let delivered = fp_delivered(&rows);
    assert!(delivered.contains(&fresh), "{delivered}");
    assert!(!delivered.contains(&professional) && !delivered.contains("supplier invoices"), "{delivered}");
}
#[test]
fn od2_archive_cut_over_a_lagging_cold_index_is_labelled_partial() {
    let mut f = Fixture::new();
    let p = f.add("Odile Brack", "person", "2026-01-01T00:00:00Z", 0.5, 0.1, "personal");
    gf_rebuild(&f, true);
    od2_lag(&f);
    let (rows, t) = gf_recall(&f, "has Odile Brack written", "", None, 5 * SECOND);
    let rows = rows.unwrap_or_else(|e| panic!("hot lag still fails: {e:?} {t}"));
    assert_eq!((t["status"].as_str(), t["failure"].as_str()), (Some("index_behind"), Some("index_lag")), "{t}");
    assert!(rows.iter().any(|r| r["id"] == p.as_str()), "{rows:?}");
    assert!(t["cuts"].as_array().unwrap().iter().all(|c| c["pass"] != "archive"), "{t}");
}

// #3: the intended name inside the old 64-term window keeps its connected offer when two
// better-evidenced unrelated names appear later in the prompt (old path never found them).
#[test]
fn fix3_late_unrelated_names_never_evict_the_early_named_offer() {
    let mut f = Fixture::new();
    let (p, fact) = gf_person_with_fact(&mut f, "Orla Venn", "Orla Venn maintains the kiln rota", "personal");
    let mut noise = Vec::new();
    for name in ["Harrow Mill", "Quist Ferry"] {
        let id = f.add(name, "organization", "2026-01-01T00:00:00Z", 0.5, 0.1, "personal");
        f.store
            .write(|tx| {
                let episode: String = tx.sql().query_row("SELECT episode_id FROM graph_evidence WHERE target=?", [&id], |r| r.get(0))?;
                for i in 1..6 {
                    tx.sql().execute(
                        "INSERT INTO graph_evidence VALUES(?,1,?,0,?,?)",
                        params![id, episode, i, &name[..i]],
                    )?;
                }
                Ok(())
            })
            .unwrap();
        noise.push(id);
    }
    gf_rebuild(&f, true);
    let query = format!("What should I tell Orla Venn tomorrow? {} log: Harrow Mill Quist Ferry", gf_filler(70));
    let (rows, t) = gf_recall(&f, &query, "", None, 5 * SECOND);
    let report = gf_report(&GoalCase { case: "fix3_late_names", entity: Some(p.clone()), connected: vec![fact], forbidden: noise.clone() }, &rows, &t);
    assert_eq!((report["entity_hit"].as_bool(), report["connected_hit"].as_u64()), (Some(true), Some(1)), "{report}");
}

// #3 (slot budget): a late unrelated name must not use the context slot the old path gave
// a recorded connection of an admitted fact.
#[test]
fn fix3_late_name_never_takes_a_recorded_connection_slot() {
    let mut f = Fixture::new();
    let (p, _) = gf_person_with_fact(&mut f, "Orla Venn", "Orla Venn maintains the kiln rota", "personal");
    // An admitted fact connected to a second entity the prompt names (old path: recorded_connection).
    let project = f.add("Lantern Survey", "project", "2026-01-01T00:00:00Z", 0.5, 0.1, "personal");
    let fact = f.add("Survey drones map the estuary every spring", "knowledge", "2026-01-02T00:00:00Z", 0.5, 0.9, "personal");
    f.connect(&fact, &project);
    let late = f.add("Harrow Mill", "organization", "2026-01-01T00:00:00Z", 0.5, 0.1, "personal");
    gf_rebuild(&f, true);
    // "Lantern" alone: the project is reached through the fact's recorded connection,
    // not as an exact name anchor.
    let base = "Orla Venn asked about the Lantern drones";
    let request = |query: &str| {
        let score = |documents: &[&str], _: Instant| Ok(vec![1.; documents.len()]);
        Retrieval::passes(&f.projection, &fp_automatic(query, 6), &fp_vector(), Instant::now() + 5 * SECOND, &score, &RecallTimings::default()).unwrap()
    };
    let without = request(base);
    let ids = |rows: &[Value]| rows.iter().map(|r| r["id"].as_str().unwrap_or("").to_owned()).collect::<Vec<_>>();
    assert!(ids(&without).contains(&p) && ids(&without).contains(&project), "baseline offer: {without:?}");
    let with = request(&format!("{base} {} Harrow Mill", gf_filler(70)));
    for id in ids(&without) {
        assert!(ids(&with).contains(&id), "late name {late} evicted {id}: {:?}", ids(&with));
    }
}

// #8: the parked policy runs before slots are allocated: two parked exact anchors never
// crowd out an admitted current fact at limit 2.
#[test]
fn fix8_parked_anchors_never_take_slots_from_a_current_fact() {
    let mut f = Fixture::new();
    for (id, name) in [("gf-park-1", "Tamsin Hollow"), ("gf-park-2", "Ivo Marsh")] {
        gf_candidate(&mut f, id, "entity", "person", name, (None, None), "personal", true);
    }
    let fact = f.add("Archive boxes move to the north shed on Friday", "knowledge", "2026-01-02T00:00:00Z", 0.5, 0.9, "personal");
    gf_rebuild(&f, true);
    let score = |documents: &[&str], _: Instant| Ok(vec![1.; documents.len()]);
    let rows = Retrieval::passes(&f.projection, &fp_automatic("Tamsin Hollow and Ivo Marsh: where do archive boxes go", 2), &fp_vector(), Instant::now() + 5 * SECOND, &score, &RecallTimings::default()).unwrap();
    assert!(rows.iter().any(|r| r["id"] == fact.as_str()), "current fact lost to parked anchors: {rows:?}");
    assert_eq!(rows.iter().filter(|r| gf_parked(r)).count(), 0, "{rows:?}");
}

// #8: an unconfirmed name-match hint is not a current fact; it never suppresses the one
// labelled parked fallback.
#[test]
fn fix8_identity_hint_alone_never_suppresses_the_parked_fallback() {
    let mut f = Fixture::new();
    gf_candidate(&mut f, "gf-park-1", "entity", "person", "Tamsin Hollow", (None, None), "personal", true);
    // A current (unparked) pending candidate whose only connection is a name-match hint
    // to a durable entry the prompt does not name exactly.
    gf_candidate(&mut f, "gf-pend-1", "entity", "person", "Ivo Marsh", (None, None), "personal", false);
    let durable = f.add("Ivo Marshall", "person", "2026-01-01T00:00:00Z", 0.5, 0.1, "personal");
    f.store
        .write(|tx| {
            tx.sql().execute(
                "INSERT INTO candidate_entity_matches VALUES('gf-pend-1',?,1,NULL,1,'fixture','synthetic','2026-01-01T00:00:00Z')",
                [&durable],
            )?;
            Ok(())
        })
        .unwrap();
    gf_rebuild(&f, true);
    let (rows, t) = gf_recall(&f, "Tamsin Hollow and Ivo Marsh", "", None, 5 * SECOND);
    let rows = rows.unwrap();
    let hinted = rows.iter().any(|r| r["connections"].as_array().is_some_and(|c| c.iter().any(|c| c["basis"] == "candidate_entity_match")));
    assert!(hinted, "fixture must deliver the hint-only connection: {rows:?} {t}");
    let parked: Vec<&Value> = rows.iter().filter(|r| gf_parked(r)).collect();
    assert_eq!(parked.len(), 1, "hint suppressed the parked fallback: {rows:?}");
    assert!(parked[0]["text"].as_str().unwrap().starts_with("Unverified historical"));
}
