// Debate 2 review B fixtures (invented names only).

// F1: a one-word exact name that is common in the store ("May") is held back on automatic
// recall; its reviewed alias "May Studio" carries the rare term "Studio", so the partial
// lookup places the same canonical entity. The held-back exact row must not be added again:
// one row per id, the second entity slot stays free, one citation for the merged target.
#[test]
fn rb_f1_deferred_common_name_never_duplicates_a_partial_placement() {
    let mut f = Fixture::new();
    let may = f.add("May", "organization", "2020-01-01T00:00:00Z", 0.5, 0.9, "personal");
    gf_merge(&f, "rb-may-studio", &may, Some("May Studio"));
    for i in 0..20 {
        f.add(&format!("Rain may arrive late on route {i}"), "knowledge", "2020-01-01T00:00:00Z", 0.5, 0.05, "personal");
    }
    // "May Studio" names the alias (exact priority kept, F3); "Studio May" does not, so "May"
    // is held back and the partial lookup places it through the alias's rare "Studio".
    for (query, automatic) in [("May Studio", true), ("May Studio", false), ("Studio May", true), ("Studio May", false)] {
        let rows = f.recall(query, 6, automatic, Some("personal"));
        let ids = rows.iter().map(|r| r["id"].as_str().unwrap().to_owned()).collect::<Vec<_>>();
        let unique = ids.iter().collect::<HashSet<_>>();
        assert_eq!(unique.len(), ids.len(), "{query} automatic={automatic}: duplicate ids {ids:?}");
        assert_eq!(ids.iter().filter(|id| **id == may).count(), 1, "{query} automatic={automatic}: {ids:?}");
        let contexts = rows.iter().filter(|r| r["category"] == "entity_context").count();
        assert_eq!(contexts, 1, "{query} automatic={automatic}: the second entity slot stays free: {rows:?}");
        if query == "Studio May" && automatic {
            let placed = rows.iter().find(|r| r["id"] == may).unwrap();
            assert_eq!(placed["match"], "partial_entity_name", "the F1 guard path is exercised: {rows:?}");
        }
    }
}

// F4: item 4a's possessive rule is automatic-only. A retained fact connected to "Ines's
// husband" keeps that recorded connection on explicit recall of "what's my son's bike
// repair?" (main's tokens: the lone "s" overlaps), and drops it on automatic recall.
#[test]
fn rb_f4_possessive_rule_changes_automatic_recall_only() {
    let mut f = Fixture::new();
    let fact = f.add("The bike repair is booked for Friday", "knowledge", "2020-01-01T00:00:00Z", 0.5, 0.9, "personal");
    let husband = f.add("Ines's husband", "person", "2020-01-01T00:00:00Z", 0.5, 0.1, "personal");
    f.connect(&fact, &husband);
    let query = "what's my son's bike repair?";
    let explicit = f.recall(query, 6, false, Some("personal"));
    assert!(explicit.iter().any(|r| r["id"] == fact), "{explicit:?}");
    assert!(explicit.iter().any(|r| r["id"] == husband), "explicit keeps main's connection: {explicit:?}");
    let automatic = f.recall(query, 6, true, Some("personal"));
    assert!(automatic.iter().any(|r| r["id"] == fact), "{automatic:?}");
    assert!(automatic.iter().all(|r| r["id"] != husband), "automatic drops the possessive-only overlap: {automatic:?}");
}

// F3: a genuine one-word name keeps main's exact priority under slot and byte pressure (six
// long retained facts would otherwise fill the automatic offer before a held-back name).
fn rb_pressure(f: &mut Fixture) {
    for i in 0..6 {
        f.add(&format!("Pressure note {i}: the quarterly greenhouse ledger lists every seed tray, watering slot, supplier invoice, delivery window and storage shelf for the north and south beds, with the handover checklist for the evening shift and the weekend rota"), "knowledge", "2020-01-01T00:00:00Z", 0.5, 0.95, "personal");
    }
}
fn rb_first_entity(rows: &[Value]) -> Option<&str> {
    rows.iter().find(|r| r["category"] == "entity_context").and_then(|r| r["id"].as_str())
}
#[test]
fn rb_f3_genuine_names_keep_exact_priority_under_pressure() {
    // (entity text, type, incidental fact template, linked?, prompt, keeps exact priority)
    let cases = [
        ("Rosé", "organization", "Rose bushes need water on row {i}", false, "Who runs Rosé?", true),
        ("May", "organization", "Rain may arrive late on route {i}", false, "When does May Studio open?", true),
        ("Will", "person", "The crew will repaint shed {i}", false, "What does Will think?", true),
        ("Kiln", "concept", "Kiln batch {i} was fired overnight", true, "How is the Kiln doing?", true),
        // Control: incidental uses of a common word still hold the concept back (item 4b).
        ("Recall", "concept", "Recall the gate code for shed {i}", false, "How does Recall rank?", false),
    ];
    for (name, kind, template, linked, prompt, keeps) in cases {
        let mut f = Fixture::new();
        let entity = f.add(name, kind, "2020-01-01T00:00:00Z", 0.5, 0.3, "personal");
        if name == "May" {
            gf_merge(&f, "rb-may-studio-3", &entity, Some("May Studio"));
        }
        for i in 0..20 {
            let fact = f.add(&template.replace("{i}", &i.to_string()), "knowledge", "2020-01-01T00:00:00Z", 0.5, 0.05, "personal");
            if linked {
                f.connect(&fact, &entity);
            }
        }
        rb_pressure(&mut f);
        let rows = f.recall(prompt, 6, true, Some("personal"));
        let first = rows.first().and_then(|r| r["id"].as_str());
        if keeps {
            assert_eq!(first, Some(entity.as_str()), "{name}: exact priority kept: {rows:?}");
            assert_eq!(rb_first_entity(&rows), Some(entity.as_str()));
        } else {
            assert_ne!(first, Some(entity.as_str()), "{name}: common word held back: {rows:?}");
        }
        // Explicit recall is main's order in every case.
        let rows = f.recall(prompt, 6, false, Some("personal"));
        assert_eq!(rows.first().and_then(|r| r["id"].as_str()), Some(entity.as_str()), "{name} explicit: {rows:?}");
    }
}
// F3: unrelated growth only raises the population threshold max(16, active/100), so it can
// return a held-back name to main's order but never hold back a name main ordered first.
#[test]
fn rb_f3_unrelated_growth_only_returns_names_to_main_order() {
    let mut f = Fixture::new();
    f.add("Recall", "concept", "2020-01-01T00:00:00Z", 0.5, 0.3, "personal");
    gf_commit(&f);
    let raw = |f: &Fixture, id: String, text: String| {
        gf_node(f, &id, "knowledge", &text, "active", None, "personal");
        f.store.write(|tx| {
            tx.sql().execute("INSERT INTO node_fts(id,version,text) VALUES(?,1,?)", params![id, text])?;
            Ok(())
        }).unwrap();
    };
    for i in 0..17 {
        raw(&f, format!("rb-inc-{i}"), format!("recall the code for door {i}"));
    }
    let held = |f: &Fixture| f.store.read(|tx| Ok(crate::anchors::legacy(tx.sql(), "Recall", 6, None, true)?.common.len())).unwrap();
    assert_eq!(held(&f), 1, "17 incidental uses > 16 at a small population");
    for i in 0..1800 {
        raw(&f, format!("rb-fill-{i}"), format!("unrelated filler line {i}"));
    }
    assert_eq!(held(&f), 0, "threshold 18 at ~1,820 nodes: 17 incidental uses no longer hold it back");
}
// B3: the incidental-use count reads one fixed window for every threshold, so unrelated
// growth can never newly hold back a name. Scan order: 17 exact "Rosé", 55 folded "Rose",
// then 2 more exact "Rosé" (19 exact). A window scaled by the threshold (4 x (t+1)) read 17
// at ~1,700 nodes and 19 after 100 more unrelated rows, newly holding the name back.
#[test]
fn rb_b3_unrelated_growth_never_newly_holds_back_a_name() {
    let mut f = Fixture::new();
    f.add("Rosé", "organization", "2020-01-01T00:00:00Z", 0.5, 0.3, "personal");
    gf_commit(&f);
    let node = |f: &Fixture, id: String, text: String| gf_node(f, &id, "knowledge", &text, "active", None, "personal");
    for i in 0..17 {
        node(&f, format!("rb3-exact-{i}"), format!("Rosé tasting notes {i}"));
    }
    for i in 0..55 {
        node(&f, format!("rb3-fold-{i}"), format!("Rose bushes need water on row {i}"));
    }
    for i in 0..2 {
        node(&f, format!("rb3-late-{i}"), format!("Rosé shipment {i}"));
    }
    let held = |f: &Fixture| f.store.read(|tx| Ok(crate::anchors::legacy(tx.sql(), "Rosé", 6, None, true)?.common.len())).unwrap();
    let mut filler = 0;
    let mut grow = |f: &Fixture, to: usize| {
        while filler < to {
            node(f, format!("rb3-fill-{filler}"), format!("unrelated filler line {filler}"));
            filler += 1;
        }
    };
    let mut seen = Vec::new();
    for to in [1_600, 1_700, 1_800, 2_100] {
        grow(&f, to);
        seen.push(held(&f));
    }
    assert!(seen.windows(2).all(|w| w[1] <= w[0]), "growth never newly holds back the name: {seen:?}");
    assert_eq!(seen.last(), Some(&0), "19 exact uses stay below threshold 21 at ~2,180 nodes: {seen:?}");
}

// B3: a long prompt names the reviewed alias "Studio Fern" past the first 64 distinct
// tokens the exact lookup probes. The alias view is then incomplete, so "May" keeps main's
// exact priority; the short control without the alias still holds the common word back.
#[test]
fn rb_b3_incomplete_alias_view_keeps_exact_priority() {
    let mut f = Fixture::new();
    let may = f.add("May", "organization", "2020-01-01T00:00:00Z", 0.5, 0.3, "personal");
    gf_merge(&f, "rb3-may-fern", &may, Some("Studio Fern"));
    for i in 0..20 {
        f.add(&format!("Rain may arrive late on route {i}"), "knowledge", "2020-01-01T00:00:00Z", 0.5, 0.05, "personal");
    }
    let filler = (0..70).map(|i| format!("word{i}")).collect::<Vec<_>>().join(" ");
    let long = format!("May {filler} Studio Fern");
    let held = |q: &str| f.store.read(|tx| Ok(crate::anchors::legacy(tx.sql(), q, 6, None, true)?.common.len())).unwrap();
    assert_eq!(held("When does May open?"), 1, "control: common word held back");
    assert_eq!(held(&long), 0, "alias past the probed tokens: exact priority kept");
}

// The cached one-word verdict always equals a fresh read: each kind of row the verdict reads
// ends the cached state when it changes, in both directions.
#[test]
fn common_word_cache_follows_every_change_the_verdict_reads() {
    let mut f = Fixture::new();
    let lantern = f.add("Lantern", "organization", "2020-01-01T00:00:00Z", 0.5, 0.1, "personal");
    let mut facts = Vec::new();
    let verdict = |f: &Fixture, label: &str| {
        let (first, second, fresh) = f.store.read(|tx| anchors::common_word_verdicts(tx.sql(), &lantern, "lantern", Some("personal"))).unwrap();
        assert_eq!((first, second), (fresh, fresh), "{label}");
        fresh
    };
    for i in 0..17 {
        assert!(!verdict(&f, "rare"), "{i}");
        facts.push(f.add(&format!("The lantern on shelf {i} needs oil"), "knowledge", "2020-01-01T00:00:00Z", 0.5, 0.05, "personal"));
    }
    assert!(verdict(&f, "seventeen mentions"));
    // A fact linked to the entity is not an incidental mention.
    f.connect(&facts[0], &lantern);
    assert!(!verdict(&f, "linked"));
    f.add("Another lantern hangs outside", "knowledge", "2020-01-01T00:00:00Z", 0.5, 0.05, "personal");
    assert!(verdict(&f, "one more mention"));
    f.store.write(|tx| {
        let commit: String = tx.sql().query_row("SELECT id FROM graph_commits LIMIT 1", [], |r| r.get(0))?;
        tx.sql().execute("INSERT INTO forgotten_targets VALUES(?,?,'node')", params![facts[1], commit])?;
        Ok(())
    }).unwrap();
    assert!(!verdict(&f, "forgotten"));
    f.add("A paper lantern floats by", "knowledge", "2020-01-01T00:00:00Z", 0.5, 0.05, "personal");
    assert!(verdict(&f, "before the capture"));
    // Hidden once it is a capture without a live source.
    f.store.write(|tx| {
        tx.sql().execute("INSERT INTO captured_media VALUES('sha','image','x.png','waiting',NULL,NULL,NULL)", [])?;
        Ok(())
    }).unwrap();
    assert!(verdict(&f, "unlinked capture"));
    f.store.write(|tx| {
        tx.sql().execute("UPDATE captured_media SET node_id=?,state='indexed'", [&facts[2]])?;
        Ok(())
    }).unwrap();
    assert!(!verdict(&f, "linked capture"));
}

// Keyword rows read ahead of the cut, while the query is encoded, change nothing: the same
// rows come back, and what was forgotten or replaced in between is dropped by the live reads.
#[test]
fn keywords_read_ahead_match_the_cut_and_never_deliver_a_row_changed_since() {
    let mut f = Fixture::new();
    f.add("Orla Venn", "person", "2020-01-01T00:00:00Z", 0.5, 0.1, "personal");
    let ids: Vec<String> = (0..12)
        .map(|i| f.add(&format!("The kiln rota changes on day {i}"), "knowledge", "2020-01-01T00:00:00Z", 0.5, 0.3 + 0.05 * i as f32, "personal"))
        .collect();
    gf_rebuild(&f, true);
    let score = |documents: &[&str], _: Instant| Ok(vec![1.; documents.len()]);
    let run = |request: &RecallRequest, keywords: Option<KeywordRows>| {
        let timings = RecallTimings::default();
        let mut rows = Retrieval::passes_with(&f.projection, request, &fp_vector(), Ahead { keywords: keywords.into(), ..Default::default() }, Instant::now() + 5 * SECOND, &score, &timings).unwrap();
        // Follows the clock, not the search.
        rows.iter_mut().for_each(|row| row["decay"] = Value::Null);
        rows
    };
    let ahead = |request: &RecallRequest| KeywordRows::ahead(&f.store, request, Instant::now() + 5 * SECOND).unwrap();
    for query in ["Orla Venn asked who changes the kiln rota", "kiln"] {
        let request = fp_automatic(query, 6);
        let rows = ahead(&request);
        assert!(!rows.or_rows.is_empty(), "{query}");
        assert_eq!(run(&request, Some(rows)), run(&request, None), "{query}");
    }
    let request = fp_automatic("Orla Venn asked who changes the kiln rota", 6);
    let before = ahead(&request);
    let shown = run(&request, None);
    let gone = ids.iter().find(|id| shown.iter().any(|r| r["id"] == id.as_str())).unwrap();
    assert!(before.or_rows.iter().any(|(_, id, _)| id == gone));
    f.store.write(|tx| {
        let commit: String = tx.sql().query_row("SELECT id FROM graph_commits LIMIT 1", [], |r| r.get(0))?;
        tx.sql().execute("INSERT INTO forgotten_targets VALUES(?,?,'node')", params![gone, commit])?;
        Ok(())
    }).unwrap();
    let after = run(&request, Some(before));
    assert!(!after.is_empty() && after.iter().all(|r| r["id"] != gone.as_str()), "{after:?}");
    // An expired read ahead leaves the search to the cut.
    assert!(KeywordRows::ahead(&f.store, &request, Instant::now()).is_none());
}
