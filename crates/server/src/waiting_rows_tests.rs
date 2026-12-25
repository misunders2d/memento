// Memories read only when needed: `admit_hits` leaves file parts, all-word matches and
// everything past the scorer's shortlist unread, and `finish_and_emit` reads one only when the
// result gets to it. The same for the keyword rows past the main window, which are measured by
// what the search index holds. The previous code, copied verbatim here, read every hit and every
// vector from the database. Both must deliver the same rows on one crowded store with many equal
// cosines, whether the index stands at the pass's cut, behind it, or moves on during the pass.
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
        // Newer than this copy: automatic recall leaves out pictures from chats.
        if hit.kind == "segment" && inputs.hydrated.hint(tx, &hit, request.automatic)?.is_none() {
            continue;
        }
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
// Verbatim previous Retrieval::lexical_extras, discover_beyond and current_vectors.
pub(super) fn extras_reading_every_row(
    inputs: &PassInputs<'_, '_, '_>,
    allowed: Option<&str>,
    skip: &HashSet<String>,
    cached_or: Option<&[(String, String, i64)]>,
) -> Result<BTreeMap<String, Value>> {
    let PassInputs { tx, request, scope, limit, vector, deadline, timings, .. } = *inputs;
    let query = literal(&request.query, true);
    let found = discover_beyond_before(tx, &query, limit, scope, allowed, vector, deadline, skip, cached_or);
    timings.add(Stage::KeywordSql, take_keyword_sql());
    let (rows, capped) = found?;
    timings.count(Count::LexicalScanCapped, capped);
    Ok(rows.into_iter().map(|(_, record)| (key(&record).to_owned(), record)).collect())
}
#[allow(clippy::too_many_arguments)]
fn discover_beyond_before(
    tx: &ReadTxn<'_>,
    query: &str,
    limit: usize,
    scope: Option<&str>,
    allowed: Option<&str>,
    vector: &[f32; 768],
    deadline: Instant,
    skip: &HashSet<String>,
    cached_or: Option<&[(String, String, i64)]>,
) -> Result<(Vec<(SearchHit, Value)>, usize)> {
    let db = tx.sql();
    let k = (limit * 4).min(100);
    let scan = AUTOMATIC_LEXICAL_SCAN.max(k);
    let owned;
    let rows: &[(String, String, i64)] = match cached_or {
        Some(rows) => rows,
        None => {
            owned = keyword_ids(tx, query, scan, scope, allowed)?;
            &owned
        }
    };
    let mut seen = HashMap::<String, usize>::new();
    let mut kept = HashMap::<String, usize>::new();
    let mut out = Vec::<(SearchHit, Value)>::new();
    for (kind, id, version) in rows {
        let kind = kind.clone();
        let id = id.clone();
        let version = *version;
        check(deadline)?;
        let position = seen.entry(kind.clone()).or_default();
        *position += 1;
        // Main's window: discovered (or found ineligible) by the legacy pass already.
        if *position <= k || kept.get(&kind).is_some_and(|n| *n >= k) {
            continue;
        }
        // A node or candidate row is keyed by its own id: one already delivered, or kept
        // above, would be skipped after the vector read and hydration below, so skip it
        // before them (same rows, same quota).
        if matches!(kind.as_str(), "node" | "candidate")
            && (skip.contains(&id) || out.iter().any(|(_, r)| key(r) == id))
        {
            continue;
        }
        let mut best: Option<(i64, f32)> = None;
        for (seq, similarity) in current_vectors_before(tx, &kind, &id, version, vector)? {
            if best.is_none_or(|(_, b)| similarity > b) {
                best = Some((seq, similarity));
            }
        }
        let Some((seq, cosine)) = best else { continue };
        let hit = SearchHit { seq, target: id, kind: kind.clone(), version, cosine, memory_type: None };
        let Some(mut record) = hydrate(tx, &hit, false)? else { continue };
        let target = key(&record);
        if skip.contains(target)
            || out.iter().any(|(_, r)| key(r) == target)
            || (cosine as f64) < floor(&record, true)
            || !automatic_allowed(db, &record)?
        {
            continue;
        }
        *kept.entry(kind).or_default() += 1;
        let semantic = (cosine as f64) >= floor(&record, false);
        records::merge(
            &mut record,
            json!({"cosine":cosine,"score":cosine as f64+0.25,"match":if semantic {"hybrid"} else {"keyword"}}),
        );
        out.push((hit, record));
    }
    let capped = seen
        .iter()
        .filter(|(kind, n)| **n >= scan && kept.get(*kind).copied().unwrap_or(0) < k)
        .count();
    Ok((out, capped))
}
fn current_vectors_before(
    tx: &ReadTxn<'_>,
    kind: &str,
    id: &str,
    version: i64,
    vector: &[f32; 768],
) -> Result<Vec<(i64, f32)>> {
    let mut statement = tx.sql().prepare_cached(
        "SELECT i.seq,b.embedding,b.generation FROM vector_items i JOIN vector_blobs b ON \
        b.seq=i.seq WHERE i.target=? AND i.kind=? AND i.version=? AND b.current=1",
    )?;
    let rows = statement
        .query_map(params![id, kind, version], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Vec<u8>>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut out = Vec::new();
    for (seq, bytes, generation) in rows {
        let blob = F32Blob::from_bytes(bytes)?;
        let Some(similarity) = cosine(&blob, vector) else { continue };
        if f64::from(similarity) < MIN_FLOOR {
            continue;
        }
        let flags = eligibility::payload(
            tx.sql(),
            &memento_ann::ProjectionRow {
                seq,
                target: id.to_owned(),
                kind: kind.to_owned(),
                version,
                embedding: blob,
                current: true,
                generation,
            },
        )?;
        if flags["automatic"] == true {
            out.push((seq, similarity));
        }
    }
    Ok(out)
}
// Verbatim previous Retrieval::add_deep_raw, with the archive's hits passed in.
pub(super) fn deep_raw_reading_every_hit(
    inputs: &PassInputs<'_, '_, '_>,
    archived: impl FnOnce() -> Result<Vec<SearchHit>>,
    deep_raw: Vec<SearchHit>,
    matches: &mut BTreeMap<String, Value>,
) -> Result<()> {
    let PassInputs {
        tx,
        db,
        request,
        limit,
        deadline,
        score,
        timings,
        ..
    } = *inputs;
    let mut raw_matches = BTreeMap::new();
    let mut raw_hits = deep_raw;
    let cold = archived()?;
    timings.count(Count::ColdHits, cold.len());
    raw_hits.extend(cold);
    for hit in raw_hits {
        if hit.cosine as f64 >= TEXT_FLOOR {
            if let Some(mut row) = hydrate(tx, &hit, false)? {
                records::merge(
                    &mut row,
                    json!({"cosine":hit.cosine,"score":hit.cosine,"match":"semantic"}),
                );
                raw_matches.entry(key(&row).to_owned()).or_insert(row);
            }
        }
    }
    for id in raw_keyword_ids(tx, &request.query, (limit * 4).min(100))? {
        if let Some(mut row) = records::matched_passage(tx, &id, &request.query, false)? {
            let old = raw_matches.get(key(&row));
            let cosine = old.and_then(|v| v["cosine"].as_f64());
            records::merge(
                &mut row,
                json!({
                    "score":cosine.unwrap_or(TEXT_FLOOR)+0.25,
                    "cosine":cosine,
                    "match":if cosine.is_some(){"hybrid"}else{"keyword"}
                }),
            );
            raw_matches.insert(key(&row).into(), row);
        }
    }
    validate_text_passages(
        db,
        &mut raw_matches,
        limit,
        deadline,
        score,
        &HashSet::new(),
        request.explain,
    )?;
    for (id, row) in raw_matches {
        matches.entry(id).or_insert(row);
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
    // Raw messages, more of them near a question than the scorer takes.
    for i in 0..60 {
        let words = wr_text(state, 7);
        let (vector, tier) = (*wr_pick(state, &directions), *wr_pick(state, &[Tier::Cold, Tier::Cold, Tier::Hot]));
        raw_point_at(&f, &format!("wr-raw-{i}"), ("synthetic", "user", &words), json!({}), &vector, tier, 90_000 + i);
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
thread_local! {
    #[allow(clippy::type_complexity)]
    static INDEX_MOVES: std::cell::RefCell<Option<Box<dyn FnMut(&[i64])>>> = const { std::cell::RefCell::new(None) };
}
// Runs between the cut of a pass and its look into the search index.
pub(super) fn index_moves(seqs: &[i64]) {
    INDEX_MOVES.with(|run| {
        if let Some(run) = run.borrow_mut().as_mut() {
            run(seqs);
        }
    });
}
// Changes some of the memories behind these vectors the way the writer does, and lets the
// index follow.
fn wr_move(store: &Store, projection: &Projection, state: &mut u64, seqs: &[i64]) {
    store.write(|tx| {
        for _ in 0..3 {
            let seq = wr_pick(state, seqs);
            let (target, kind): (String, String) =
                tx.sql().query_row("SELECT target,kind FROM vector_items WHERE seq=?", [seq], |r| Ok((r.get(0)?, r.get(1)?)))?;
            let change = sc_rng(state) % 8;
            let head: Option<(i64, String)> = tx.sql().query_row(
                "SELECT version,state FROM node_versions WHERE id=? ORDER BY version DESC LIMIT 1", [&target], |r| Ok((r.get(0)?, r.get(1)?)),
            ).optional()?;
            match (kind.as_str(), head) {
                ("candidate", _) if change < 2 => {
                    tx.sql().execute("UPDATE vector_blobs SET current=0 WHERE seq=?", [seq])?;
                    tx.touch_target(&target)?;
                }
                ("node", Some((version, active))) if active == "active" => {
                    if change == 0 {
                        tx.sql().execute(
                            "INSERT INTO forgotten_targets SELECT ?1,'gf-c','node' WHERE NOT EXISTS(SELECT 1 FROM forgotten_targets WHERE target=?1)",
                            [&target],
                        )?;
                    } else {
                        tx.sql().execute(
                            "INSERT INTO node_versions SELECT id,version+1,'gf-c',type,text,?3,valid_from,valid_to,NULL,pinned,scope \
                                FROM node_versions WHERE id=?1 AND version=?2",
                            params![target, version, if change == 1 { "retired" } else { "active" }],
                        )?;
                        // The same words keep their vector, under the new version.
                        memento_domain::curation::copy_vector(tx, &target, version, version + 1)?;
                    }
                    tx.touch_target(&target)?;
                }
                _ => {}
            }
        }
        Ok(())
    }).unwrap();
    projection.snapshot_until(true, false, Instant::now() + 10 * SECOND, |_, _| Ok(())).unwrap();
}
// A scorer whose answers only look random; the stricter, the fewer passages it lets through.
fn wr_score(strict: f32) -> impl Fn(&[&str], Instant) -> Result<Vec<f32>> {
    move |documents, _| {
        Ok(documents.iter().map(|d| {
            let hash = d.bytes().fold(7u32, |h, b| h.wrapping_mul(31).wrapping_add(b.into()));
            (hash % 200) as f32 / 10. - strict
        }).collect())
    }
}
// One request read both ways: (delivered rows or the error, status) and the rows read.
fn wr_run(f: &Fixture, request: &RecallRequest, vector: &[f32; 768], every: bool) -> (Value, usize) {
    // Some requests find little: what they leave open is for the additive steps.
    let score = wr_score([12., 16., 19.][request.query.len() % 3]);
    let timings = RecallTimings::default();
    READ_EVERY_HIT.with(|on| on.set(every));
    HYDRATE_CALLS.with(|n| n.set(0));
    STORED_VECTORS.with(|n| n.set(0));
    let started = Instant::now();
    let rows = Retrieval::passes(&f.projection, request, vector, started + 60 * SECOND, &score, &timings);
    READ_EVERY_HIT.with(|on| on.set(false));
    let read = HYDRATE_CALLS.with(std::cell::Cell::get);
    let told = timings.json_outcome(request, started.elapsed(), rows.as_ref().err());
    let rows = match rows {
        Ok(rows) => rows.iter().map(wr_stable).collect(),
        Err(error) => json!(format!("{error:?}")),
    };
    let more = json!({
        "outcome": told["additive"], "rows": told["counts"]["additive_rows"],
        "names": told["counts"]["additive_names"], "capped": told["counts"]["lexical_scan_capped"],
    });
    (json!({"status": told["status"], "rows": rows, "more": more}), read)
}
// `WR_SEED=<n>` runs the same checks on other stores and requests.
fn wr_seed(seed: u64) -> u64 {
    let other = std::env::var("WR_SEED").ok().and_then(|n| n.parse::<u64>().ok()).unwrap_or(0);
    seed ^ other.wrapping_mul(0xbf58_476d_1ce4_e5b9)
}
// What one request run both ways delivered and read.
struct WrSame {
    rows: Value,
    read_before: usize,
    read_after: usize,
    /// Vectors the new code took from the database.
    stored: usize,
    /// Rows of the additive keyword step.
    added: u64,
}
// Runs one request both ways and compares them. With `moves`, memories change and the index
// follows while the new code runs; the old one read the store before that.
fn wr_same(f: &Fixture, request: &RecallRequest, vector: &[f32; 768], label: &str, moves: Option<u64>) -> WrSame {
    let (old, read_before) = wr_run(f, request, vector, true);
    INDEX_MOVES.with(|run| {
        *run.borrow_mut() = moves.map(|mut state| {
            let (store, projection) = (f.store.clone(), f.projection.clone());
            Box::new(move |seqs: &[i64]| wr_move(&store, &projection, &mut state, seqs)) as Box<dyn FnMut(&[i64])>
        });
    });
    let (new, read_after) = wr_run(f, request, vector, false);
    INDEX_MOVES.with(|run| *run.borrow_mut() = None);
    let brief = |v: &Value| (v["status"].clone(), v["more"].clone(), v["rows"].as_array().map(|rows| {
        rows.iter().map(|r| format!("{} {} {}", r["id"], r["match"], r["cosine"])).collect::<Vec<_>>()
    }));
    assert!(new == old, "{label}: {request:?}\nbefore {:#?}\nafter {:#?}", brief(&old), brief(&new));
    assert!(read_after <= read_before, "{label}: {read_after} > {read_before}");
    WrSame {
        rows: new["rows"].clone(),
        read_before,
        read_after,
        stored: STORED_VECTORS.with(std::cell::Cell::get),
        added: new["more"]["rows"].as_u64().unwrap(),
    }
}
// Where the search index stands while a request runs.
#[derive(Clone, Copy, Debug, PartialEq)]
enum WrIndex {
    AtCut,
    Behind,
    MovesOn,
}
fn wr_compare(seed: u64, index: WrIndex, requests: usize) {
    let seed = wr_seed(seed);
    let mut state = seed;
    let f = wr_fixture(&mut state);
    let behind = index == WrIndex::Behind;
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
    let (mut stored, mut added) = (0, 0);
    // Explicit questions: they look at all that waits when no memory answers them.
    let (mut asked_before, mut asked_after) = (0, 0);
    for n in 0..requests {
        let automatic = behind || sc_rng(&mut state) % 3 != 0;
        let mut query = wr_text(&mut state, 1 + n % 7);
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
        let moves = (index == WrIndex::MovesOn).then(|| sc_rng(&mut state));
        let same = wr_same(&f, &request, &vector, &format!("seed {seed} request {n}"), moves);
        if automatic {
            before += same.read_before;
            after += same.read_after;
        } else {
            asked_before += same.read_before;
            asked_after += same.read_after;
        }
        stored += same.stored;
        added += same.added;
        for row in same.rows.as_array().into_iter().flatten() {
            delivered += 1;
            kinds.insert(if row["tier"] == "raw" { "raw" } else { row["category"].as_str().unwrap() }.to_owned());
        }
    }
    println!("WAITING_ROWS {}", json!({"seed": seed, "index": format!("{index:?}"), "read_before": before, "read_after": after,
        "asked_before": asked_before, "asked_after": asked_after,
        "stored_vectors": stored, "added": added, "delivered": delivered, "kinds": kinds}));
    // The store must exercise what waits, and waiting must be worth it.
    assert!(delivered > requests, "{delivered}");
    for kind in ["memory", "entity_context", "media_reference", "behavioral_suggestion"] {
        assert!(kinds.contains(kind), "{kind} never delivered: {kinds:?}");
    }
    assert!(after * 3 < before, "{after} of {before} rows still read");
}
#[test]
fn reading_only_needed_memories_delivers_the_same_rows() {
    wr_compare(0x9e37_79b9_7f4a_7c15, WrIndex::AtCut, 100);
}
#[test]
fn reading_only_needed_memories_delivers_the_same_rows_on_another_store() {
    wr_compare(0x2545_f491_4f6c_dd1d, WrIndex::AtCut, 100);
}
#[test]
fn reading_only_needed_memories_delivers_the_same_rows_from_a_lagging_index() {
    wr_compare(0xd1b5_4a32_d192_ed03, WrIndex::Behind, 60);
}
#[test]
fn reading_only_needed_memories_delivers_the_same_rows_while_the_index_moves_on() {
    wr_compare(0xa24b_aed4_963e_e407, WrIndex::MovesOn, 60);
}
// Most memories tell what happened once. When none of the best answers a question, the rest are
// looked at for behavioral lessons, which no scorer judges; the others are not read for that.
#[test]
fn a_question_no_memory_answers_reads_only_the_experiences_that_can_be_delivered() {
    let mut state = wr_seed(0x3c6e_f372_fe94_f82b);
    let mut f = wr_fixture(&mut state);
    let near = wr_vector(&mut state);
    for i in 0..150 {
        let text = wr_text(&mut state, 9);
        // Each a little farther away: all of one distance are read together.
        let mut vector = near.map(|x| x * (1. - i as f32 / 1000.).sqrt());
        vector[700] = (i as f32 / 1000.).sqrt();
        f.add_vector(&text, "experience", "2026-02-01T00:00:00Z", 0.5, &vector, "personal");
    }
    gf_rebuild(&f, true);
    let score = |documents: &[&str], _: Instant| Ok(vec![-20f32; documents.len()]);
    let run = |query: &str, limit: usize, every: bool| {
        let request = RecallRequest { query: query.into(), effort: "normal".into(), limit, ..Default::default() };
        READ_EVERY_HIT.with(|on| on.set(every));
        HYDRATE_CALLS.with(|n| n.set(0));
        let rows = Retrieval::passes(&f.projection, &request, &near, Instant::now() + 60 * SECOND, &score, &RecallTimings::default());
        READ_EVERY_HIT.with(|on| on.set(false));
        (rows.unwrap().iter().map(wr_stable).collect::<Vec<_>>(), HYDRATE_CALLS.with(std::cell::Cell::get))
    };
    let query = "nothing known here";
    let ((old, all), (new, read)) = (run(query, 40, true), run(query, 40, false));
    assert_eq!(new, old);
    assert!(new.iter().any(|row| row["category"] == "behavioral_suggestion"), "{new:?}");
    assert!(all > 150 && read < 150, "{read} of {all} rows read");
    // Longer than a name: the reading ends as soon as there are enough rows.
    let query = "nothing at all is known here";
    let ((old, all), (new, read)) = (run(query, 10, true), run(query, 10, false));
    assert_eq!(new, old);
    assert!(all > 150 && read < 45, "{read} of {all} rows read");
}
// The additive keyword step alone, over far more of its rows than whole requests deliver.
#[test]
fn additive_keyword_rows_are_the_same_without_reading_each_one() {
    let seed = wr_seed(0x60be_e2be_e120_fc15);
    let mut state = seed;
    let f = wr_fixture(&mut state);
    f.projection.snapshot_until(true, false, Instant::now() + 10 * SECOND, |_, _| Ok(())).unwrap();
    let (mut before, mut after, mut kinds) = (0, 0, std::collections::BTreeMap::<String, usize>::new());
    for n in 0..200 {
        let request = RecallRequest {
            query: wr_text(&mut state, 1 + n % 5),
            effort: "cheap".into(),
            limit: *wr_pick(&mut state, &[1, 2, 6, 6]),
            automatic: true,
            scope: wr_pick(&mut state, &[None, None, Some("personal"), Some("professional")]).map(str::to_owned),
            explain: n % 2 == 0,
            ..Default::default()
        };
        let (vector, score) = (wr_vector(&mut state), wr_score(*wr_pick(&mut state, &[8., 12., 16.])));
        let free = 1 + sc_rng(&mut state) as usize % request.limit;
        f.store.read(|tx| {
            // Some memories are delivered already.
            let ids: Vec<String> = tx.sql()
                .prepare("SELECT DISTINCT id FROM node_versions UNION ALL SELECT id FROM candidates ORDER BY 1")?
                .query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
            let skip: HashSet<String> = ids.into_iter().filter(|_| sc_rng(&mut state) % 5 == 0).collect();
            let rows = keyword_ids(tx, &literal(&request.query, true), AUTOMATIC_LEXICAL_SCAN, request.scope.as_deref(), None)?;
            let cached = (n % 3 != 0).then_some(rows.as_slice());
            let run = |every: bool| {
                let timings = RecallTimings::default();
                let inputs = PassInputs {
                    tx, db: tx.sql(), index: Some(&f.projection), request: &request, scope: request.scope.as_deref(),
                    period: &None, limit: request.limit, vector: &vector, archive: false, at: Utc::now(),
                    deadline: Instant::now() + 60 * SECOND, score: Some(&score), timings: &timings,
                    hydrated: &Hydrations::new(&timings),
                };
                HYDRATE_CALLS.with(|n| n.set(0));
                let mut extras = if every {
                    extras_reading_every_row(&inputs, None, &skip, cached)?
                } else {
                    Retrieval::lexical_extras(&inputs, None, &skip, cached, free)?
                };
                let read = HYDRATE_CALLS.with(std::cell::Cell::get);
                let ids = extras.keys().cloned().collect();
                validate_text_passages(tx.sql(), &mut extras, free, inputs.deadline, inputs.score, &ids, request.explain)?;
                extras.retain(|_, row| automatic_allowed(tx.sql(), row).unwrap());
                let capped = timings.json(&request, Duration::ZERO)["counts"]["lexical_scan_capped"].clone();
                Ok::<_, Error>((extras, capped, read))
            };
            let ((old, old_capped, read_before), (new, new_capped, read_after)) = (run(true)?, run(false)?);
            assert_eq!(old, new, "seed {seed} request {n}: {request:?}, {free} free");
            assert_eq!(old_capped, new_capped, "seed {seed} request {n}: {request:?}");
            before += read_before;
            after += read_after;
            for row in new.values() {
                *kinds.entry(format!("{}/{}", row["tier"].as_str().unwrap_or("fact"), row["type"].as_str().unwrap())).or_default() += 1;
            }
            Ok(())
        }).unwrap();
    }
    println!("ADDITIVE_ROWS {}", json!({"seed": seed, "read_before": before, "read_after": after, "kept": kinds}));
    assert!(kinds.values().sum::<usize>() > 200 && kinds.len() > 3, "{kinds:?}");
    // Files and lessons are read as before: the scorer does not choose among them.
    assert!(after < before, "{after} of {before} rows still read");
}
// A store of messages alone: the last passage the scorer takes is often the last row.
#[test]
fn reading_only_needed_raw_passages_delivers_the_same_rows() {
    let seed = wr_seed(0x94d0_49bb_1331_11eb);
    let mut state = seed;
    let f = Fixture::new();
    gf_commit(&f);
    let directions: Vec<[f32; 768]> = (0..25).map(|_| wr_vector(&mut state)).collect();
    for i in 0..120i64 {
        // Two passages each; the first of some is blank.
        let first = if i % 9 == 0 { " ".repeat(12) } else { wr_text(&mut state, 3) };
        let text = format!("{first} {}", wr_text(&mut state, 5));
        let (event, tier) = (format!("wr-raw-{i}"), *wr_pick(&mut state, &[Tier::Cold, Tier::Cold, Tier::Hot]));
        let episode = f.store.capture(serde_json::from_value(json!({
            "source":"synthetic","event_id":event,"conversation_id":event,"kind":"user","text":text,"metadata":{}
        })).unwrap()).unwrap().id;
        let (split, end) = (first.chars().count() as i64, text.chars().count() as i64);
        f.store.write(|tx| {
            for (part, start, end) in [(0, 0, split), (1, split, end)] {
                let chunk = format!("{event}-{part}");
                tx.sql().execute("INSERT INTO episode_chunks VALUES(?,?,?,?)", params![chunk, episode, start, end])?;
                tx.put_vector(&VectorWrite {
                    seq: 1_000 + 2 * i + part, target: chunk, kind: VectorKind::Episode, version: 1, current: true, tier,
                    embedding: F32Blob::from_values(wr_pick(&mut state, &directions))?,
                })?;
            }
            Ok(())
        }).unwrap();
    }
    gf_rebuild(&f, true);
    // The index still names the messages forgotten here.
    f.store.write(|tx| {
        for i in 0..15 {
            tx.sql().execute("INSERT INTO forgotten_sources VALUES('synthetic',?1,?1,'gf-c')", [format!("wr-raw-{}", i * 8)])?;
        }
        Ok(())
    }).unwrap();
    let (mut before, mut after, mut delivered) = (0, 0, std::collections::BTreeMap::<String, usize>::new());
    for n in 0..80 {
        let request = RecallRequest {
            query: if n % 3 == 0 { "nothing known here".to_owned() } else { wr_text(&mut state, 1 + n % 3) },
            effort: "deep".into(),
            limit: *wr_pick(&mut state, &[1, 3, 10, 15]),
            explain: n % 2 == 0,
            ..Default::default()
        };
        let vector = wr_vector(&mut state);
        let same = wr_same(&f, &request, &vector, &format!("seed {seed} request {n}"), None);
        before += same.read_before;
        after += same.read_after;
        for row in same.rows.as_array().unwrap() {
            *delivered.entry(row["match"].as_str().unwrap().to_owned()).or_default() += 1;
        }
    }
    println!("RAW_PASSAGES {}", json!({"seed": seed, "read_before": before, "read_after": after, "delivered": delivered}));
    // `WR_SEED` can pick a store without a passage found by its words alone.
    for route in ["semantic", "keyword", "hybrid"] {
        assert!(delivered.contains_key(route) || std::env::var_os("WR_SEED").is_some(), "{route} never delivered: {delivered:?}");
    }
    assert!(after * 3 < before, "{after} of {before} passages still read");
}
