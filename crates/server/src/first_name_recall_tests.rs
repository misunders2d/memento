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
    arlen_named("Arlen Hart", note_cosine)
}

fn arlen_named(name: &str, note_cosine: f32) -> Arlen {
    let mut f = Fixture::new();
    let person = f.add(name, "person", NAME_DATE, 0.5, 0.99, "professional");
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
    // Explicit identity asks: the word is one of 25 carriers in ordinary notes here, which a bare
    // or topic ask would not tolerate (see `a_bare_or_topic_ask_needs_a_word_few_records_carry`).
    for (prompt, scope) in [
        ("Who is Arlen?", Some("professional")),
        ("Who is Arlen?", None),
        ("Why is Arlen?", None),
        ("who was arlen", Some("professional")),
        ("who's Arlen", None),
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
fn the_early_offer_handles_a_single_word_name_inside_a_longer_prompt() {
    let mut a = arlen_named("Arlen", 0.0);
    let prompt = "Let's test again. Who is Arlen? Don't use explicit recall";
    for request in ["Who is Arlen?", prompt] {
        let (early, timings) = early_rows(&a.f, &early_request(request, Some("professional")));
        let rows = early.expect("the explicit identity question should get an early offer");
        assert_eq!(rows[0]["id"], a.person.as_str());
        assert_eq!(rows[0]["match"], "entity_name");
        assert!(linked_ids(&rows[0]).contains(&a.org.as_str()));
        assert_eq!(timings.status(), "semantic_pending");
    }
    for request in [
        "Arlen",
        "Tell me about Arlen",
        "Who is Arlen and what did he decide?",
        "Who is Arlen? Who is Mira?",
        "I pasted \"Who is Arlen?\" as an example.",
    ] {
        assert!(early_rows(&a.f, &early_request(request, Some("professional"))).0.is_none(), "{request}");
    }
    a.f.add("Arlen Labs", "organization", NAME_DATE, 0.5, 0.9, "professional");
    assert!(early_rows(&a.f, &early_request(prompt, Some("professional"))).0.is_none());
}

#[test]
fn the_early_offer_cites_a_role_for_one_of_two_separate_name_matches() {
    let mut a = arlen();
    let short = a.f.add("Arlen", "person", NAME_DATE, 0.9, 0.9, "professional");
    a.f.add("Mira Stone — worked with Arlen", "person", NAME_DATE, 0.9, 0.9, "professional");
    let text = "Arlen Hart's professional contact record lists them as Director of Operations at Hawthorn Weave.";
    let role = a.f.add(text, "knowledge", NAME_DATE, 0.8, 0.0, "professional");
    let tool = a.f.add("T3 Code", "tool", NAME_DATE, 0.8, 0.0, "professional");
    a.f.store.write(|tx| {
        connected_fixture_edge(tx.sql(), "role-mention", &role, "mentions", &a.person)?;
        connected_fixture_edge(tx.sql(), "t3-connection", &tool, "related_to", &a.org)
    }).unwrap();
    let header_match = early_rows(
        &a.f, &early_request("What is T3 Code?", Some("professional")),
    ).0.unwrap();
    assert_eq!(header_match[0]["id"], tool.as_str());
    let prompt = "Let's test again. Who is Arlen? Don't use explicit recall";
    let delegated = format!(
        "[T3 Code: the agent in T3 thread \"fixture\" sent this message, not the user.]\n\n{prompt}"
    );
    for query in [prompt, &delegated] {
        let request = early_request(query, Some("professional"));
        let rows = early_rows(&a.f, &request).0.expect("a cited, ambiguous result");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], a.person.as_str());
        let offer = rows[0]["text"].as_str().unwrap();
        assert!(offer.starts_with("Possible match"));
        assert!(offer.contains("Separate stored entries"));
        assert!(offer.contains(&format!("[memory:{role}] {text}")));
        assert!(rows[0]["connections"].as_array().unwrap().iter().any(|c| {
            c["relation"] == "works_in" && c["text"] == "Hawthorn Weave"
        }));
        assert!(offer.len() < 300);
    }

    // No role borrowed from the other identity or from a retired link.
    a.f.store.write(|tx| {
        tx.sql().execute(
            "INSERT INTO edge_versions SELECT id,2,commit_id,src,rel,dst,'forgotten'
             FROM edge_versions WHERE id='role-mention'",
            [],
        )?;
        connected_fixture_edge(tx.sql(), "short-mention", &role, "mentions", &short)
    }).unwrap();
    let request = early_request(prompt, Some("professional"));
    assert!(early_rows(&a.f, &request).0.is_none());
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
    let setups: [(&str, fn(&mut Arlen)); 14] = [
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
        // Punctuation and gloss are part of a rival's spelling: none of these starts with the word
        // as a name head would read it.
        ("surname first with a comma", |a| {
            a.f.add("Stone, Arlen", "person", NAME_DATE, 0.5, 0.9, "professional");
        }),
        ("parenthesised given name", |a| {
            a.f.add("Alexander (Arlen) Stone", "person", NAME_DATE, 0.5, 0.9, "professional");
        }),
        ("word only in the gloss", |a| {
            a.f.add("Hawthorn Annex \u{2014} Arlen's old office", "place", NAME_DATE, 0.5, 0.9, "professional");
        }),
        ("accented spelling", |a| {
            a.f.add("Arl\u{e9}n Voss", "person", NAME_DATE, 0.5, 0.9, "professional");
        }),
        ("decomposed accent", |a| {
            a.f.add("Arle\u{301}n Voss", "person", NAME_DATE, 0.5, 0.9, "professional");
        }),
        ("capitalised other spelling", |a| {
            a.f.add("ARLEN-Quinn", "person", NAME_DATE, 0.5, 0.9, "professional");
        }),
        ("exact one-word entity", |a| {
            a.f.add("Arlen", "person", NAME_DATE, 0.5, 0.9, "professional");
        }),
        ("reviewed alias of another identity", |a| {
            a.f.store
                .write(|tx| {
                    let db = tx.sql();
                    db.execute("INSERT INTO entity_merges SELECT 'reviewed-source',id,commit_id FROM node_versions WHERE id=?1 AND version=1", [&a.sibling])?;
                    db.execute("INSERT INTO alias_fts VALUES('reviewed-source','Arlen')", [])?;
                    Ok(())
                })
                .unwrap();
        }),
        // Several aliases of one other identity, spelled in other ways, still name a rival.
        ("several aliases of another identity", |a| {
            a.f.store
                .write(|tx| {
                    let db = tx.sql();
                    for (n, spelling) in ["Al \"Arlen\" Hart", "stone, arlen", "ARLEN"].iter().enumerate() {
                        let source = format!("reviewed-{n}");
                        db.execute("INSERT INTO entity_merges SELECT ?1,id,commit_id FROM node_versions WHERE id=?2 AND version=1", params![source, a.org])?;
                        db.execute("INSERT INTO alias_fts VALUES(?1,?2)", params![source, spelling])?;
                    }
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
    // The typo frame takes the same route end to end.
    let why = runtime.block_on(call(&state, "GET", &ask("Why is Arlen?", true), None));
    assert_eq!((&why["recall_stage"], &why["memories"][0]["id"]), (&json!("early"), &json!(a.person)), "{why}");
    let why = runtime.block_on(call(&state, "GET", &ask("Why is Arlen?", false), None));
    assert!(why["memories"].as_array().unwrap().iter().any(|r| r["id"] == a.person.as_str()), "{why}");
    assert_eq!((us(&why["timings"], "partial_population"), us(&why["timings"], "partial_df")), (0, 0), "{}", why["timings"]);
    // A non-identity prompt about the same person keeps the rarity probe.
    let other = runtime.block_on(call(&state, "GET", &ask("Arlen asked about the lab", false), None));
    assert!(us(&other["timings"], "partial_df") > 0, "{}", other["timings"]);
}

// A person with one recorded connection, `extra` ordinary notes carrying the first name and no
// other trace of it: the store a bare or topic ask is judged on.
fn rory(extra: usize) -> (Fixture, String) {
    let mut f = Fixture::new();
    let person = f.add("Rory Pike", "person", NAME_DATE, 0.5, 0.99, "professional");
    let org = f.add("Cobalt Quay", "organization", NAME_DATE, 0.2, 0.7, "professional");
    for n in 0..extra {
        f.add(&format!("Rory mentioned the harbor survey {n}"), "knowledge", NAME_DATE, 0.5, 0.0, "professional");
    }
    f.store.write(|tx| connected_fixture_edge(tx.sql(), "z-works", &person, "works_in", &org)).unwrap();
    crate::name_index::build_now(&f.store);
    (f, person)
}

#[test]
fn a_bare_or_topic_ask_needs_a_word_few_records_carry() {
    let bare = ["Rory", "rory?", "Tell me about Rory.", "What do you know about Rory?", "Do you know Rory"];
    let (f, person) = rory(3);
    // A bare word or topic frame is never offered eagerly on the early pass (it may be prose or a
    // common word: `Tell me about Ruby`, `Bill`); the full request offers the one rare-word person.
    for prompt in bare {
        assert!(early_rows(&f, &early_request(prompt, Some("professional"))).0.is_none(), "{prompt}");
        let full = f.recall(prompt, 6, true, Some("professional"));
        let row = identity_rows(&full);
        assert!(row.len() == 1 && row[0]["id"] == person.as_str(), "{prompt}: {full:?}");
    }
    for prompt in ["Who is Rory?", "Why is Rory?"] {
        let early = early_rows(&f, &early_request(prompt, Some("professional"))).0.unwrap_or_else(|| panic!("{prompt}"));
        assert_eq!((early.len(), early[0]["id"].as_str()), (1, Some(person.as_str())), "{prompt}");
        assert!(early[0]["text"].as_str().unwrap().starts_with(LABEL), "{prompt}");
        let full = f.recall(prompt, 6, true, Some("professional"));
        assert!(full.iter().any(|r| r["id"] == person.as_str() && r["category"] == "entity_context"), "{prompt}: {full:?}");
    }
    // The word is now a common one in ordinary records: a bare or topic ask (`Tell me about
    // Ruby`, `Bill`) takes the ordinary routes, while an explicit identity ask still names the one
    // person.
    let (f, person) = rory(20);
    for prompt in bare {
        assert!(early_rows(&f, &early_request(prompt, Some("professional"))).0.is_none(), "{prompt}");
        assert!(identity_rows(&f.recall(prompt, 6, true, Some("professional"))).is_empty(), "{prompt}");
    }
    // 17 postings is the first count over the floor of 16 (3 and 6 notes above are under it).
    for prompt in ["Who is Rory?", "Why is Rory?"] {
        let early = early_rows(&f, &early_request(prompt, Some("professional"))).0.unwrap_or_else(|| panic!("{prompt}"));
        assert_eq!(early[0]["id"], person.as_str(), "{prompt}");
    }
}

#[test]
fn a_connectionless_person_is_no_hit_early_or_full_and_never_takes_a_fact_s_slot() {
    let mut f = Fixture::new();
    let person = f.add("Sam Quill", "person", NAME_DATE, 0.5, 0.99, "professional");
    let fact = f.add("Sam asked about the workshop schedule", "knowledge", NAME_DATE, 0.9, 0.9, "professional");
    crate::name_index::build_now(&f.store);
    for prompt in ["Who is Sam?", "Why is Sam?"] {
        assert!(early_rows(&f, &early_request(prompt, Some("professional"))).0.is_none(), "{prompt}");
        for limit in [1, 6] {
            let full = f.recall(prompt, limit, true, Some("professional"));
            // The partial route may still describe the person (unlabelled, "No recorded
            // connections"); the first-name row never does.
            assert!(identity_rows(&full).is_empty(), "{prompt} {limit}: {full:?}");
            assert_eq!(full.first().map(|r| &r["id"]), Some(&json!(fact)), "{prompt} {limit}: {full:?}");
        }
    }
    // A recorded connection makes it a hit; at limit 1 the lead fact still keeps its slot.
    let sibling = f.add("Mira Quill", "person", NAME_DATE, 0.2, 0.7, "professional");
    f.store.write(|tx| connected_fixture_edge(tx.sql(), "z-sibling", &person, "sibling_of", &sibling)).unwrap();
    crate::name_index::build_now(&f.store);
    let early = early_rows(&f, &early_request("Who is Sam?", Some("professional"))).0.unwrap();
    assert_eq!(early[0]["id"], person.as_str());
    let one = f.recall("Who is Sam?", 1, true, Some("professional"));
    assert_eq!((one.len(), one[0]["id"].as_str()), (1, Some(fact.as_str())), "{one:?}");
    let two = f.recall("Who is Sam?", 2, true, Some("professional"));
    assert_eq!((two[0]["id"].as_str(), identity_rows(&two).len()), (Some(fact.as_str()), 1), "{two:?}");
}

#[test]
fn the_persons_own_alias_is_no_rival_and_collisions_fold_case_script_and_composition() {
    // Own alias: a reviewed alias that resolves to this very person leaves the ask unambiguous.
    let a = arlen_notes(0.0);
    a.f.store
        .write(|tx| {
            let db = tx.sql();
            db.execute("INSERT INTO entity_merges SELECT 'own-source',id,commit_id FROM node_versions WHERE id=?1 AND version=1", [&a.person])?;
            db.execute("INSERT INTO alias_fts VALUES('own-source','Arlen')", [])?;
            Ok(())
        })
        .unwrap();
    crate::name_index::build_now(&a.f.store);
    let early = early_rows(&a.f, &early_request("Who is Arlen?", Some("professional"))).0.expect("own alias is no rival");
    assert_eq!(early[0]["id"], a.person.as_str());
    // The Georgian cases SQLite's unicode61 tokenizer misses: `ანა` matches `ანა ბერი` there but
    // neither `მირა ᲐᲜᲐ` nor `ᲐᲜᲐ მირა`, which the name reducer lowercases to the same token.
    let georgian = |rival: Option<&str>| {
        let mut f = Fixture::new();
        let person = f.add("ანა ბერი", "person", NAME_DATE, 0.5, 0.99, "professional");
        let org = f.add("Cobalt Quay", "organization", NAME_DATE, 0.2, 0.7, "professional");
        f.store.write(|tx| connected_fixture_edge(tx.sql(), "z-works", &person, "works_in", &org)).unwrap();
        if let Some(rival) = rival {
            f.add(rival, "person", NAME_DATE, 0.5, 0.9, "professional");
        }
        crate::name_index::build_now(&f.store);
        let early = early_rows(&f, &early_request("Who is ანა?", Some("professional"))).0;
        let full = f.recall("Who is ანა?", 6, true, Some("professional"));
        (early.is_some(), !identity_rows(&full).is_empty())
    };
    assert_eq!(georgian(None), (true, true));
    for rival in ["მირა ᲐᲜᲐ", "ᲐᲜᲐ მირა", "ანა ნოდია"] {
        assert_eq!(georgian(Some(rival)), (false, false), "{rival}");
    }
    // NFC and decomposed spellings of one accented name collide with each other and with the
    // plain letter.
    let accented = |rival: Option<&str>| {
        let mut f = Fixture::new();
        let person = f.add("\u{c9}la Voss", "person", NAME_DATE, 0.5, 0.99, "professional");
        let org = f.add("Cobalt Quay", "organization", NAME_DATE, 0.2, 0.7, "professional");
        f.store.write(|tx| connected_fixture_edge(tx.sql(), "z-works", &person, "works_in", &org)).unwrap();
        if let Some(rival) = rival {
            f.add(rival, "person", NAME_DATE, 0.5, 0.9, "professional");
        }
        crate::name_index::build_now(&f.store);
        early_rows(&f, &early_request("Who is \u{c9}la?", Some("professional"))).0.is_some()
    };
    assert!(accented(None));
    for rival in ["E\u{301}la Quinn", "Ela Hart", "Mira \u{c9}LA", "Mira E\u{301}la"] {
        assert!(!accented(Some(rival)), "{rival:?}");
    }
}

#[test]
fn a_posting_list_too_wide_to_read_is_no_evidence() {
    let mut f = Fixture::new();
    for n in 0..300 {
        f.add(&format!("Zed Person{n}"), "person", NAME_DATE, 0.5, 0.9, "professional");
    }
    f.add("Other Name", "person", NAME_DATE, 0.5, 0.9, "professional");
    crate::name_index::build_now(&f.store);
    let far = Instant::now() + std::time::Duration::from_secs(30);
    let rows = |token: &str| f.store.read(|tx| crate::name_index::token_rows(tx.sql(), token, far)).unwrap();
    assert_eq!(rows("zed"), None);
    assert_eq!(rows("other").map(|found| found.len()), Some(1));
    assert_eq!(rows("absent"), Some(Vec::new()));
    assert!(early_rows(&f, &early_request("Who is Zed?", Some("professional"))).0.is_none());
    assert!(identity_rows(&f.recall("Who is Zed?", 6, true, Some("professional"))).is_empty());
}

#[test]
fn the_full_probe_stops_at_its_own_bound_and_keeps_every_other_row() {
    use crate::anchors::{FIRST_NAME_PROBES as PROBES, FIRST_NAME_STALL as STALL};
    let probes = || PROBES.with(|probes| probes.replace(0));
    // Notes the ranking does not retrieve: the identity row is the only thing the ask answers with.
    let a = arlen_notes(0.0);
    probes();
    let normal = a.f.recall("Who is Arlen?", 6, true, None);
    assert_eq!((probes(), identity_rows(&normal).len()), (1, 1), "{normal:?}");
    // The probe overruns its 200 ms bound: the request still succeeds on the partial route, the
    // rows the ranking path found stay, and the identity row is simply not offered.
    STALL.with(|stall| stall.set(std::time::Duration::from_millis(450)));
    let started = Instant::now();
    let stalled = a.f.recall("Who is Arlen?", 6, true, None);
    STALL.with(|stall| stall.set(std::time::Duration::ZERO));
    assert_eq!(probes(), 1);
    assert!(started.elapsed() < std::time::Duration::from_secs(4), "{:?}", started.elapsed());
    assert!(identity_rows(&stalled).is_empty(), "{stalled:?}");
    assert!(stalled.iter().all(|row| normal.iter().any(|n| n["id"] == row["id"])), "{stalled:?}");
    // Notes the ranking retrieves: nothing it found is dropped by the fallback.
    let a = arlen();
    let normal = a.f.recall("Who is Arlen?", 6, true, None);
    STALL.with(|stall| stall.set(std::time::Duration::from_millis(450)));
    let stalled = a.f.recall("Who is Arlen?", 6, true, None);
    STALL.with(|stall| stall.set(std::time::Duration::ZERO));
    let kept = |rows: &[Value]| rows.iter().filter(|r| r["category"] != "entity_context").map(|r| r["id"].clone()).collect::<Vec<_>>();
    assert!(!kept(&normal).is_empty() && kept(&stalled) == kept(&normal), "{stalled:?} vs {normal:?}");
    // No room, no probe: a result that cannot take a context never reads the name index.
    probes();
    assert!(a.f.recall("Who is Arlen?", 0, true, None).is_empty());
    assert_eq!(probes(), 0);
    assert!(early_rows(&a.f, &RecallRequest { limit: 0, ..early_request("Who is Arlen?", None) }).0.is_none());
    assert_eq!(probes(), 0);
}

// 16,000 ordinary records carry the word and none is an entity: the probe never reads them (the
// parent's full-text probe over entity-typed hits spent ~592k VM steps on this shape for no
// eligible hit). A step budget, not a clock: every ask kind stays under it, and the words that
// ordinary records do carry are declined by the capped posting read, not by a scan.
#[test]
fn the_probe_does_not_scale_with_ordinary_records_that_carry_the_word() {
    let (f, person) = rory(0);
    f.store
        .write(|tx| {
            let db = tx.sql();
            let mut insert = db.prepare(
                "INSERT INTO node_versions SELECT ?1,1,commit_id,'knowledge',?2,'active',NULL,NULL,NULL,0,'[\"professional\"]' FROM node_versions WHERE id=?3 AND version=1",
            )?;
            for n in 0..16_000 {
                insert.execute(params![format!("bulk-{n:05}"), format!("Rory mentioned harbor survey number {n}"), person])?;
            }
            Ok(())
        })
        .unwrap();
    // The index catches up with the 16,000 new rows once, on its first read (as it does for any
    // lookup); the probe itself is what the step budget measures.
    f.store.read(|tx| crate::anchors::first_name_identity(tx.sql(), "Who is Rory?", None, Instant::now() + std::time::Duration::from_secs(30))).unwrap();
    let steps = |prompt: &str| {
        f.store
            .read(|tx| {
                let db = tx.sql();
                let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let counted = calls.clone();
                db.progress_handler(1000, Some(move || {
                    counted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    false
                }));
                let found = crate::anchors::first_name_identity(db, prompt, Some("professional"), Instant::now() + std::time::Duration::from_secs(30));
                db.progress_handler(0, None::<fn() -> bool>);
                Ok((found?.is_some(), calls.load(std::sync::atomic::Ordering::Relaxed) * 1000))
            })
            .unwrap()
    };
    let (hit, explicit) = steps("Who is Rory?");
    assert!(hit && explicit < 60_000, "explicit ask: hit {hit}, {explicit} VM steps");
    let (hit, bare) = steps("Rory");
    assert!(!hit && bare < 60_000, "bare ask on a common word: hit {hit}, {bare} VM steps");
}

// The collision key drops combining marks before it splits a name: a mark with no precomposed
// letter is not a word character, so splitting first cut `Ива\u{301}н` into `ива` and `н` and the
// rival was never seen. Case-fold pairs (`ß`/`ss`, final `ς`/`σ`, `ẞ`) collide as well.
#[test]
fn a_rival_spelled_with_a_non_composing_mark_or_a_fold_pair_blocks_the_first_name_match() {
    let hit = |person: &str, word: &str, rival: Option<&str>| {
        let mut f = Fixture::new();
        let id = f.add(person, "person", NAME_DATE, 0.5, 0.99, "professional");
        let org = f.add("Cobalt Quay", "organization", NAME_DATE, 0.2, 0.7, "professional");
        f.store.write(|tx| connected_fixture_edge(tx.sql(), "z-works", &id, "works_in", &org)).unwrap();
        if let Some(rival) = rival {
            f.add(rival, "person", NAME_DATE, 0.5, 0.9, "professional");
        }
        crate::name_index::build_now(&f.store);
        let ask = format!("Who is {word}?");
        let early = early_rows(&f, &early_request(&ask, Some("professional"))).0.is_some();
        let full = !identity_rows(&f.recall(&ask, 6, true, Some("professional"))).is_empty();
        assert_eq!(early, full, "{person:?} {word:?} {rival:?}");
        early
    };
    // Without a rival each is a hit, so the declines below are the rival's doing.
    for (person, word) in [
        ("\u{418}\u{432}\u{430}\u{43d} \u{421}\u{438}\u{434}\u{43e}\u{440}\u{43e}\u{432}", "\u{418}\u{432}\u{430}\u{43d}"),
        ("Stra\u{df}e Hart", "Stra\u{df}e"),
        ("Strasse Hart", "Strasse"),
        ("\u{39f}\u{3b4}\u{3c5}\u{3c3}\u{3c3}\u{3b5}\u{3c5}\u{3c2} Hart", "\u{39f}\u{3b4}\u{3c5}\u{3c3}\u{3c3}\u{3b5}\u{3c5}\u{3c2}"),
    ] {
        assert!(hit(person, word, None), "{person:?}");
    }
    // Cyrillic `Ива\u{301}н`: the acute has no precomposed form, so it is a lone combining mark.
    let ivan = ("\u{418}\u{432}\u{430}\u{43d} \u{421}\u{438}\u{434}\u{43e}\u{440}\u{43e}\u{432}", "\u{418}\u{432}\u{430}\u{43d}");
    for rival in ["\u{418}\u{432}\u{430}\u{301}\u{43d} \u{41a}\u{43e}\u{437}\u{43b}\u{43e}\u{432}", "\u{41a}\u{43e}\u{437}\u{43b}\u{43e}\u{432} \u{418}\u{432}\u{430}\u{301}\u{43d}", "\u{418}\u{412}\u{410}\u{301}\u{41d} \u{41a}\u{43e}\u{437}\u{43b}\u{43e}\u{432}"] {
        assert!(!hit(ivan.0, ivan.1, Some(rival)), "{rival:?}");
    }
    // The fold pairs.
    for (person, word, rival) in [
        ("Stra\u{df}e Hart", "Stra\u{df}e", "Strasse Vale"),
        ("Strasse Hart", "Strasse", "STRA\u{df}E Vale"),
        ("Strasse Hart", "Strasse", "STRA\u{1e9e}E Vale"),
        ("\u{39f}\u{3b4}\u{3c5}\u{3c3}\u{3c3}\u{3b5}\u{3c5}\u{3c2} Hart", "\u{39f}\u{3b4}\u{3c5}\u{3c3}\u{3c3}\u{3b5}\u{3c5}\u{3c2}", "\u{39f}\u{3b4}\u{3c5}\u{3c3}\u{3c3}\u{3b5}\u{3c5}\u{3c3} Vale"),
    ] {
        assert!(!hit(person, word, Some(rival)), "{rival:?}");
    }
    // Unit level: the same fold on the key itself.
    use memento_domain::unicode::collision_tokens;
    assert_eq!(collision_tokens("\u{418}\u{432}\u{430}\u{301}\u{43d} \u{421}\u{438}\u{434}\u{43e}\u{440}\u{43e}\u{432}"), ["\u{438}\u{432}\u{430}\u{43d}", "\u{441}\u{438}\u{434}\u{43e}\u{440}\u{43e}\u{432}"]);
    assert_eq!(collision_tokens("Arle\u{301}n"), ["arlen"]);
    assert_eq!(collision_tokens("Stra\u{1e9e}e"), collision_tokens("STRASSE"));
}

// `limit=1`: a retained fact keeps the slot (the lead fact is never pushed out), but rows that
// are not retained facts (raw evidence, media, historical rows) are not a lead fact: an explicit
// identity ask whose person has a recorded connection takes the slot ahead of them.
#[test]
fn an_explicit_ask_at_limit_one_beats_decoys_but_never_a_retained_fact() {
    // Notes the ranking retrieves are retained facts: the lead fact keeps the only slot.
    let a = arlen();
    let one = a.f.recall("Who is Arlen?", 1, true, Some("professional"));
    assert_eq!(one.len(), 1);
    assert!(identity_rows(&one).is_empty() && one[0]["category"] != "entity_context", "{one:?}");
    // Notes it does not retrieve: only decoys (raw evidence of the same word) can be present; the
    // supported person wins the single slot for an explicit ask, not for a bare or topic one.
    let a = arlen_notes(0.0);
    // A media reference that matches the ask strongly leads the ranked rows: not a retained fact.
    let decoy = "arlen-photo";
    let text = "Arlen harbor photo attachment";
    let source = a.f.store.capture(serde_json::from_value(json!({
        "source":"synthetic:media","event_id":decoy,"conversation_id":decoy,"kind":"user","text":text,
        "occurred_at":NAME_DATE,"metadata":{}
    })).unwrap()).unwrap();
    let context = memento_core::CommandContext { command_id: decoy.into(), actor: "fixture".into(), why: "Exact attachment evidence".into() };
    let (sha, segment) = ("c".repeat(64), format!("{decoy}-segment"));
    a.f.store.command(&context, &json!({"op":"fixture_media"}), |tx, commit| {
        tx.touch_target(decoy)?;
        tx.sql().execute("INSERT INTO node_versions(id,version,commit_id,type,text,state,pinned,scope) VALUES(?,1,?,'media',?,'active',0,'[\"professional\"]')", params![decoy, commit, text])?;
        tx.sql().execute("INSERT INTO media_files VALUES(?,?,'synthetic.png','image',?)", params![decoy, sha, commit])?;
        tx.sql().execute("INSERT INTO graph_evidence VALUES(?,1,?,0,?,?)", params![decoy, source.id, text.chars().count() as i64, text])?;
        tx.sql().execute("INSERT INTO segments(id,node_id,modality,text,artifact_sha256) VALUES(?,?,'image','',?)", params![segment, decoy, sha])?;
        Ok(json!({"id":decoy}))
    }).unwrap();
    hot_vector(&a.f, &segment, VectorKind::Segment, 0.95, 903);
    let ranked = a.f.recall("Who is Arlen?", 6, true, Some("professional"));
    assert!(ranked.iter().any(|r| r["id"] == decoy && r["category"] == "media_reference"), "the decoy must rank: {ranked:?}");
    for scope in [None, Some("professional")] {
        let one = a.f.recall("Who is Arlen?", 1, true, scope);
        assert_eq!(one.len(), 1, "{one:?}");
        assert_eq!((one[0]["id"].as_str(), one[0]["category"].as_str()), (Some(a.person.as_str()), Some("entity_context")), "{one:?}");
        assert!(one[0]["text"].as_str().unwrap().starts_with(LABEL), "{one:?}");
    }
}

// A bare word or topic frame is never offered eagerly: its early request reaches neither the
// database nor the name index, and a full request with no free slot for it does not either.
#[test]
fn a_bare_or_topic_ask_does_no_first_name_work_early_or_without_a_free_slot() {
    use crate::anchors::FIRST_NAME_PROBES as PROBES;
    let probes = || PROBES.with(|probes| probes.replace(0));
    let bare = ["Rory", "rory?", "Tell me about Rory.", "What do you know about Rory?", "Do you know Rory"];
    let (mut f, _person) = rory(3);
    probes();
    for prompt in bare {
        assert!(early_rows(&f, &early_request(prompt, Some("professional"))).0.is_none(), "{prompt}");
        assert_eq!(probes(), 0, "early {prompt}");
    }
    // The explicit frame is the only early probe.
    assert!(early_rows(&f, &early_request("Who is Rory?", Some("professional"))).0.is_some());
    assert_eq!(probes(), 1);
    // With room, the full request probes (the control; what the probe answers is judged under its
    // 200 ms bound by `a_bare_or_topic_ask_needs_a_word_few_records_carry`, not by a loaded run).
    for prompt in bare {
        f.recall(prompt, 6, true, Some("professional"));
        assert_eq!(probes(), 1, "full {prompt}");
    }
    // Full budget: a retained fact fills the only slot. A bare or topic ask has nothing to fill and
    // never probes; an explicit identity ask still decides for itself (the lead fact keeps the slot).
    let fact = f.add("Rory pitched the harbor survey plan", "knowledge", NAME_DATE, 0.9, 0.95, "professional");
    for prompt in bare {
        let one = f.recall(prompt, 1, true, Some("professional"));
        assert_eq!(probes(), 0, "full budget {prompt}");
        assert_eq!(one.iter().map(|r| r["id"].as_str()).collect::<Vec<_>>(), [Some(fact.as_str())], "{prompt}: {one:?}");
    }
    let one = f.recall("Who is Rory?", 1, true, Some("professional"));
    assert_eq!(probes(), 1);
    assert_eq!(one.iter().map(|r| r["id"].as_str()).collect::<Vec<_>>(), [Some(fact.as_str())], "{one:?}");
}
