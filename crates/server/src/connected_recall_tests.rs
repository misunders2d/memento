fn connected_fixture_edge(
    db: &rusqlite::Connection,
    edge: &str,
    from: &str,
    rel: &str,
    to: &str,
) -> Result<()> {
    db.execute(
        "INSERT INTO edge_versions SELECT ?1,1,commit_id,?2,?3,?4,'active'
         FROM node_versions WHERE id=?2 AND version=1",
        params![edge, from, rel, to],
    )?;
    Ok(())
}

fn connected_fixture_mentions(f: &mut Fixture, date: &str, anchor: &str, count: usize) {
    for n in 0..count {
        let record = f.add(
            &format!("Routine synthetic meeting note {n}"),
            "knowledge",
            date,
            0.95,
            0.7,
            "professional",
        );
        f.store
            .write(|tx| {
                connected_fixture_edge(tx.sql(), &format!("a-{n:03}"), &record, "mentions", anchor)
            })
            .unwrap();
    }
}

#[test]
fn automatic_connection_recall_finds_specific_links_for_every_entity_kind() {
    let date = "2026-01-01T00:00:00Z";
    // Both directions and open-ended relation labels. Every useful edge has an ID
    // beyond the former eight-edge shortlist and lower node importance than the notes.
    for (subject, kind, relation, target, target_kind, incoming) in [
        (
            "Arlen Hart",
            "person",
            "works_in",
            "Hawthorn Weave",
            "organization",
            false,
        ),
        (
            "Hawthorn Weave",
            "organization",
            "operates_from",
            "Quartz Depot",
            "place",
            false,
        ),
        (
            "Quartz Launch",
            "project",
            "owned_by",
            "Harbor Studio",
            "organization",
            false,
        ),
        (
            "Quartz Depot",
            "place",
            "maintains_facility_at",
            "Harbor Studio",
            "organization",
            true,
        ),
        (
            "Atlas Sync",
            "tool",
            "implements",
            "Durable Dispatch",
            "concept",
            false,
        ),
        (
            "Durable Dispatch",
            "concept",
            "implements",
            "Atlas Sync",
            "tool",
            true,
        ),
    ] {
        let mut f = Fixture::new();
        let origin = f.add(subject, kind, date, 0.5, 0.99, "professional");
        let neighbor = f.add(target, target_kind, date, 0.2, 0.7, "professional");
        connected_fixture_mentions(&mut f, date, &origin, 12);
        let (from, to) = if incoming {
            (&neighbor, &origin)
        } else {
            (&origin, &neighbor)
        };
        f.store
            .write(|tx| connected_fixture_edge(tx.sql(), "z-specific", from, relation, to))
            .unwrap();

        let prompt = format!("Tell me about {subject}");
        let check = |rows: &[Value]| {
            let anchor = rows
                .iter()
                .find(|row| row["id"] == origin && row["category"] == "entity_context")
                .unwrap_or_else(|| panic!("missing anchor for {subject}"));
            assert_eq!(
                anchor["connections"][0]["id"], neighbor,
                "{subject}: {anchor}"
            );
            assert_eq!(anchor["connections"][0]["relation"], relation);
            assert_eq!(
                anchor["connections"][0]["direction"],
                if incoming { "in" } else { "out" }
            );
        };
        check(&f.recall(&prompt, 6, true, Some("professional")));
        crate::name_index::build_now(&f.store);
        let (early, _) = early_rows(&f, &early_request(&prompt, Some("professional")));
        check(&early.unwrap());

        // Preserve the explicit traversal contract.
        f.store
            .read(|tx| {
                let related = records::related(tx.sql(), &origin, 1, Some("professional"))?;
                assert!(related.iter().all(|row| row["id"] != neighbor));
                Ok(())
            })
            .unwrap();
    }
}

#[test]
fn automatic_connection_recall_prefers_query_relevant_facts_and_hides_ineligible_links() {
    let date = "2026-01-01T00:00:00Z";
    let mut f = Fixture::new();
    let project = f.add("Quartz Launch", "project", date, 0.5, 0.99, "professional");
    let owner = f.add(
        "Harbor Studio",
        "organization",
        date,
        0.9,
        0.7,
        "professional",
    );
    let fact = f.add(
        "Quartz Launch drops the plastic packaging sleeve",
        "decision",
        date,
        0.1,
        0.6,
        "professional",
    );
    let hidden = f.add(
        "Packaging sleeve supplier private",
        "organization",
        date,
        1.,
        0.7,
        "personal",
    );
    let forgotten = f.add(
        "Packaging sleeve contractor forgotten",
        "organization",
        date,
        1.,
        0.7,
        "professional",
    );
    connected_fixture_mentions(&mut f, date, &project, 12);
    f.store.write(|tx| {
        let db = tx.sql();
        connected_fixture_edge(db, "z-owner", &project, "owned_by", &owner)?;
        connected_fixture_edge(db, "z-fact", &fact, "mentions", &project)?;
        connected_fixture_edge(db, "z-duplicate", &project, "related_to", &fact)?;
        connected_fixture_edge(db, "z-self", &project, "related_to", &project)?;
        connected_fixture_edge(db, "z-private", &project, "depends_on", &hidden)?;
        connected_fixture_edge(db, "z-forgotten", &project, "depends_on", &forgotten)?;
        db.execute(
            "INSERT INTO forgotten_targets SELECT id,commit_id,'node' FROM node_versions WHERE id=?1",
            [&forgotten],
        )?;
        Ok(())
    }).unwrap();

    let prompt = "What did Quartz Launch decide about the packaging sleeve?";
    let rows = f.recall(prompt, 6, true, Some("professional"));
    let anchor = rows
        .iter()
        .find(|row| row["id"] == project && row["category"] == "entity_context")
        .unwrap();
    let links = anchor["connections"].as_array().unwrap();
    assert_eq!(links[0]["id"], fact);
    assert_eq!(links.iter().filter(|row| row["id"] == fact).count(), 1);
    assert!(
        links
            .iter()
            .all(|row| row["id"] != hidden && row["id"] != forgotten && row["id"] != project)
    );
    assert!(links.len() <= 5);
}

#[test]
fn automatic_connection_recall_grounds_alias_and_role_on_current_edges() {
    let date = "2026-01-01T00:00:00Z";
    let mut f = Fixture::new();
    let person = f.add("Arlen Hart", "person", date, 0.5, 0.99, "professional");
    let company = f.add(
        "Hawthorn Weave",
        "organization",
        date,
        0.2,
        0.7,
        "professional",
    );
    let role = f.add(
        "Arlen Hart leads operations at Hawthorn Weave",
        "knowledge",
        date,
        0.2,
        0.65,
        "professional",
    );
    let stale = f.add("Former Acme", "organization", date, 1., 0.7, "professional");
    connected_fixture_mentions(&mut f, date, &person, 40);
    f.store
        .write(|tx| {
            let db = tx.sql();
            db.execute(
                "INSERT INTO entity_merges SELECT 'reviewed-source',id,commit_id FROM node_versions
             WHERE id=?1 AND version=1",
                [&person],
            )?;
            db.execute(
                "INSERT INTO alias_fts VALUES('reviewed-source','Aidan Holt')",
                [],
            )?;
            connected_fixture_edge(db, "z-current", &person, "works_at", &company)?;
            connected_fixture_edge(db, "z-former", &person, "works_at", &stale)?;
            db.execute(
                "INSERT INTO edge_versions SELECT id,2,commit_id,src,rel,dst,'forgotten'
             FROM edge_versions WHERE id='z-former'",
                [],
            )?;
            connected_fixture_edge(db, "z-role", &role, "mentions", &person)?;
            Ok(())
        })
        .unwrap();
    let prompt = "Who is Aidan Holt?";
    let full = f.recall(prompt, 6, true, Some("professional"));
    crate::name_index::build_now(&f.store);
    let (early, _) = early_rows(&f, &early_request(prompt, Some("professional")));
    let early = early.unwrap();
    let links = |rows: &[Value]| {
        rows.iter()
            .find(|row| row["id"] == person && row["category"] == "entity_context")
            .unwrap()["connections"]
            .clone()
    };
    let links_full = links(&full);
    assert_eq!(links_full, links(&early));
    assert_eq!(links_full[0]["id"], company);
    assert_eq!(links_full[1]["id"], role);
    assert!(
        links_full
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["id"] != stale)
    );
}

#[test]
fn automatic_connection_recall_keeps_the_matching_end_of_a_long_fact() {
    let date = "2026-01-01T00:00:00Z";
    let mut f = Fixture::new();
    let tool = f.add("Étoile Sync", "tool", date, 0.5, 0.99, "professional");
    let fact = f.add(
        "Étoile Sync comes with a standard installation and can be configured separately. La synchronisation utilise le protocole CalDAV.",
        "knowledge", date, 0.5, 0.65, "professional",
    );
    f.store
        .write(|tx| connected_fixture_edge(tx.sql(), "guide", &fact, "mentions", &tool))
        .unwrap();
    let rows = f.recall(
        "Quel protocole utilise Étoile Sync?",
        6,
        true,
        Some("professional"),
    );
    let anchor = rows
        .iter()
        .find(|row| row["id"] == tool && row["category"] == "entity_context")
        .unwrap();
    assert_eq!(anchor["connections"][0]["relation_id"], "guide");
    assert!(
        anchor["text"]
            .as_str()
            .unwrap()
            .contains("protocole CalDAV")
    );
}

#[test]
fn automatic_connection_recall_can_attach_relevant_media() {
    let mut f = Fixture::new();
    let project = f.add(
        "Quartz Launch",
        "project",
        "2026-01-01T00:00:00Z",
        0.5,
        0.99,
        "personal",
    );
    let studio = f.add(
        "Harbor Studio",
        "organization",
        "2026-01-01T00:00:00Z",
        0.5,
        0.7,
        "personal",
    );
    let media = ranking_media_point(&f, "image", 0.7);
    f.store
        .write(|tx| {
            connected_fixture_edge(tx.sql(), "project-owner", &project, "owned_by", &studio)?;
            connected_fixture_edge(tx.sql(), "project-image", &project, "mentions", &media)?;
            Ok(())
        })
        .unwrap();
    for (query, first) in [
        ("Tell me about Quartz Launch", &studio),
        ("Which attachment is linked to Quartz Launch?", &media),
    ] {
        let rows = f.recall(query, 6, true, Some("personal"));
        let context = rows
            .iter()
            .find(|row| row["id"] == project && row["category"] == "entity_context")
            .unwrap();
        assert_eq!(context["connections"][0]["id"], first.as_str());
        assert!(
            context["connections"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["id"] == media)
        );
    }
}
