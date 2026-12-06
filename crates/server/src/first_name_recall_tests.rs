// Narrow first-name identity ask (`Who is Arlen?`, bare `Arlen`): one canonical person row with
// its current recorded relationships on the early pass and, identical, on the full automatic
// request, without the rarity scan. Synthetic names only. The ranking path is the real one;
// query vectors are synthetic and the passage scorer always passes (no embedding model).
const NAME_DATE: &str = "2026-01-01T00:00:00Z";
const LABEL: &str = "First-name match";

struct Arlen {
    f: Fixture,
    person: String,
    org: String,
    sibling: String,
    former: String,
    secret: String,
}
// `Arlen Hart`, a current employer and family role, a forgotten former employer, a neighbor of a
// sensitive type, 24 generic mentions and prior-test notes that carry the word "Arlen".
fn arlen() -> Arlen {
    arlen_notes(0.7)
}
// `note_cosine`: how close the prior-test notes are to the (synthetic) query vector; below the
// recall floor they are not retrieved, so only the name routes can offer the person.
fn arlen_notes(note_cosine: f32) -> Arlen {
    let mut f = Fixture::new();
    let person = f.add("Arlen Hart", "person", NAME_DATE, 0.5, 0.99, "professional");
    let org = f.add("Hawthorn Weave", "organization", NAME_DATE, 0.2, 0.7, "professional");
    let sibling = f.add("Mira Hart", "person", NAME_DATE, 0.2, 0.7, "professional");
    let former = f.add("Former Acme", "organization", NAME_DATE, 1., 0.7, "professional");
    let secret = f.add("Vault Holdings", "vault_entity", NAME_DATE, 1., 0.7, "professional");
    let mut notes = Vec::new();
    for n in 0..24 {
        notes.push(f.add(
            &format!("Arlen test note {n} about the pilot run"),
            "knowledge",
            NAME_DATE,
            0.5,
            note_cosine,
            "professional",
        ));
    }
    f.store
        .write(|tx| {
            let db = tx.sql();
            db.execute("INSERT INTO memory_types VALUES('vault_entity','entity',1,'c0')", [])?;
            for (n, note) in notes.iter().enumerate() {
                connected_fixture_edge(db, &format!("a-{n:03}"), note, "mentions", &person)?;
            }
            connected_fixture_edge(db, "z-works", &person, "works_in", &org)?;
            connected_fixture_edge(db, "z-sibling", &person, "sibling_of", &sibling)?;
            connected_fixture_edge(db, "z-former", &person, "works_in", &former)?;
            db.execute(
                "INSERT INTO edge_versions SELECT id,2,commit_id,src,rel,dst,'forgotten' FROM edge_versions WHERE id='z-former'",
                [],
            )?;
            connected_fixture_edge(db, "z-vault", &person, "advised_by", &secret)?;
            Ok(())
        })
        .unwrap();
    crate::name_index::build_now(&f.store);
    Arlen { f, person, org, sibling, former, secret }
}
fn linked_ids(row: &Value) -> Vec<&str> {
    row["connections"].as_array().unwrap().iter().filter_map(|c| c["id"].as_str()).collect()
}
fn identity_rows(rows: &[Value]) -> Vec<&Value> {
    rows.iter().filter(|r| r["text"].as_str().is_some_and(|t| t.starts_with(LABEL))).collect()
}

#[test]
fn a_first_name_identity_ask_gets_the_canonical_person_and_current_relationships() {
    let a = arlen();
    for (prompt, scope) in [
        ("Who is Arlen?", Some("professional")),
        ("Who is Arlen?", None),
        ("Arlen", None),
        ("arlen", Some("professional")),
        ("who's Arlen", None),
        ("Tell me about Arlen.", Some("professional")),
    ] {
        let (early, timings) = early_rows(&a.f, &early_request(prompt, scope));
        let early = early.unwrap_or_else(|| panic!("no early identity offer for {prompt:?} {scope:?}"));
        assert_eq!(early.len(), 1, "{prompt}: {early:?}");
        let row = &early[0];
        assert_eq!((row["id"].as_str(), row["category"].as_str()), (Some(a.person.as_str()), Some("entity_context")));
        // A first-name match: labelled, never an alias or an exact full name.
        assert_eq!(row["match"], "partial_entity_name", "{prompt}");
        assert!(row["text"].as_str().unwrap().starts_with(LABEL), "{prompt}: {}", row["text"]);
        assert!(row["text"].as_str().unwrap().contains("Arlen Hart [person; professional]"));
        assert!(!row["text"].as_str().unwrap().contains("matched alias"));
        assert!(row["cosine"].is_null() && row["score"].is_null());
        // The recorded relationships lead, current only: the employer and the family role, not
        // a generic mention, the forgotten former employer or the sensitive neighbor.
        let linked = linked_ids(row);
        assert!(linked.contains(&a.org.as_str()) && linked.contains(&a.sibling.as_str()), "{linked:?}");
        assert!(![&a.former, &a.secret].iter().any(|id| linked.contains(&id.as_str())), "{linked:?}");
        assert_ne!(row["connections"][0]["relation"], "mentions");
        assert_ne!(row["connections"][1]["relation"], "mentions");
        // Labelled partial, never complete; the full request of the demand follows.
        assert!(timings.is_early());
        assert_eq!((timings.status(), timings.incomplete_class()), ("semantic_pending", Some("pending")));
        // The full automatic request offers the same person with the same connections, whether a
        // retained note already led to them (unlabelled, as a recorded connection) or not.
        let full = a.f.recall(prompt, 6, true, scope);
        let same = full.iter().find(|r| r["id"] == row["id"] && r["category"] == "entity_context")
            .unwrap_or_else(|| panic!("the full request drops the identity for {prompt:?} {scope:?}: {full:?}"));
        assert_eq!(same["connections"], row["connections"], "{prompt}");
        assert!(row["text"].as_str().unwrap().ends_with(same["text"].as_str().unwrap().trim_start_matches(LABEL)));
    }
    // Notes the ranking does not retrieve: only the name routes can answer, and the full request
    // places the very row the early pass offered (this is where the old rarity rule dropped it:
    // 25 carriers of the word exceed max(16, population/100)).
    let a = arlen_notes(0.0);
    for scope in [None, Some("professional")] {
        let early = early_rows(&a.f, &early_request("Who is Arlen?", scope)).0.unwrap();
        let full = a.f.recall("Who is Arlen?", 6, true, scope);
        let same = full.iter().find(|r| r["id"] == a.person.as_str() && r["category"] == "entity_context")
            .unwrap_or_else(|| panic!("the full request drops the identity {scope:?}: {full:?}"));
        assert_eq!((&same["text"], &same["connections"]), (&early[0]["text"], &early[0]["connections"]));
    }
}

#[test]
fn only_a_narrow_identity_ask_takes_the_first_name_path() {
    let a = arlen();
    for prompt in [
        "Who is Arlen and what did he decide about the pilot run?",
        "Arlen asked about the lab",
        "Who is Arlen's manager?",
        "What is the pilot run?",
        "who looks after the weekly calibration",
        "Arlen Arlen",
        "Is Arlen",
        "May we deploy this?",
        "who is",
        "who",
    ] {
        assert!(early_rows(&a.f, &early_request(prompt, Some("professional"))).0.is_none(), "{prompt}");
        let full = a.f.recall(prompt, 6, true, Some("professional"));
        assert!(identity_rows(&full).is_empty(), "{prompt}: {full:?}");
    }
    // A mixed ask keeps its semantic context: the notes are still ranked, not replaced.
    let mixed = a.f.recall("Who is Arlen and what did he say in the pilot run notes?", 6, true, Some("professional"));
    assert!(mixed.iter().any(|r| r["text"].as_str().is_some_and(|t| t.contains("pilot run"))), "{mixed:?}");
    // The exact full name still takes the exact-name path (not the first-name label).
    let exact = early_rows(&a.f, &early_request("Who is Arlen Hart?", Some("professional"))).0.unwrap();
    assert!(identity_rows(&exact).is_empty() && exact[0]["id"] == a.person.as_str(), "{exact:?}");
}

#[test]
fn a_real_namesake_or_pending_record_is_never_a_confident_first_name_match() {
    let setups: [(&str, fn(&mut Arlen)); 7] = [
        ("second person", |a| {
            a.f.add("Arlen Stone", "person", NAME_DATE, 0.5, 0.9, "professional");
        }),
        ("same spelling", |a| {
            a.f.add("Arlen Hart", "person", NAME_DATE, 0.5, 0.9, "professional");
        }),
        ("other type", |a| {
            a.f.add("Arlen Labs", "organization", NAME_DATE, 0.5, 0.9, "professional");
        }),
        ("surname position", |a| {
            a.f.add("Mira Arlen", "person", NAME_DATE, 0.5, 0.9, "professional");
        }),
        ("exact one-word entity", |a| {
            a.f.add("Arlen", "person", NAME_DATE, 0.5, 0.9, "professional");
        }),
        ("reviewed alias", |a| {
            a.f.store
                .write(|tx| {
                    let db = tx.sql();
                    db.execute("INSERT INTO entity_merges SELECT 'reviewed-source',id,commit_id FROM node_versions WHERE id=?1 AND version=1", [&a.sibling])?;
                    db.execute("INSERT INTO alias_fts VALUES('reviewed-source','Arlen')", [])?;
                    Ok(())
                })
                .unwrap();
        }),
        ("pending candidate", |a| {
            let episode = a.f.store.capture(serde_json::from_value(json!({
                "source":"synthetic","event_id":"pending-arlen","conversation_id":"pending-arlen",
                "kind":"user","text":"Arlen","metadata":{}
            })).unwrap()).unwrap();
            a.f.store
                .write(|tx| {
                    let db = tx.sql();
                    db.execute("INSERT INTO extraction_runs SELECT 'pending-run',commit_id,?2,'test','test','[]','{}','2026-10-25' FROM node_versions WHERE id=?1 AND version=1", params![a.person, episode.id])?;
                    db.execute("INSERT INTO candidates VALUES('pending-arlen','pending-run','entity','person','Arlen','Exact source',NULL,NULL,1,NULL,NULL,'[\"professional\"]')", [])?;
                    db.execute("INSERT INTO graph_evidence VALUES('pending-arlen',1,?1,0,5,'Arlen')", [&episode.id])?;
                    Ok(())
                })
                .unwrap();
        }),
    ];
    for (label, setup) in setups {
        let mut a = arlen();
        setup(&mut a);
        crate::name_index::build_now(&a.f.store);
        for prompt in ["Who is Arlen?", "Arlen"] {
            assert!(early_rows(&a.f, &early_request(prompt, Some("professional"))).0.is_none(), "{label}: {prompt}");
            let full = a.f.recall(prompt, 6, true, Some("professional"));
            assert!(identity_rows(&full).is_empty(), "{label}: {prompt}: {full:?}");
        }
    }
    // The only bearer of the name is not a person: no given-name identity to answer with.
    let mut f = Fixture::new();
    let lab = f.add("Arlen Labs", "organization", NAME_DATE, 0.5, 0.9, "professional");
    let city = f.add("Harbor Town", "place", NAME_DATE, 0.5, 0.9, "professional");
    f.store.write(|tx| connected_fixture_edge(tx.sql(), "z-lab", &lab, "based_in", &city)).unwrap();
    crate::name_index::build_now(&f.store);
    assert!(early_rows(&f, &early_request("Who is Arlen?", Some("professional"))).0.is_none());
    assert!(identity_rows(&f.recall("Who is Arlen?", 6, true, Some("professional"))).is_empty());
}

#[test]
fn stale_hidden_forgotten_out_of_scope_and_sensitive_records_are_not_a_first_name_match() {
    let prompt = "Who is Arlen?";
    // Out of scope: another scope never sees the person nor learns of the namesake.
    let a = arlen();
    assert!(early_rows(&a.f, &early_request(prompt, Some("personal"))).0.is_none());
    assert!(identity_rows(&a.f.recall(prompt, 6, true, Some("personal"))).is_empty());
    // Renamed (the current version no longer has the name; the index still holds the old one).
    let a = arlen();
    a.f.store
        .write(|tx| {
            tx.sql().execute("INSERT INTO node_versions SELECT id,2,commit_id,type,'Marcus Hart',state,valid_from,valid_to,superseded_by,pinned,scope FROM node_versions WHERE id=?1 AND version=1", [&a.person])?;
            Ok(())
        })
        .unwrap();
    assert!(early_rows(&a.f, &early_request(prompt, None)).0.is_none());
    assert!(identity_rows(&a.f.recall(prompt, 6, true, None)).is_empty());
    // Retired, and merged away into another entity.
    for retire in [
        "INSERT INTO node_versions SELECT id,2,commit_id,type,text,'superseded',valid_from,valid_to,superseded_by,pinned,scope FROM node_versions WHERE id=?1 AND version=1",
        "INSERT INTO entity_merges VALUES(?1,'merge-target','c0')",
    ] {
        let a = arlen();
        a.f.store.write(|tx| { tx.sql().execute(retire, [&a.person])?; Ok(()) }).unwrap();
        assert!(early_rows(&a.f, &early_request(prompt, None)).0.is_none(), "{retire}");
        assert!(identity_rows(&a.f.recall(prompt, 6, true, None)).is_empty(), "{retire}");
    }
    // Forgotten after the name index was built: honoured on the live read.
    let a = arlen();
    assert!(early_rows(&a.f, &early_request(prompt, None)).0.is_some());
    a.f.store
        .write(|tx| {
            tx.sql().execute("INSERT INTO forgotten_targets SELECT ?1,commit_id,'node' FROM node_versions WHERE id=?1", [&a.person])?;
            Ok(())
        })
        .unwrap();
    assert!(early_rows(&a.f, &early_request(prompt, None)).0.is_none());
    assert!(identity_rows(&a.f.recall(prompt, 6, true, None)).is_empty());
    // A sensitive person type is never a confident fast match.
    let a = arlen();
    a.f.store.write(|tx| { tx.sql().execute("INSERT INTO memory_types VALUES('person','entity',1,'c0')", [])?; Ok(()) }).unwrap();
    crate::name_index::build_now(&a.f.store);
    assert!(early_rows(&a.f, &early_request(prompt, None)).0.is_none());
    assert!(identity_rows(&a.f.recall(prompt, 6, true, None)).is_empty());
    // A namesake that is itself forgotten or out of scope does not block the unambiguous one.
    let mut a = arlen();
    let hidden = a.f.add("Arlen Stone", "person", NAME_DATE, 0.5, 0.9, "personal");
    let gone = a.f.add("Mira Arlen", "person", NAME_DATE, 0.5, 0.9, "professional");
    a.f.store
        .write(|tx| {
            tx.sql().execute("INSERT INTO forgotten_targets SELECT ?1,commit_id,'node' FROM node_versions WHERE id=?1", [&gone])?;
            Ok(())
        })
        .unwrap();
    crate::name_index::build_now(&a.f.store);
    let early = early_rows(&a.f, &early_request(prompt, Some("professional"))).0;
    assert!(early.is_some_and(|rows| rows[0]["id"] == a.person.as_str()));
    let _ = hidden;
}

// The rarity scan is bypassed for a confidently answered identity ask, and kept for every other
// request: the early and full requests through the HTTP route, real ranking path.
struct FirstTurnRecall(Arc<Store>, Arc<Projection>);
impl crate::Recall for FirstTurnRecall {
    fn recall(&self, request: &RecallRequest, deadline: Instant) -> Result<Vec<Value>> {
        self.recall_timed(request, deadline, &RecallTimings::default())
    }
    fn recall_timed(&self, request: &RecallRequest, deadline: Instant, timings: &RecallTimings) -> Result<Vec<Value>> {
        // `Retrieval::recall_timed` without the encoder: names first, then the ranking path.
        if let Some(rows) = Retrieval::early_names(&self.0, request, deadline.min(Instant::now() + EARLY_DEADLINE), timings)? {
            return Ok(rows);
        }
        TimedRecall(self.1.clone()).recall_timed(request, deadline, timings)
    }
    fn ready(&self) -> bool { true }
}
#[test]
fn the_identity_ask_over_http_skips_the_rarity_scan_early_and_full() {
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let a = arlen_notes(0.0);
    for tier in [Tier::Hot, Tier::Cold] {
        a.f.projection.rebuild(tier, &AtomicBool::new(false)).unwrap();
    }
    let mut state = crate::AppState::new(a.f.store.clone()).unwrap();
    state.recall = Some(Arc::new(FirstTurnRecall(a.f.store.clone(), a.f.projection.clone())));
    let ask = |q: &str, early: bool| format!("/recall?q={}&automatic=true&scope=professional&explain=true{}", q.replace(' ', "%20").replace('?', "%3F"), if early { "&early=true" } else { "" });
    // Early: names-first, labelled partial, no semantic route yet.
    let early = runtime.block_on(call(&state, "GET", &ask("Who is Arlen?", true), None));
    assert_eq!((&early["recall_stage"], &early["recall_status"]), (&json!("early"), &json!("semantic_pending")), "{early}");
    assert_eq!(early["memories"][0]["id"], a.person.as_str());
    assert_eq!(us(&early["timings"], "partial_population") + us(&early["timings"], "partial_df"), 0);
    // Full: the same canonical row, complete, with no population count or rarity probe.
    let full = runtime.block_on(call(&state, "GET", &ask("Who is Arlen?", false), None));
    assert!(full.get("recall_stage").is_none() && full.get("recall_status").is_none(), "{full}");
    let row = full["memories"].as_array().unwrap().iter().find(|r| r["id"] == a.person.as_str()).expect("identity in the full result");
    assert_eq!((&row["text"], &row["connections"]), (&early["memories"][0]["text"], &early["memories"][0]["connections"]));
    assert_eq!((us(&full["timings"], "partial_population"), us(&full["timings"], "partial_df")), (0, 0), "{}", full["timings"]);
    // A non-identity prompt about the same person keeps the rarity probe.
    let other = runtime.block_on(call(&state, "GET", &ask("Arlen asked about the lab", false), None));
    assert!(us(&other["timings"], "partial_df") > 0, "{}", other["timings"]);
}
