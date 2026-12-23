// Memories read only when needed: `admit_hits` leaves file parts, all-word matches and
// everything past the scorer's shortlist unread, and `finish_and_emit` reads one only when the
// result gets to it. The previous code, copied verbatim here, read every hit. Both must
// deliver the same rows on one crowded store with many equal cosines.
// Verbatim previous Retrieval::lexical_discovery.
#[allow(clippy::type_complexity)]
pub(super) fn lexical_reading_every_hit(
    inputs: &PassInputs<'_, '_, '_>,
    allowed: Option<&str>,
    keywords: Option<KeywordRows>,
    curated_map: &HashMap<(String, String, i64), SearchHit>,
    matches: &mut BTreeMap<String, Value>,
    keyword_targets: &mut HashSet<String>,
) -> Result<(
    HashSet<String>,
    HashSet<String>,
    Vec<SearchHit>,
    Option<Vec<(String, String, i64)>>,
)> {
    let PassInputs {
        tx,
        request,
        limit,
        vector,
        ..
    } = *inputs;
    let k = (limit * 4).min(100);
    let KeywordRows { or_rows, and_rows, .. } = match keywords {
        Some(rows) => rows,
        None => KeywordRows::read(tx, request, limit, allowed, inputs.deadline)?,
    };
    let first_k = |rows: &[(String, String, i64)]| -> Vec<(String, String, i64)> {
        let mut counts = HashMap::<&str, usize>::new();
        rows.iter()
            .filter(|(kind, _, _)| {
                let count = counts.entry(kind.as_str()).or_default();
                *count += 1;
                *count <= k
            })
            .cloned()
            .collect()
    };
    let or_window = first_k(&or_rows);
    // One word: the all-word and any-word searches are the same.
    let and_rows = and_rows.unwrap_or_else(|| or_window.clone());
    if !request.automatic {
        // Existing all-term literal admission stays unchanged. Semantic-only OR discovery
        // below requires native cosine admission; a shared name token is not an identity anchor.
        Retrieval::keywords_from_rows(tx, and_rows.clone(), matches, keyword_targets)?;
    }
    // Public hybrid scores combine literal and OR discovery provenance.
    // Preserve that wire shape, but only actual all-term FTS admission is
    // exempt from passage scoring. Automatic lookup records provenance only.
    let mut and_targets = keyword_targets.clone();
    if request.automatic {
        for (kind, target, version) in and_rows {
            let hit = SearchHit {
                seq: 0,
                target,
                kind,
                version,
                cosine: 0.,
                memory_type: None,
            };
            if let Some(row) = inputs.hydrated.current(tx, &hit)? {
                and_targets.insert(key(&row).to_owned());
            }
        }
    }
    let mut or_only = HashSet::new();
    let mut discoveries = Vec::new();
    discover_rows_before(
        tx,
        &or_window,
        curated_map,
        vector,
        request.automatic,
        &mut discoveries,
    )?;
    for hit in &discoveries {
        // Keep the hit for the later keyword exception, but it cannot add provenance.
        if f64::from(hit.cosine) < MIN_FLOOR {
            continue;
        }
        if let Some(record) = inputs.hydrated.current(tx, hit)? {
            if hit.cosine as f64 >= floor(&record, request.automatic) {
                keyword_targets.insert(key(&record).to_owned());
                if !and_targets.contains(key(&record)) {
                    or_only.insert(key(&record).to_owned());
                }
            }
        }
    }
    let cached_or = (request.automatic && additive_enabled()).then_some(or_rows);
    Ok((and_targets, or_only, discoveries, cached_or))
}
// Verbatim previous Retrieval::discover_rows.
fn discover_rows_before(
    tx: &ReadTxn<'_>,
    rows: &[(String, String, i64)],
    curated_map: &HashMap<(String, String, i64), SearchHit>,
    vector: &[f32; 768],
    automatic: bool,
    hits: &mut Vec<SearchHit>,
) -> Result<()> {
    let query_norm = vector
        .iter()
        .map(|v| (*v as f64).powi(2))
        .sum::<f64>()
        .sqrt();
    if query_norm == 0. {
        return Ok(());
    }
    for (kind, id, version) in rows {
        if let Some(existing) = curated_map.get(&(kind.clone(), id.clone(), *version)) {
            hits.push(existing.clone());
            continue;
        }
        let mut statement = tx.sql().prepare_cached(
            "SELECT i.seq,b.embedding,b.generation FROM vector_items i JOIN vector_blobs b ON \
            b.seq=i.seq WHERE i.target=? AND i.kind=? AND i.version=? AND b.current=1",
        )?;
        let mut cursor = statement.query(params![id, kind, version])?;
        let mut blobs = Vec::new();
        while let Some(row) = cursor.next()? {
            blobs.push((
                row.get::<_, i64>(0)?,
                row.get::<_, Vec<u8>>(1)?,
                row.get::<_, i64>(2)?,
            ));
        }
        drop(cursor);
        drop(statement);
        for (seq, bytes, generation) in blobs {
            let blob = F32Blob::from_bytes(bytes)?;
            let flags = eligibility::payload(
                tx.sql(),
                &memento_ann::ProjectionRow {
                    seq,
                    target: id.clone(),
                    kind: kind.clone(),
                    version: *version,
                    embedding: blob.clone(),
                    current: true,
                    generation,
                },
            )?;
            if flags[if automatic { "automatic" } else { "ordinary" }] != true {
                continue;
            }
            let values = blob.values();
            let dot = values
                .iter()
                .zip(vector)
                .map(|(a, b)| *a as f64 * *b as f64)
                .sum::<f64>();
            let norm = values
                .iter()
                .map(|v| (*v as f64).powi(2))
                .sum::<f64>()
                .sqrt()
                * query_norm;
            if norm > 0. {
                hits.push(SearchHit {
                    seq,
                    target: id.clone(),
                    kind: kind.clone(),
                    version: *version,
                    cosine: (dot / norm).clamp(-1., 1.) as f32,
                    memory_type: None,
                });
            }
        }
    }
    Ok(())
}
// Verbatim previous Retrieval::admit_hits.
pub(super) fn admit_every_hit(
    inputs: &PassInputs<'_, '_, '_>,
    hits: Vec<SearchHit>,
    keyword_targets: &HashSet<String>,
    matches: &mut BTreeMap<String, Value>,
) -> Result<()> {
    let PassInputs {
        tx,
        db,
        request,
        deadline,
        ..
    } = *inputs;
    for hit in hits {
        check(deadline)?;
        // Node and candidate keys are their targets. Media segments can map
        // to a different keyword target, so resolve those before testing it.
        if f64::from(hit.cosine) < MIN_FLOOR
            && matches!(hit.kind.as_str(), "node" | "candidate")
            && !keyword_targets.contains(&hit.target)
        {
            continue;
        }
        let Some(mut record) = inputs.hydrated.current(tx, &hit)? else {
            continue;
        };
        let id = key(&record).to_owned();
        let keyword = keyword_targets.contains(&id);
        let cosine = hit.cosine as f64;
        if cosine < floor(&record, request.automatic) && !keyword {
            continue;
        }
        if request.automatic && !automatic_allowed(db, &record)? {
            continue;
        }
        let keyword_semantic = keyword && cosine >= floor(&record, false);
        records::merge(
            &mut record,
            json!({
                "cosine":cosine,
                "score":cosine+if keyword {0.25}else{0.0},
                "match":if keyword_semantic{"hybrid"}else if keyword {"keyword"}else{"semantic"}
            }),
        );
        let replace = matches.get(&id).is_none_or(|old| {
            old["cosine"].is_null() || number(&record, "score", 0.) > number(old, "score", 0.)
        });
        if replace {
            matches.insert(id, record);
        }
    }
    Ok(())
}

const WR_WORDS: &[&str] = &[
    "kiln", "glaze", "barn", "ledger", "ferry", "harbour", "orchard", "lantern", "survey", "rota",
    "tide", "archive", "brass", "hinge", "maple", "quarry", "signal", "weather", "station", "copper",
];
const WR_NAMES: &[(&str, &str)] = &[
    ("Orla Venn", "person"), ("Quist Ferry", "organization"), ("Lantern Survey", "project"),
    ("Brisk Tarn", "person"), ("Copper Station", "place"), ("Maple Signal", "tool"),
];
fn wr_pick<'a, T>(state: &mut u64, from: &'a [T]) -> &'a T {
    &from[sc_rng(state) as usize % from.len()]
}
fn wr_text(state: &mut u64, words: usize) -> String {
    (0..words).map(|_| *wr_pick(state, WR_WORDS)).collect::<Vec<_>>().join(" ")
}
// A direction in five dimensions; two of them meet at a cosine anywhere from 0.2 to 1.
fn wr_vector(state: &mut u64) -> [f32; 768] {
    let mut v = [0f32; 768];
    for x in v.iter_mut().take(5) {
        *x = (0.25 + sc_unit(state).powi(2)) as f32;
    }
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    v.iter_mut().for_each(|x| *x /= norm);
    v
}
fn wr_put(f: &mut Fixture, id: &str, kind: VectorKind, vector: &[f32; 768]) {
    f.seq += 1;
    let seq = f.seq;
    f.store
        .write(|tx| {
            tx.put_vector(&VectorWrite {
                seq, target: id.into(), kind, version: 1, current: true, tier: Tier::Hot,
                embedding: F32Blob::from_values(vector)?,
            })?;
            Ok(())
        })
        .unwrap();
}
fn wr_fixture(state: &mut u64) -> Fixture {
    let mut f = Fixture::new();
    gf_commit(&f);
    // Few directions, so that many memories tie exactly.
    let directions: Vec<[f32; 768]> = (0..60).map(|_| wr_vector(state)).collect();
    let scopes = ["personal", "professional"];
    let date = |state: &mut u64| format!("2026-0{}-1{}T00:00:00Z", 1 + sc_rng(state) % 9, sc_rng(state) % 10);
    let mut facts = Vec::new();
    for i in 0..170 {
        let kind = *wr_pick(state, &["knowledge", "knowledge", "decision", "experience"]);
        let words = 3 + sc_rng(state) as usize % 6;
        let text = if i % 17 == 0 { format!("{} is related to {}", wr_text(state, 2), wr_text(state, 2)) } else { wr_text(state, words) };
        let (at, importance) = (date(state), *wr_pick(state, &[0.2, 0.5, 0.5, 0.9]));
        let (vector, scope) = (*wr_pick(state, &directions), *wr_pick(state, &scopes));
        facts.push(f.add_vector(&text, kind, &at, importance, &vector, scope));
    }
    for (name, kind) in WR_NAMES {
        let vector = *wr_pick(state, &directions);
        let id = f.add_vector(name, kind, "2026-01-01T00:00:00Z", 0.5, &vector, "personal");
        for _ in 0..3 {
            f.connect(&id, wr_pick(state, &facts));
        }
    }
    // Behavioral lessons, some with the same words.
    for i in 0..12 {
        let (id, text) = (format!("wr-lesson-{i}"), format!("Always check {} first", wr_text(state, 1 + i % 2)));
        let source = f.store.capture(serde_json::from_value(json!({
            "source":"synthetic","event_id":id,"conversation_id":"lessons","kind":"user","text":text,
            "occurred_at":"2026-03-01T00:00:00Z","metadata":{}
        })).unwrap()).unwrap();
        let context = memento_core::CommandContext { command_id: id.clone(), actor: "fixture".into(), why: "Synthetic lesson".into() };
        let request = json!({"op":"consolidate","output":{"actions":[{
            "candidate_id":id,"operation":"remember","type":"experience","behavior":{
                "authority":"explicit_user","applicability":"Synthetic operations","conduct":text,
                "exceptions":[],"rationale":"Exact fixture instruction"
            }
        }]}});
        f.store.command(&context, &request, |tx, commit| {
            tx.touch_target(&id)?;
            tx.sql().execute("INSERT INTO node_versions(id,version,commit_id,type,text,state,pinned,scope) \
                VALUES(?,1,?,'experience',?,'active',0,'[\"personal\"]')", params![id, commit, text])?;
            tx.sql().execute("INSERT INTO graph_evidence VALUES(?,1,?,0,?,?)", params![id, source.id, text.chars().count() as i64, text])?;
            Ok(json!({"results":{id.clone():{"id":id}}}))
        }).unwrap();
        let vector = *wr_pick(state, &directions);
        wr_put(&mut f, &id, VectorKind::Node, &vector);
    }
    for i in 0..70 {
        let id = format!("wr-candidate-{i:02}");
        let kind = *wr_pick(state, &["memory", "memory", "memory", "memory", "entity"]);
        let memory_type = if kind == "entity" { "person" } else { *wr_pick(state, &["knowledge", "decision", "experience"]) };
        let (words, scope, parked) = (3 + sc_rng(state) as usize % 5, *wr_pick(state, &scopes), sc_rng(state) % 6 == 0);
        let text = wr_text(state, words);
        gf_candidate(&mut f, &id, kind, memory_type, &text, (None, None), scope, parked);
        let vector = *wr_pick(state, &directions);
        wr_put(&mut f, &id, VectorKind::Candidate, &vector);
    }
    // Files of one to three parts; several files share their bytes, some have no live source.
    for i in 0..45 {
        let id = format!("wr-file-{i:02}");
        let sha = format!("{:064}", sc_rng(state) % 14);
        let text = format!("{} {i}", wr_text(state, 2));
        let source = f.store.capture(serde_json::from_value(json!({
            "source":"synthetic:media","event_id":id,"conversation_id":"files","kind":"user","text":text,
            "occurred_at":date(state),"metadata":{}
        })).unwrap()).unwrap();
        let parts: Vec<_> = (0..1 + sc_rng(state) % 3).map(|n| {
            let modality = *wr_pick(state, &["image", "image", "audio", "text", "video"]);
            (format!("{id}-part-{n}"), modality, if modality == "text" { wr_text(state, 6) } else { String::new() })
        }).collect();
        let context = memento_core::CommandContext { command_id: id.clone(), actor: "fixture".into(), why: "Synthetic file".into() };
        f.store.command(&context, &json!({"op":"fixture_media"}), |tx, commit| {
            tx.touch_target(&id)?;
            let db = tx.sql();
            db.execute("INSERT INTO node_versions(id,version,commit_id,type,text,state,pinned,scope) \
                VALUES(?,1,?,'media',?,'active',0,'[\"personal\"]')", params![id, commit, text])?;
            db.execute("INSERT INTO media_files VALUES(?,?,'synthetic.bin','image',?)", params![id, sha, commit])?;
            db.execute("INSERT INTO graph_evidence VALUES(?,1,?,0,?,?)", params![id, source.id, text.chars().count() as i64, text])?;
            for (part, modality, words) in &parts {
                db.execute("INSERT INTO segments(id,node_id,modality,text,artifact_sha256) VALUES(?,?,?,?,?)", params![part, id, modality, words, sha])?;
            }
            if i % 3 != 0 {
                db.execute("INSERT OR IGNORE INTO captured_media VALUES(?,'image','synthetic.png','indexed',NULL,?,NULL)", params![sha, id])?;
            }
            if i % 3 == 1 {
                db.execute("INSERT OR IGNORE INTO captured_media_refs VALUES(?,?,0,4,?)", params![sha, source.id, text.chars().take(4).collect::<String>()])?;
            }
            Ok(json!({"id":id}))
        }).unwrap();
        for (part, _, _) in &parts {
            let vector = *wr_pick(state, &directions);
            wr_put(&mut f, part, VectorKind::Segment, &vector);
        }
    }
    for i in 0..8 {
        let words = wr_text(state, 7);
        raw_point(&f, &format!("wr-raw-{i}"), ("synthetic", "user", &words), json!({}), 0.9 - i as f32 * 0.03, 90_000 + i);
    }
    wr_change(&f, state, &facts);
    f.store.write(|tx| {
        for query in ["kiln glaze", "tide"] {
            for _ in 0..12 {
                tx.sql().execute("INSERT OR IGNORE INTO query_feedback VALUES(?,?,?,?)",
                    params![importance::query_key(query), wr_pick(state, &facts), 4, sc_rng(state) % 5])?;
            }
        }
        Ok(())
    }).unwrap();
    gf_rebuild(&f, true);
    f
}
// Forgets, revises and retires a few facts; none gets a new vector.
fn wr_change(f: &Fixture, state: &mut u64, facts: &[String]) {
    f.store.write(|tx| {
        for i in 0..15 {
            let id = wr_pick(state, facts);
            match i % 3 {
                0 => tx.sql().execute(
                    "INSERT INTO forgotten_targets SELECT ?1,'gf-c','node' WHERE NOT EXISTS(SELECT 1 FROM forgotten_targets WHERE target=?1)",
                    [id],
                )?,
                change => tx.sql().execute(
                    "INSERT INTO node_versions SELECT id,version+1,'gf-c',type,text||' revised',?2,valid_from,\
                        valid_to,NULL,pinned,scope FROM node_versions WHERE id=?1 AND state='active' AND version=(SELECT max(version) FROM node_versions WHERE id=?1)",
                    params![id, if change == 1 { "active" } else { "retired" }],
                )?,
            };
            tx.touch_target(id)?;
        }
        Ok(())
    }).unwrap();
}
// Age fields follow the clock between two runs.
fn wr_stable(v: &Value) -> Value {
    match v {
        Value::Object(map) => map.iter().filter(|(k, _)| !["decay", "fetched", "recency"].contains(&k.as_str())).map(|(k, v)| {
            let mut v = wr_stable(v);
            if k == "sort_key" && v.is_array() {
                v[2] = Value::Null;
            }
            (k.clone(), v)
        }).collect(),
        Value::Array(items) => items.iter().map(wr_stable).collect(),
        other => other.clone(),
    }
}
// One request read both ways: (delivered rows or the error, status) and the rows read.
fn wr_run(f: &Fixture, request: &RecallRequest, vector: &[f32; 768], every: bool) -> (Value, usize) {
    let score = |documents: &[&str], _: Instant| {
        Ok(documents.iter().map(|d| {
            let hash = d.bytes().fold(7u32, |h, b| h.wrapping_mul(31).wrapping_add(b.into()));
            (hash % 200) as f32 / 10. - 12.
        }).collect())
    };
    let timings = RecallTimings::default();
    READ_EVERY_HIT.with(|on| on.set(every));
    HYDRATE_CALLS.with(|n| n.set(0));
    let started = Instant::now();
    let rows = Retrieval::passes(&f.projection, request, vector, started + 60 * SECOND, &score, &timings);
    READ_EVERY_HIT.with(|on| on.set(false));
    let read = HYDRATE_CALLS.with(std::cell::Cell::get);
    let status = timings.json_outcome(request, started.elapsed(), rows.as_ref().err())["status"].clone();
    let rows = match rows {
        Ok(rows) => rows.iter().map(wr_stable).collect(),
        Err(error) => json!(format!("{error:?}")),
    };
    (json!({"status": status, "rows": rows}), read)
}
fn wr_compare(seed: u64, behind: bool, requests: usize) {
    // `WR_SEED=<n>` runs the same checks on other stores and requests.
    let other = std::env::var("WR_SEED").ok().and_then(|n| n.parse::<u64>().ok()).unwrap_or(0);
    let seed = seed ^ other.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    let mut state = seed;
    let f = wr_fixture(&mut state);
    if behind {
        // Changed after the index was built, and too many changes for a request to catch up.
        let facts: Vec<String> = f.store.read(|tx| {
            let mut s = tx.sql().prepare("SELECT DISTINCT id FROM node_versions WHERE type IN('knowledge','decision') ORDER BY id")?;
            Ok(s.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
        }).unwrap();
        for _ in 0..4 {
            wr_change(&f, &mut state, &facts);
        }
        od2_lag(&f);
    }
    let (mut before, mut after, mut delivered, mut kinds) = (0, 0, 0, std::collections::BTreeSet::new());
    for n in 0..requests {
        let automatic = behind || sc_rng(&mut state) % 3 != 0;
        let mut query = wr_text(&mut state, 1 + n % 4);
        if n % 5 == 0 {
            query = format!("{query} {}", wr_pick(&mut state, WR_NAMES).0);
        }
        if n % 7 == 0 {
            query = (*wr_pick(&mut state, &["kiln glaze", "tide", "nothing known here"])).to_owned();
        }
        let request = RecallRequest {
            query,
            effort: if automatic { "cheap" } else { wr_pick(&mut state, &["normal", "normal", "cheap", "deep"]) }.into(),
            limit: *wr_pick(&mut state, if automatic { &[1, 2, 6, 6] } else { &[1, 3, 10, 15] }),
            automatic,
            scope: wr_pick(&mut state, &[None, None, Some("personal"), Some("professional")]).map(str::to_owned),
            memory_since: (sc_rng(&mut state) % 8 == 0).then(|| "2026-03-01T00:00:00Z".to_owned()),
            explain: sc_rng(&mut state) % 2 == 0,
            ..Default::default()
        };
        let vector = wr_vector(&mut state);
        let (old, read_before) = wr_run(&f, &request, &vector, true);
        let (new, read_after) = wr_run(&f, &request, &vector, false);
        let brief = |v: &Value| v["rows"].as_array().map(|rows| {
            rows.iter().map(|r| format!("{} {} {}", r["id"], r["match"], r["cosine"])).collect::<Vec<_>>()
        });
        assert!(new == old, "seed {seed} request {n}: {request:?}\nbefore {:#?}\nafter {:#?}", brief(&old), brief(&new));
        assert!(read_after <= read_before, "seed {seed} request {n}: {read_after} > {read_before}");
        if automatic {
            before += read_before;
            after += read_after;
        }
        for row in new["rows"].as_array().into_iter().flatten() {
            delivered += 1;
            kinds.insert(row["category"].as_str().unwrap_or("raw").to_owned());
        }
    }
    println!("WAITING_ROWS {}", json!({"seed": seed, "behind": behind, "read_before": before, "read_after": after, "delivered": delivered, "kinds": kinds}));
    // The store must exercise what waits, and waiting must be worth it.
    assert!(delivered > requests, "{delivered}");
    for kind in ["memory", "entity_context", "media_reference", "behavioral_suggestion"] {
        assert!(kinds.contains(kind), "{kind} never delivered: {kinds:?}");
    }
    assert!(after * 3 < before, "{after} of {before} rows still read");
}
#[test]
fn reading_only_needed_memories_delivers_the_same_rows() {
    wr_compare(0x9e37_79b9_7f4a_7c15, false, 100);
}
#[test]
fn reading_only_needed_memories_delivers_the_same_rows_on_another_store() {
    wr_compare(0x2545_f491_4f6c_dd1d, false, 100);
}
#[test]
fn reading_only_needed_memories_delivers_the_same_rows_from_a_lagging_index() {
    wr_compare(0xd1b5_4a32_d192_ed03, true, 60);
}
