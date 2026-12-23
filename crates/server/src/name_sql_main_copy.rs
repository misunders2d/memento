//! Debate 2 item 2: the name-SQL functions exactly as on main 901156b (frozen copies), the
//! reference for the byte-identical differential of the reworked queries. Test only.
use super::*;
use rusqlite::Connection;
pub(super) fn connection_name_matches_main(db: &Connection, item: &Value, query: &str) -> Result<bool> {
    let request = tokens(query);
    let overlaps = |name: &str| {
        tokens(name_head(name))
            .iter()
            .any(|token| request.contains(token))
    };
    if overlaps(
        item["name"]
            .as_str()
            .unwrap_or(item["text"].as_str().unwrap_or("")),
    ) {
        return Ok(true);
    }
    // The same reviewed merge lineage as T1; aliases never create or merge identities here.
    let mut aliases = db.prepare("WITH RECURSIVE canonical(source,target,depth) AS (SELECT source,target,0 FROM entity_merges UNION ALL SELECT c.source,m.superseded_by,c.depth+1 FROM canonical c JOIN node_versions m ON m.id=c.target AND m.state IN ('merged','refined') AND m.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=m.id) WHERE m.superseded_by IS NOT NULL AND c.depth<64) SELECT a.text FROM alias_fts a JOIN canonical c ON c.source=a.id WHERE c.target=?")?;
    for alias in aliases.query_map([item["id"].as_str().unwrap()], |row| {
        row.get::<_, String>(0)
    })? {
        if overlaps(&alias?) {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn legacy_main(
    db: &Connection,
    query: &str,
    limit: usize,
    scope: Option<&str>,
    defer_parked: bool,
) -> Result<Legacy> {
    let mut out = Legacy::default();
    let budget = 2.min(limit);
    if budget == 0 {
        return Ok(out);
    }
    let request = tokens(query);
    let found = exact_main(db, &request, scope)?;
    out.found = found.clone();
    let spelled = spellings(found.values());
    let mut ordered = found.into_values().collect::<Vec<_>>();
    ordered.sort_by(anchor_order);
    let mut counted = 0;
    for (i, item) in ordered
        .into_iter()
        .enumerate()
        .take(budget * 2 + usize::from(defer_parked))
    {
        if let Some(anchor) = render(db, &item, scope, &spelled, false, None)? {
            // J11 (the one named exception to main's selection): a held parked anchor is set
            // aside before slots are allocated, so it takes neither a slot nor the archive-
            // admission count from a current offer.
            if defer_parked && anchor["historical"] == true {
                out.parked.get_or_insert(anchor);
                continue;
            }
            // Main renders at most `budget` anchors among its first `budget * 2` rows.
            if i < budget * 2 && out.gate < budget {
                out.gate += 1;
            }
            counted += 1;
            out.anchors.push(anchor);
        }
        if counted == budget {
            break;
        }
    }
    Ok(out)
}

fn exact_main(
    db: &Connection,
    request: &[String],
    scope: Option<&str>,
) -> Result<BTreeMap<String, Value>> {
    let mut found = BTreeMap::new();
    let mut seen = HashSet::new();
    let terms = request
        .iter()
        .filter(|t| seen.insert((*t).clone()))
        .take(64)
        .collect::<Vec<_>>();
    if terms.is_empty() {
        return Ok(found);
    }
    let matched = terms
        .into_iter()
        .map(|s| format!("\"{}\"", s.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" OR ");
    let entity = "(n.type IN ('person','organization','project','concept','place','tool') OR EXISTS(SELECT 1 FROM memory_types t WHERE t.name=n.type AND t.category='entity'))";
    let visible = format!(
        "n.state='active' AND n.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=n.id) AND {entity} AND {} AND (?2 IS NULL OR EXISTS(SELECT 1 FROM json_each(n.scope) WHERE value=?2)) AND NOT EXISTS(SELECT 1 FROM entity_merges m WHERE m.source=n.id) AND NOT EXISTS(SELECT 1 FROM forgotten_targets f WHERE f.target=n.id)",
        visible_sql("n.id")
    );
    let count = "(SELECT count(*) FROM graph_evidence g WHERE g.target=n.id AND g.version=n.version) AS evidence_count";
    let node = format!(
        "SELECT {},{count},?3 AS alias,'durable' AS tier FROM node_versions n WHERE n.id=?1 AND n.version=?2",
        records::NODE_SUMMARY
    );
    let missing = || Error::Unavailable("Entity name row is unavailable");
    for row in rows(
        db,
        &format!(
            "SELECT n.id,n.version,substr(n.text,1,240) AS text FROM node_fts JOIN node_versions n ON n.id=node_fts.id AND n.version=node_fts.version WHERE node_fts MATCH ?1 AND {visible} ORDER BY bm25(node_fts),n.id LIMIT 64"
        ),
        params![matched, scope],
    )? {
        let id = row["id"].as_str().unwrap();
        if contained(row["text"].as_str().unwrap_or(""), request) && !found.contains_key(id) {
            let full = one(
                db,
                &node,
                params![id, row["version"].as_i64(), None::<&str>],
            )?;
            found.insert(id.to_owned(), full.ok_or_else(missing)?);
        }
    }
    let aliases = format!(
        "WITH RECURSIVE canonical(source,target,depth) AS (SELECT source,target,0 FROM entity_merges UNION ALL SELECT c.source,m.superseded_by,c.depth+1 FROM canonical c JOIN node_versions m ON m.id=c.target AND m.state IN ('merged','refined') AND m.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=m.id) WHERE m.superseded_by IS NOT NULL AND c.depth<64) SELECT n.id,n.version,alias_fts.text AS alias FROM alias_fts JOIN canonical a ON a.source=alias_fts.id JOIN node_versions n ON n.id=a.target WHERE alias_fts MATCH ?1 AND {visible} ORDER BY bm25(alias_fts),n.id LIMIT 64"
    );
    for row in rows(db, &aliases, params![matched, scope])? {
        let (id, alias) = (row["id"].as_str().unwrap(), row["alias"].as_str());
        if contained(alias.unwrap_or(""), request) && !found.contains_key(id) {
            let full = one(db, &node, params![id, row["version"].as_i64(), alias])?;
            found.insert(id.to_owned(), full.ok_or_else(missing)?);
        }
    }
    let candidate = "SELECT c.id,c.type,c.text,c.scope,'candidate' AS tier,(SELECT max(julianday(e.occurred_at)) FROM graph_evidence g JOIN episodes e ON e.id=g.episode_id WHERE g.target=c.id AND g.version=1 AND e.occurred_at IS NOT NULL) AS source_at FROM candidates c WHERE c.id=?1";
    for row in rows(
        db,
        &format!(
            "SELECT c.id,c.text FROM candidate_fts JOIN candidates c ON c.id=candidate_fts.id WHERE candidate_fts MATCH ?1 AND c.kind='entity' AND {ACTIVE_CANDIDATE} AND (?2 IS NULL OR EXISTS(SELECT 1 FROM json_each(c.scope) WHERE value=?2)) ORDER BY bm25(candidate_fts),c.id LIMIT 64"
        ),
        params![matched, scope],
    )? {
        let id = row["id"].as_str().unwrap();
        if contained(row["text"].as_str().unwrap_or(""), request) && !found.contains_key(id) {
            let full = one(db, candidate, [id])?;
            found.insert(id.to_owned(), full.ok_or_else(missing)?);
        }
    }
    Ok(found)
}

pub(super) fn partials_main(
    db: &Connection,
    query: &str,
    vector: &[f32; 768],
    scope: Option<&str>,
    floor: f64,
) -> Result<Vec<Partial>> {
    use rusqlite::OptionalExtension;
    let query_tokens = tokens(query);
    let request = query_tokens
        .iter()
        .take(64)
        .cloned()
        .collect::<HashSet<_>>();
    if request.is_empty() {
        return Ok(Vec::new());
    }
    let mut terms = request.iter().map(|s| quoted(s)).collect::<Vec<_>>();
    terms.sort();
    let matched = terms.join(" OR ");
    let active = format!(
        "n.state='active' AND n.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=n.id) AND {} AND NOT EXISTS(SELECT 1 FROM forgotten_targets f WHERE f.target=n.id) AND (?2 IS NULL OR EXISTS(SELECT 1 FROM json_each(n.scope) WHERE value=?2))",
        visible_sql("n.id")
    );
    let entity = "(n.type IN ('person','organization','project','concept','place','tool') OR EXISTS(SELECT 1 FROM memory_types t WHERE t.name=n.type AND t.category='entity'))";
    let eligible = format!(
        "{active} AND {entity} AND NOT EXISTS(SELECT 1 FROM entity_merges m WHERE m.source=n.id)"
    );
    let count = "(SELECT count(*) FROM graph_evidence g WHERE g.target=n.id AND g.version=n.version) AS evidence_count";
    let mut found = BTreeMap::<String, (Value, HashSet<String>, bool)>::new();
    let mut collect = |row: Value, name: &str| {
        let name = tokens(name_head(name));
        if name.len() < 2 {
            return;
        }
        // Intent guard uses the entire query, not the bounded FTS discovery prefix.
        // One stored/reviewed name variant must account for every literal token.
        let pure_name = query_tokens.iter().all(|token| name.contains(token));
        let overlap = name
            .into_iter()
            .filter(|t| request.contains(t))
            .collect::<HashSet<_>>();
        if overlap.is_empty() {
            return;
        }
        let id = row["id"].as_str().unwrap().to_owned();
        let entry = found
            .entry(id)
            .or_insert_with(|| (row, HashSet::new(), false));
        entry.1.extend(overlap);
        entry.2 |= pure_name;
    };
    for row in rows(
        db,
        &format!(
            "SELECT {},n.text AS name,{count},NULL AS alias,'durable' AS tier FROM node_fts JOIN node_versions n ON n.id=node_fts.id AND n.version=node_fts.version WHERE node_fts MATCH ?1 AND {eligible} ORDER BY bm25(node_fts),n.id LIMIT 64",
            records::NODE_SUMMARY
        ),
        params![matched, scope],
    )? {
        let name = row["name"].as_str().unwrap().to_owned();
        collect(row, &name);
    }
    let aliases = format!(
        "WITH RECURSIVE canonical(source,target,depth) AS (SELECT source,target,0 FROM entity_merges UNION ALL SELECT c.source,m.superseded_by,c.depth+1 FROM canonical c JOIN node_versions m ON m.id=c.target AND m.state IN ('merged','refined') AND m.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=m.id) WHERE m.superseded_by IS NOT NULL AND c.depth<64) SELECT {},n.text AS name,{count},alias_fts.text AS alias,'durable' AS tier FROM alias_fts JOIN canonical a ON a.source=alias_fts.id JOIN node_versions n ON n.id=a.target WHERE alias_fts MATCH ?1 AND {eligible} ORDER BY bm25(alias_fts),n.id LIMIT 64",
        records::NODE_SUMMARY
    );
    for row in rows(db, &aliases, params![matched, scope])? {
        let alias = row["alias"].as_str().unwrap().to_owned();
        collect(row, &alias);
    }
    for row in rows(
        db,
        &format!(
            "SELECT c.id,1 AS version,c.type,c.text,c.text AS name,c.scope,'candidate' AS tier,(SELECT max(julianday(e.occurred_at)) FROM graph_evidence g JOIN episodes e ON e.id=g.episode_id WHERE g.target=c.id AND g.version=1 AND e.occurred_at IS NOT NULL) AS source_at FROM candidate_fts JOIN candidates c ON c.id=candidate_fts.id WHERE candidate_fts MATCH ?1 AND c.kind='entity' AND {ACTIVE_CANDIDATE} AND (?2 IS NULL OR EXISTS(SELECT 1 FROM json_each(c.scope) WHERE value=?2)) ORDER BY bm25(candidate_fts),c.id LIMIT 64"
        ),
        params![matched, scope],
    )? {
        let name = row["name"].as_str().unwrap().to_owned();
        collect(row, &name);
    }
    if found.is_empty() {
        return Ok(Vec::new());
    }
    let active_count: i64 = db.query_row(
        &format!("SELECT count(*) FROM node_versions n WHERE {active}"),
        params![Option::<i64>::None, scope],
        |r| r.get(0),
    )?;
    let threshold = 16.max(active_count / 100);
    let mut rarity = BTreeMap::new();
    let query_norm = vector
        .iter()
        .map(|v| (*v as f64).powi(2))
        .sum::<f64>()
        .sqrt();
    if !query_norm.is_finite() || query_norm <= 0. {
        return Ok(Vec::new());
    }
    let mut result = Vec::new();
    for (_, (mut item, overlap, pure_name)) in found {
        let id = item["id"].as_str().unwrap();
        let version = item["version"].as_i64().unwrap();
        if legacy_only(db, id, version)? {
            continue;
        }
        let mut rare = Vec::new();
        for token in &overlap {
            if !rarity.contains_key(token) {
                let df: i64 = db.query_row(
                    &format!("SELECT count(*) FROM (SELECT n.id FROM node_fts JOIN node_versions n ON n.id=node_fts.id AND n.version=node_fts.version WHERE node_fts MATCH ?1 AND {active} LIMIT ?3)"),
                    params![quoted(token), scope, threshold + 1],
                    |r| r.get(0),
                )?;
                rarity.insert(token.clone(), df <= threshold);
            }
            if rarity[token] {
                rare.push(token.clone());
            }
        }
        if rare.is_empty() {
            continue;
        }
        // Keyed current-vector reads only; no whole-vector scan and no new ANN mask.
        let kind = if item["tier"] == "durable" {
            "node"
        } else {
            "candidate"
        };
        let bytes: Option<Vec<u8>> = db
            .query_row("SELECT b.embedding FROM vector_items i JOIN vector_blobs b ON b.seq=i.seq WHERE i.target=? AND i.kind=? AND i.version=? AND b.current=1 ORDER BY i.seq LIMIT 1", params![id, kind, version], |r| r.get(0))
            .optional()?;
        let Some(bytes) = bytes else { continue };
        let values = memento_core::F32Blob::from_bytes(bytes)?.values();
        let norm = values
            .iter()
            .map(|v| (*v as f64).powi(2))
            .sum::<f64>()
            .sqrt()
            * query_norm;
        let cosine = values
            .iter()
            .zip(vector)
            .map(|(a, b)| *a as f64 * *b as f64)
            .sum::<f64>()
            / norm;
        if !norm.is_finite() || norm <= 0. || !cosine.is_finite() || cosine < floor {
            continue;
        }
        item.as_object_mut().unwrap().remove("name");
        result.push(Partial {
            item,
            rare,
            cosine: cosine.clamp(-1., 1.) as f32 as f64,
            pure_name,
        });
    }
    result.sort_by(|a, b| {
        (b.item["tier"] == "durable")
            .cmp(&(a.item["tier"] == "durable"))
            .then_with(|| b.cosine.total_cmp(&a.cosine))
            .then_with(|| {
                b.item["evidence_count"]
                    .as_i64()
                    .unwrap_or(0)
                    .cmp(&a.item["evidence_count"].as_i64().unwrap_or(0))
            })
            .then_with(|| {
                b.item["source_at"]
                    .as_f64()
                    .unwrap_or(f64::NEG_INFINITY)
                    .total_cmp(&a.item["source_at"].as_f64().unwrap_or(f64::NEG_INFINITY))
            })
            .then_with(|| a.item["id"].as_str().cmp(&b.item["id"].as_str()))
    });
    Ok(result)
}

#[cfg(test)]
pub(super) mod equivalence {
    // Debate 2 item 2 acceptance: the reworked name SQL returns byte-identical rows, order
    // and labels to the frozen main copies above, on boundary stores. Synthetic names only.
    use super::*;
    use memento_core::Store;
    use serde_json::json;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self, n: usize) -> usize {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((self.0 >> 33) as usize) % n
        }
    }
    fn vector(rng: &mut Rng) -> Vec<u8> {
        (0..768).flat_map(|_| (rng.next(2001) as f32 / 1000. - 1.).to_le_bytes()).collect()
    }
    // `filler` active knowledge nodes set the eligible population (threshold = max(16, n/100)).
    fn store(filler: usize) -> (tempfile::TempDir, std::sync::Arc<Store>) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        store
            .write(|tx| {
                let db = tx.sql();
                db.execute("INSERT INTO graph_commits VALUES('c0','c0','{}','{}','owner','Equivalence fixture','2026-01-01T00:00:00Z')", [])?;
                let mut rng = Rng(11);
                let mut node = db.prepare("INSERT INTO node_versions VALUES(?1,1,'c0',?2,?3,?4,NULL,NULL,?5,0,?6)")?;
                let mut add = |id: &str, kind: &str, text: &str, state: &str, superseded: Option<&str>, scope: &str| {
                    node.execute(params![id, kind, text, state, superseded, scope])
                };
                for i in 0..filler {
                    add(&format!("f{i:05}"), "knowledge", &format!("Filler note {i} about the garden rota."), "active", None, "[\"personal\"]")?;
                }
                // Rarity: "zorbel" on 16 entity names, "quindar" on 17, "plavik" on 20, "trossen" on 21.
                for (token, n) in [("Zorbel", 16), ("Quindar", 17), ("Plavik", 20), ("Trossen", 21)] {
                    for i in 0..n {
                        add(&format!("r-{token}-{i:02}"), if i % 2 == 0 { "person" } else { "project" }, &format!("{token} Member{i:02}"), "active", None, "[\"personal\"]")?;
                    }
                }
                // Merge chains: two sources reach t-cedar at depth 0 and 1; a cycle stops at depth 64.
                add("t-cedar", "person", "Cedar Halloway", "active", None, "[\"personal\"]")?;
                add("m-mid", "person", "Cedar H.", "merged", Some("t-cedar"), "[\"personal\"]")?;
                for (source, target, alias) in [("a-direct", "t-cedar", "Velmo Tarr"), ("a-chain", "m-mid", "Velmo Tarr"), ("m-mid", "t-cedar", "Cedar H")] {
                    if source != "m-mid" {
                        add(source, "person", alias, "merged", Some(target), "[\"personal\"]")?;
                    }
                    db.execute("INSERT INTO entity_merges VALUES(?,?,'c0')", params![source, target])?;
                    db.execute("INSERT INTO alias_fts(id,text) VALUES(?,?)", params![source, alias])?;
                }
                add("y-one", "person", "Loop One", "merged", Some("y-two"), "[\"personal\"]")?;
                add("y-two", "person", "Loop Two", "merged", Some("y-one"), "[\"personal\"]")?;
                db.execute("INSERT INTO entity_merges VALUES('y-one','y-two','c0')", [])?;
                db.execute("INSERT INTO alias_fts(id,text) VALUES('y-one','Loop Alias')", [])?;
                // Equal-bm25 aliases on one target (same and different spellings), and a target
                // named by aliases only in professional scope.
                add("t-krin", "organization", "Krinwell Dask", "active", None, "[\"professional\"]")?;
                for (source, alias) in [("k1", "Krin Alpha"), ("k2", "Krin Bravo"), ("k3", "Krin Alpha"), ("k4", "Krin Dask")] {
                    add(source, "organization", alias, "merged", Some("t-krin"), "[\"professional\"]")?;
                    db.execute("INSERT INTO entity_merges VALUES(?,'t-krin','c0')", [source])?;
                    db.execute("INSERT INTO alias_fts(id,text) VALUES(?,?)", params![source, alias])?;
                }
                // More than 64 alias matches straddling LIMIT 64, with many equal scores.
                for i in 0..90 {
                    let target = format!("t-mox{:02}", i % 30);
                    if i < 30 {
                        add(&target, if i % 3 == 0 { "tool" } else { "person" }, &format!("Moxa Target{i:02}"), "active", None, "[\"personal\"]")?;
                    }
                    let source = format!("mx{i:02}");
                    add(&source, "person", "Mox", "merged", Some(&target), "[\"personal\"]")?;
                    db.execute("INSERT INTO entity_merges VALUES(?,?,'c0')", params![source, target])?;
                    db.execute("INSERT INTO alias_fts(id,text) VALUES(?,?)", params![source, if i % 2 == 0 { "Mox Lane" } else { "Mox Lane Rider" }])?;
                }
                // Same-spelled distinct referents, Unicode, Cyrillic, CJK, possessive shapes.
                for (id, kind, name, scope) in [
                    ("d-ada1", "person", "Ada Brook", "[\"personal\"]"), ("d-ada2", "person", "Ada Brook", "[\"professional\"]"),
                    ("u-zoe", "person", "Zoë Ångström", "[\"personal\"]"), ("u-ira", "person", "Ира Соколова", "[\"personal\"]"),
                    ("u-tokyo", "place", "東京タワー", "[\"personal\"]"), ("u-tess", "person", "Tess's husband", "[\"personal\"]"),
                    ("u-recall", "concept", "Recall", "[\"professional\"]"), ("u-xrecall", "tool", "x_recall", "[\"professional\"]"),
                    ("u-bern", "person", "Bernard", "[\"professional\"]"), ("u-bkelly", "person", "Bernard Kelly", "[\"professional\"]"),
                    ("u-gone", "person", "Velmo Gone", "[\"personal\"]"),
                ] {
                    add(id, kind, name, "active", None, scope)?;
                }
                db.execute("INSERT INTO forgotten_targets VALUES('u-gone','c0','node')", [])?;
                db.execute("INSERT INTO forgotten_targets VALUES('r-Zorbel-03','c0','node')", [])?;
                // An alias whose target is forgotten, and a refined (not merged) intermediate.
                add("g-src", "person", "Velmo Gone", "merged", Some("u-gone"), "[\"personal\"]")?;
                db.execute("INSERT INTO entity_merges VALUES('g-src','u-gone','c0')", [])?;
                db.execute("INSERT INTO alias_fts(id,text) VALUES('g-src','Velmo Gone')", [])?;
                // Review B F7: tied aliases at the 64-row cutoff. Every "Мира …" alias row has the
                // same length, so bm25 ties; 70 aliases in two spellings (35 + 35) share one target
                // (t-mira-m), so LIMIT 64 cuts inside that mixed-spelling tie; 40 more spread over
                // 20 targets on both sides of it in id order.
                add("t-mira-m", "person", "Мира Тарасова", "active", None, "[\"personal\"]")?;
                for i in 0..20 {
                    let side = if i < 10 { "a" } else { "z" };
                    add(&format!("t-mira-{side}{i:02}"), "person", &format!("Мира Член{i:02}"), "active", None, "[\"personal\"]")?;
                }
                for i in 0..110 {
                    let (target, alias) = if i < 70 {
                        ("t-mira-m".to_owned(), if i % 2 == 0 { "Мира Ось" } else { "Мира Ель" })
                    } else {
                        let j = (i - 70) / 2;
                        (format!("t-mira-{}{j:02}", if j < 10 { "a" } else { "z" }), "Мира Ива")
                    };
                    let source = format!("mi{i:02}");
                    add(&source, "person", alias, "merged", Some(&target), "[\"personal\"]")?;
                    db.execute("INSERT INTO entity_merges VALUES(?,?,'c0')", params![source, target])?;
                    db.execute("INSERT INTO alias_fts(id,text) VALUES(?,?)", params![source, alias])?;
                }
                // Review B F7: parked candidates (one parked, one live, one parked sharing a node's
                // spelling) so the frozen comparison covers the parked field.
                db.execute("INSERT INTO extraction_runs VALUES('run-park','c0','e-park','v1','fixture','[]','{}','2026-01-01T00:00:00Z')", [])?;
                for (id, name, parked) in [("c-orrin", "Orrin Pell", true), ("c-orrin-live", "Orrin Pell", false), ("c-ada", "Ada Brook", true)] {
                    db.execute("INSERT INTO candidates VALUES(?1,'run-park','entity','person',?2,'Synthetic fixture candidate',NULL,NULL,0.8,NULL,NULL,'[\"personal\"]')", params![id, name])?;
                    if parked {
                        db.execute("INSERT INTO historical_parked_candidates VALUES(?,NULL)", [id])?;
                    }
                }
                // Vectors for every entity a partial lookup can reach.
                let ids = db.prepare("SELECT id FROM node_versions WHERE type<>'knowledge' AND state='active'")?
                    .query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
                for id in ids {
                    db.execute("INSERT INTO vector_items(target,kind,version) VALUES(?1,'node',1)", [&id])?;
                    db.execute("INSERT INTO vector_blobs(seq,embedding,current,generation,tier) VALUES(?1,?2,1,0,'hot')", params![db.last_insert_rowid(), vector(&mut rng)])?;
                }
                Ok(())
            })
            .unwrap();
        (dir, store)
    }
    const PROMPTS: [&str; 21] = [
        "zorbel quindar plavik trossen",
        "Zorbel Member03 and Quindar Member04 with plavik",
        "who is trossen?",
        "Velmo Tarr sent the notes",
        "Velmo Gone and Loop Alias",
        "Krin Alpha Krin Bravo Krin Dask",
        "Krin Alpha",
        "Mox Lane Rider met Mox Lane at the Moxa depot",
        "mox",
        "Ada Brook called Ada",
        "Zoë Ångström and Ира Соколова visited 東京タワー",
        "what's my son's name? Tess's husband knows",
        "quick test, x_recall works? who is Bernard in our company? don't use explicit recall",
        "Bernard Kelly and Cedar H",
        "",
        "member01 member02 member03 member04 member05 member06 member07 member08 member09 member10",
        "Мира",
        "Мира Ось and Мира Ель",
        "Мира Ива and Мира Ось",
        "Orrin Pell met Ada Brook",
        "who is Orrin Pell?",
    ];
    fn partial_view(rows: Vec<Partial>) -> Value {
        json!(rows.into_iter().map(|p| {
            let mut rare = p.rare;
            rare.sort();
            json!({"item": p.item, "rare": rare, "cosine": p.cosine, "pure": p.pure_name})
        }).collect::<Vec<_>>())
    }
    fn query() -> [f32; 768] {
        let mut rng = Rng(5);
        std::array::from_fn(|_| rng.next(2001) as f32 / 1000. - 1.)
    }
    // Explicit recall keeps main's partial-name tokens on every prompt (review B F4);
    // automatic recall (item 4a) drops a possessive "s", so it is compared only where
    // the prompt has none.
    fn compare_partials(db: &Connection, prompt: &str, query: &[f32; 768], scope: Option<&str>) -> Result<usize> {
        let mut found = 0;
        for floor in [-1.0, 0.0] {
            let main = partials_main(db, prompt, query, scope, floor)?;
            found += main.len();
            let main = partial_view(main);
            let explicit = partial_view(partials(db, prompt, query, scope, floor, &mut NamePopulation::default(), false)?);
            assert_eq!(main, explicit, "explicit partials {prompt:?} {scope:?} {floor}");
            if super::without_possessive(prompt) == *prompt {
                let automatic = partial_view(partials(db, prompt, query, scope, floor, &mut NamePopulation::default(), true)?);
                assert_eq!(main, automatic, "automatic partials {prompt:?} {scope:?} {floor}");
            }
        }
        Ok(found)
    }
    pub(crate) fn compare(db: &Connection, prompts: &[String], scopes: &[Option<&str>]) -> Result<usize> {
        let query = query();
        let ends = rows(db, "SELECT id,text AS name FROM node_versions WHERE state='active' AND type<>'knowledge' ORDER BY id LIMIT 400", [])?;
        let mut compared = 0;
        for prompt in prompts {
            for scope in scopes {
                for defer in [false, true] {
                    let main = legacy_main(db, prompt, 6, *scope, defer)?;
                    let new = legacy(db, prompt, 6, *scope, defer)?;
                    // Item 4b intentionally holds back common-word names on automatic requests;
                    // the SQL cuts stay byte-identical wherever none is held back.
                    if !new.common.is_empty() {
                        assert!(defer, "common-word names are held back on automatic requests only");
                        continue;
                    }
                    let view = |l: &Legacy| json!({"anchors": l.anchors, "parked": l.parked, "gate": l.gate, "found": l.found});
                    assert_eq!(view(&main), view(&new), "legacy {prompt:?} {scope:?} {defer}");
                }
                compare_partials(db, prompt, &query, *scope)?;
                // The partial lookup can reuse the common-word check's work on this snapshot
                // without changing its output.
                for floor in [-1.0, 0.0] {
                    let mut population = legacy(db, prompt, 6, *scope, true)?.population;
                    let seeded = partial_view(partials(db, prompt, &query, *scope, floor, &mut population, true)?);
                    let fresh = partial_view(partials(db, prompt, &query, *scope, floor, &mut NamePopulation::default(), true)?);
                    assert_eq!(seeded, fresh, "seeded partials {prompt:?} {scope:?} {floor}");
                }
                compared += 1;
            }
            let mut aliases = None;
            for end in &ends {
                let main = connection_name_matches_main(db, end, prompt)?;
                let explicit = connection_name_matches(db, end, prompt, false, &mut aliases)?;
                assert_eq!(main, explicit, "explicit connection {prompt:?} {}", end["id"]);
                if super::without_possessive(prompt) == *prompt {
                    let automatic = connection_name_matches(db, end, prompt, true, &mut aliases)?;
                    assert_eq!(main, automatic, "automatic connection {prompt:?} {}", end["id"]);
                }
            }
        }
        Ok(compared)
    }
    #[test]
    fn reworked_name_sql_is_byte_identical_to_main_on_boundary_stores() {
        // 1,699 vs 1,700 eligible nodes moves the threshold from 16 to 17; 2,000+ makes it 20+.
        let base = {
            let (_dir, store) = store(0);
            store.read(|tx| Ok(tx.sql().query_row("SELECT count(*) FROM node_versions n WHERE n.state='active' AND NOT EXISTS(SELECT 1 FROM forgotten_targets f WHERE f.target=n.id)", [], |r| r.get::<_, i64>(0))?)).unwrap() as usize
        };
        // 2,000 (threshold 20): df 20 rare, df 21 not; 2,215 (threshold 22): both rare.
        for filler in [0, 1699 - base, 1700 - base, 2000 - base, 2100] {
            let (_dir, store) = store(filler);
            store
                .read(|tx| {
                    let db = tx.sql();
                    let population: i64 = db.query_row("SELECT count(*) FROM node_versions n WHERE n.state='active' AND NOT EXISTS(SELECT 1 FROM forgotten_targets f WHERE f.target=n.id)", [], |r| r.get(0))?;
                    let prompts = PROMPTS.iter().map(|p| p.to_string()).collect::<Vec<_>>();
                    let compared = compare(db, &prompts, &[None, Some("personal"), Some("professional")])?;
                    // The 64-row alias cutoff falls inside t-mira-m's tie of two spellings.
                    let cut = rows(db, "SELECT m.target,alias_fts.text AS alias,bm25(alias_fts) AS score FROM alias_fts JOIN entity_merges m ON m.source=alias_fts.id WHERE alias_fts MATCH '\"мира\" OR \"ось\" OR \"and\" OR \"ель\"' ORDER BY bm25(alias_fts) LIMIT 70", [])?;
                    let edge = &cut[58..68];
                    assert!(edge.iter().all(|r| r["target"] == "t-mira-m" && r["score"] == cut[0]["score"]), "{edge:?}");
                    assert_eq!(edge.iter().map(|r| r["alias"].as_str().unwrap()).collect::<HashSet<_>>().len(), 2, "{edge:?}");
                    // The parked field is exercised: a parked candidate is held on automatic requests.
                    assert!(legacy(db, "who is Orrin Pell?", 6, Some("personal"), true)?.parked.is_some());
                    assert!(legacy(db, "who is Orrin Pell?", 6, Some("personal"), false)?.parked.is_none());
                    eprintln!("equivalence filler={filler} population={population} compared={compared}");
                    Ok(())
                })
                .unwrap();
        }
    }
    /// With the name index ready only entities among the keyword matches are read; the partial
    /// names stay those of reading every match, also for names stored after the index was built.
    #[test]
    fn partial_names_read_from_marked_entities_are_byte_identical_to_main() {
        for filler in [0, 2100] {
            let (_dir, store) = store(filler);
            crate::name_index::build_now(&store);
            let check = |marked: (i64, i64)| {
                store
                    .read(|tx| {
                        let db = tx.sql();
                        let until = Instant::now() + std::time::Duration::from_secs(60);
                        let rows = crate::name_index::entities(db, until)?.expect("the index is ready");
                        let count = |rows: &[u8]| rows.iter().map(|row| i64::from(*row)).sum::<i64>();
                        assert_eq!((count(&rows.nodes), count(&rows.candidates)), marked);
                        let (query, mut found) = (query(), 0);
                        for prompt in PROMPTS.iter().chain(&["zorbel vantry", "Plavik Vantry Ulmer"]) {
                            for scope in [None, Some("personal"), Some("professional")] {
                                found += compare_partials(db, prompt, &query, scope)?;
                            }
                        }
                        Ok(found)
                    })
                    .unwrap()
            };
            let names = store
                .read(|tx| {
                    let names = "SELECT count(*) FROM node_versions WHERE type<>'knowledge'";
                    Ok(tx.sql().query_row(names, [], |r| r.get::<_, i64>(0))?)
                })
                .unwrap();
            let before = check((names, 3));
            assert!(before > 100, "{before}");
            store
                .write(|tx| {
                    let db = tx.sql();
                    let mut rng = Rng(23);
                    db.execute("INSERT INTO memory_types VALUES('vessel','entity',0,'c0')", [])?;
                    // A new name, one of a new entity type, a fact, a name that becomes a fact and
                    // a fact that becomes a name.
                    for (id, version, kind, text) in [
                        ("n-vantry", 1, "person", "Zorbel Vantry"), ("n-vessel", 1, "vessel", "Plavik Vantry"),
                        ("n-fact", 1, "knowledge", "Zorbel Vantry sails on Plavik."),
                        ("r-Zorbel-01", 2, "knowledge", "Zorbel Vantry is a rota."),
                        ("n-fact", 2, "tool", "Vantry Ulmer"),
                    ] {
                        db.execute("INSERT INTO node_versions VALUES(?1,?2,'c0',?3,?4,'active',NULL,NULL,NULL,0,'[\"personal\"]')", params![id, version, kind, text])?;
                        db.execute("INSERT INTO vector_items(target,kind,version) VALUES(?1,'node',?2)", params![id, version])?;
                        db.execute("INSERT INTO vector_blobs(seq,embedding,current,generation,tier) VALUES(?1,?2,1,0,'hot')", params![db.last_insert_rowid(), vector(&mut rng)])?;
                    }
                    for (id, kind, text) in [("c-ulmer", "entity", "Ulmer Zorbel"), ("c-claim", "memory", "Ulmer Zorbel said so")] {
                        db.execute("INSERT INTO candidates VALUES(?1,'run-park',?2,'person',?3,'Synthetic fixture candidate',NULL,NULL,0.8,NULL,NULL,'[\"personal\"]')", params![id, kind, text])?;
                        db.execute("INSERT INTO vector_items(target,kind,version) VALUES(?1,'candidate',1)", [id])?;
                        db.execute("INSERT INTO vector_blobs(seq,embedding,current,generation,tier) VALUES(?1,?2,1,0,'hot')", params![db.last_insert_rowid(), vector(&mut rng)])?;
                    }
                    Ok(())
                })
                .unwrap();
            let after = check((names + 3, 4));
            assert!(after > before, "{before} {after}");
        }
    }
}
