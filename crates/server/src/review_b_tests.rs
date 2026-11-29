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
    for automatic in [true, false] {
        let rows = f.recall("May Studio", 6, automatic, Some("personal"));
        let ids = rows.iter().map(|r| r["id"].as_str().unwrap().to_owned()).collect::<Vec<_>>();
        let unique = ids.iter().collect::<HashSet<_>>();
        assert_eq!(unique.len(), ids.len(), "automatic={automatic}: duplicate ids {ids:?}");
        assert_eq!(ids.iter().filter(|id| **id == may).count(), 1, "automatic={automatic}: {ids:?}");
        let contexts = rows.iter().filter(|r| r["category"] == "entity_context").count();
        assert_eq!(contexts, 1, "automatic={automatic}: the second entity slot stays free: {rows:?}");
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
