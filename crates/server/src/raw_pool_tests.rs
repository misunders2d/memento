struct RawPoint {
    episode: String,
    chunk: String,
}

#[test]
fn raw_keyword_ids_match_history_across_ties_and_forgotten_sources() {
    let f = Fixture::new();
    for n in 0..40 {
        let text = match n {
            0 => "maple maple maple",
            1..=36 => "maple Клен portable",
            _ => "a longer maple branch with leaves",
        };
        let input = serde_json::from_value(json!({
            "source":"synthetic:raw", "event_id":format!("e{n}"),
            "conversation_id":"maples", "kind":"user", "text":text, "metadata":{}
        })).unwrap();
        f.store.capture(input).unwrap();
    }
    f.store.write(|tx| {
        tx.sql().execute(
            "INSERT INTO forgotten_sources VALUES ('synthetic:raw','e0','tree','fixture'), \
             ('synthetic:raw','e3','tree','fixture')",
            [],
        )?;
        Ok(())
    }).unwrap();
    f.store.read(|tx| {
        for q in ["maple", "maple maple", "КЛЕН maple", "\"maple\"", "absent", "  "] {
            for limit in [1, 3, 12, 36, 100] {
                let reference = tx.search_episodes(Some(q), limit, None, None, None)?;
                let expected: Vec<_> = reference.iter().map(key).collect();
                assert_eq!(raw_keyword_ids(tx, q, limit)?, expected, "{q}/{limit}");
            }
        }
        assert!(raw_keyword_ids(tx, "maple", 0).is_err());
        assert!(raw_keyword_ids(tx, "a\0b", 5).is_err());
        assert!(raw_keyword_ids(tx, &"x".repeat(4097), 5).is_err());
        Ok(())
    }).unwrap();
}

fn ranking_media_point(f: &Fixture, modality: &str, cosine: f32) -> String {
    ranking_media_blob(f, modality, cosine, 9000, &"a".repeat(64))
}

fn ranking_media_blob(f: &Fixture, modality: &str, cosine: f32, seq: i64, sha: &str) -> String {
    let id = format!("ranking-{modality}");
    let segment = format!("{id}-segment");
    let text = "Synthetic attachment provenance";
    let source = f.store.capture(serde_json::from_value(json!({
        "source":"synthetic:media",
        "event_id":id,
        "conversation_id":id,
        "kind":"user",
        "text":text,
        "occurred_at":"2020-01-01T00:00:00Z",
        "metadata":{}
    })).unwrap()).unwrap();
    let context = memento_core::CommandContext {
        command_id: id.clone(), actor: "fixture".into(), why: "Exact attachment evidence".into(),
    };
    let mut vector = [0.;768];
    vector[0] = cosine;
    vector[1] = (1.-cosine*cosine).sqrt();
    f.store.command(&context,&json!({"op":"fixture_media"}),|tx,commit|{
        tx.touch_target(&id)?;
        tx.sql().execute("INSERT INTO node_versions(id,version,commit_id,type,text,state,pinned,scope) \
            VALUES(?,1,?,'media',?,'active',0,'[\"personal\"]')",params![id,commit,text])?;
        tx.sql().execute("INSERT INTO media_files VALUES(?,?,'synthetic.bin',?,?)",params![id,sha,modality,commit])?;
        tx.sql().execute("INSERT INTO graph_evidence VALUES(?,1,?,0,?,?)",params![id,source.id,text.chars().count() as i64,text])?;
        tx.sql().execute("INSERT INTO segments(id,node_id,modality,text,artifact_sha256) VALUES(?,?,?,'',?)",params![segment,id,modality,sha])?;
        tx.put_vector(&VectorWrite{seq,target:segment.clone(),kind:VectorKind::Segment,version:1,current:true,tier:Tier::Hot,embedding:F32Blob::from_values(&vector)?})?;
        Ok(json!({"id":id}))
    }).unwrap();
    id
}

#[test]
fn finish_only_needed_ranks_keeps_every_tie_and_duplicate_evidence() {
    let mut f = Fixture::new();
    let media = [
        ranking_media_blob(&f, "image", 0.98, 9000, &"a".repeat(64)),
        ranking_media_blob(&f, "audio", 0.95, 9001, &"b".repeat(64)),
        ranking_media_blob(&f, "text", 0.91, 9002, &"a".repeat(64)),
    ];
    let nodes: Vec<_> = (0..12).map(|i| {
        let date = format!("2022-02-{:02}T00:00:00Z", i + 1);
        f.add(&format!("Orchard record {i}"), "knowledge", &date, 0.6, 0.8, "personal")
    }).collect();
    f.store.read(|tx| {
        let mut matches = BTreeMap::new();
        for (id, cosine) in media.iter().zip([0.98, 0.95, 0.91]) {
            let mut row = records::segment(tx.sql(), &format!("{id}-segment"))?.unwrap();
            records::merge(&mut row, json!({"score":cosine,"cosine":cosine,"match":"semantic"}));
            matches.insert(id.clone(), row);
        }
        for (i, id) in nodes.iter().enumerate() {
            let mut row = records::node(tx.sql(), id, 1)?.unwrap();
            let cosine = if i < 7 { 0.88 } else { 0.70 };
            records::merge(&mut row, json!({"score":cosine,"cosine":cosine,"match":"semantic"}));
            matches.insert(id.clone(), row);
        }
        for automatic in [true, false] {
            for limit in [1, 2, 4, 6, 20] {
                let request = RecallRequest {
                    query: "orchard".into(), effort: "cheap".into(), automatic, limit,
                    explain: true, ..Default::default()
                };
                let timings = RecallTimings::default();
                let inputs = PassInputs {
                    tx, db: tx.sql(), index: None, request: &request, scope: None, period: &None,
                    limit, vector: &[0.; 768], archive: false, at: Utc::now(),
                    deadline: Instant::now() + Duration::from_secs(10), score: None,
                    timings: &timings, hydrated: &Hydrations::new(&timings),
                };
                let none = HashSet::new();
                let mut all = Retrieval::finish_rows(&inputs, matches.values().cloned())?;
                all.sort_by(order);
                let mut expected = Emitter::new(vec![]);
                Retrieval::emit_rows(&inputs, &mut expected, all, &none, &none)?;
                let mut actual = Emitter::new(vec![]);
                Retrieval::finish_and_emit(&inputs, &mut actual, matches.clone(), Waiting::default(), &none, &none, &none, Instant::now())?;
                assert_eq!(actual.output, expected.output);
                assert_eq!(actual.facts, expected.facts);
                if limit == 1 {
                    assert_eq!(timings.json(&request, Duration::ZERO)["counts"]["finished"], 1);
                }
                if automatic && limit == 2 {
                    assert_eq!(actual.output[0]["duplicate_ids"], json!([media[2]]));
                    assert_eq!(actual.output[1]["id"], nodes[6]);
                }
            }
        }
        Ok(())
    }).unwrap();
}

#[test]
fn relevance_first_all_discovered_raw_lexical_rows_are_scored_beyond_semantic_shortlist() {
    let f = Fixture::new();
    let mut found = BTreeMap::new();
    for n in 0..21 {
        let id = format!("lexical-{n:02}");
        let text = if n == 20 { "late raw positive".to_owned() } else { format!("raw lexical negative {n}") };
        found.insert(id.clone(),json!({
            "id":id,
            "type":"raw_episode",
            "tier":"raw",
            "match":"keyword",
            "text":text,
            "score":TEXT_FLOOR+0.25,
            "cosine":null
        }));
    }
    for n in 0..12 {
        let id = format!("semantic-{n:02}");
        found.insert(id.clone(),json!({
            "id":id,
            "type":"knowledge",
            "match":"semantic",
            "text":format!("semantic negative {n}"),
            "score":0.9,
            "cosine":0.9
        }));
    }
    let expected = found["lexical-20"].clone();
    let calls = std::cell::RefCell::new(Vec::<Vec<String>>::new());
    let score = |documents: &[&str], _: Instant| {
        calls.borrow_mut().push(documents.iter().map(|text|text.to_string()).collect());
        Ok(documents.iter().map(|text|if *text=="late raw positive"{1.}else{-10.}).collect())
    };
    f.store.read(|tx|filter_text_passages(tx.sql(),&mut found,10,Instant::now()+std::time::Duration::from_secs(5),Some(&score),&HashSet::new())).unwrap();
    assert_eq!(found.len(),1);
    assert_eq!(found["lexical-20"],expected);
    let calls = calls.borrow();
    assert!(calls.iter().all(|batch|batch.len()<=MAX_CANDIDATES));
    assert!(calls[0].iter().all(|text|text.as_str()!="late raw positive"));
    assert_eq!(calls.iter().flatten().filter(|text|text.starts_with("semantic negative")).count(),10);
    assert_eq!(calls.iter().flatten().filter(|text|text.starts_with("raw lexical")||text.as_str()=="late raw positive").count(),21);
    assert_eq!(calls.last().unwrap().last().unwrap(),"late raw positive");
}

#[test]
fn relevance_first_raw_lexical_passages_are_validated_and_positive_history_stays_available() {
    let f = Fixture::new();
    let positive = raw_point(&f,"positive-lexical",("synthetic","user","alpha omega exact supporting recollection"),json!({}),0.1,-1);
    let wrong_excerpt = format!("alpha unrelated distraction {} omega", "padding ".repeat(80));
    raw_point(&f,"wrong-lexical",("synthetic","user",&wrong_excerpt),json!({}),0.1,-2);
    f.store.write(|tx|{
        tx.sql().execute("INSERT INTO historical_parking(source,conversation_id,parked_through,live_seq,live_offset) \
            SELECT source,conversation_id,seq,seq,0 FROM episodes WHERE id=?",[&positive.episode])?;
        tx.touch_conversation("synthetic","positive-lexical")?;Ok(())
    }).unwrap();
    f.projection.rebuild(Tier::Hot,&AtomicBool::new(false)).unwrap();
    f.projection.rebuild(Tier::Cold,&AtomicBool::new(false)).unwrap();
    for effort in ["normal","deep"] {
        let calls = std::cell::RefCell::new(Vec::<Vec<String>>::new());
        let score = |documents: &[&str], _: Instant| {
            calls.borrow_mut().push(documents.iter().map(|s|s.to_string()).collect());
            Ok(documents.iter().map(|text|if text.contains("exact supporting recollection"){1.}else{-10.}).collect())
        };
        let request = RecallRequest{query:"alpha omega".into(),effort:effort.into(),limit:10,..Default::default()};
        let mut vector=[0.;768];vector[0]=1.;
        let deadline=Instant::now()+std::time::Duration::from_secs(5);
        let rows=f.projection.snapshot_until(true,true,deadline,|tx,view|Retrieval::current_scored(tx,view,&request,&vector,true,deadline,Some(&score))).unwrap().0;
        assert_eq!(rows.len(),1);
        assert_eq!(rows[0]["id"],positive.chunk);
        assert_eq!(rows[0]["episode_id"],positive.episode);
        assert_eq!(rows[0]["match"],"keyword");
        assert!(rows[0]["cosine"].is_null());
        assert!((number(&rows[0],"score",0.)-(TEXT_FLOOR+0.25)).abs()<1e-12);
        if effort=="normal" {assert_eq!(rows[0]["historical"],true);}
        let calls=calls.borrow();
        assert_eq!(calls.len(),1);
        assert_eq!(calls[0].len(),2);
        assert!(calls[0].iter().any(|text|text.contains("unrelated distraction")&&!text.contains("omega")));
        assert!(calls[0].iter().any(|text|text.contains("exact supporting recollection")));
    }
}

#[test]
fn relevance_first_raw_flood_cannot_preempt_stronger_media_but_stronger_raw_can() {
    for (modality,cosine) in [("image",0.699),("audio",0.85)] {
        let f=Fixture::new();
        let media=ranking_media_point(&f,modality,cosine);
        for n in 0..12 {
            raw_point(&f,&format!("literal-{n}"),("synthetic","user",&format!("quartz exact supporting source {n}")),json!({}),0.1,-1-n);
        }
        f.projection.rebuild(Tier::Hot,&AtomicBool::new(false)).unwrap();
        f.projection.rebuild(Tier::Cold,&AtomicBool::new(false)).unwrap();
        let calls=std::cell::RefCell::new(Vec::new());
        let recall=|effort:&str|{
            let score=|documents:&[&str],_:Instant|{calls.borrow_mut().push(documents.len());Ok(vec![1.;documents.len()])};
            let request=RecallRequest{query:"quartz".into(),effort:effort.into(),limit:2,..Default::default()};
            let mut vector=[0.;768];vector[0]=1.;
            let deadline=Instant::now()+std::time::Duration::from_secs(5);
            f.projection.snapshot_until(true,true,deadline,|tx,view|Retrieval::current_scored(tx,view,&request,&vector,true,deadline,Some(&score))).unwrap().0
        };
        for effort in ["normal","deep"] {
            let rows=recall(effort);
            assert_eq!(rows.len(),2);
            assert_eq!(rows[0]["id"],media);
            assert_eq!(rows[0]["modality"],modality);
            assert!((number(&rows[0],"score",0.)-cosine as f64).abs()<1e-6);
            assert_eq!(rows[1]["tier"],"raw");
            assert_eq!(rows[1]["match"],"keyword");
            assert!(rows[1]["cosine"].is_null());
        }
        let strong=raw_point(&f,"strong-raw",("synthetic","user","Different wording with the strongest semantic source"),json!({}),0.98,-100);
        let next=raw_point(&f,"next-raw",("synthetic","user","Other wording with another strong semantic source"),json!({}),0.97,-101);
        f.projection.rebuild(Tier::Cold,&AtomicBool::new(false)).unwrap();
        for effort in ["normal","deep"] {
            let rows=recall(effort);
            assert_eq!(rows.len(),2);
            assert_eq!(rows[0]["id"],strong.chunk);
            assert_eq!(rows[1]["id"],next.chunk);
            assert!(rows.iter().all(|row|row["type"]=="raw_episode"));
        }
        assert!(!calls.borrow().is_empty());
        assert!(calls.borrow().iter().all(|count|*count<=MAX_CANDIDATES));
    }
}
fn raw_point(
    f: &Fixture,
    event: &str,
    origin: (&str, &str, &str),
    metadata: Value,
    cosine: f32,
    seq: i64,
) -> RawPoint {
    let mut vector = [0.;768]; vector[0]=cosine; vector[1]=(1.-cosine*cosine).sqrt();
    raw_point_at(f, event, origin, metadata, &vector, Tier::Cold, seq)
}
fn raw_point_at(
    f: &Fixture,
    event: &str,
    origin: (&str, &str, &str),
    metadata: Value,
    vector: &[f32; 768],
    tier: Tier,
    seq: i64,
) -> RawPoint {
    let (source, kind, text) = origin;
    let episode = f.store.capture(serde_json::from_value(json!({
        "source":source,
        "event_id":event,
        "conversation_id":event,
        "kind":kind,
        "text":text,
        "metadata":metadata
    })).unwrap()).unwrap();
    let chunk = format!("chunk-{event}");
    f.store.write(|tx| {
        tx.sql().execute("INSERT INTO episode_chunks VALUES(?,?,0,?)",params![chunk,episode.id,text.chars().count() as i64])?;
        tx.put_vector(&VectorWrite{seq,target:chunk.clone(),kind:VectorKind::Episode,version:1,current:true,tier,embedding:F32Blob::from_values(vector)?})?;
        Ok(())
    }).unwrap();
    RawPoint { episode:episode.id, chunk }
}
fn raw_current(f: &Fixture, automatic: bool, deep: bool, scope: Option<&str>, archive: bool) -> (Vec<Value>, bool) {
    let request = RecallRequest {
        query:"unseen paraphrase".into(), automatic, effort:if deep {"deep"}else{"normal"}.into(),
        limit:if automatic {6}else{10}, scope:scope.map(str::to_owned), ..Default::default()
    };
    let mut vector=[0.;768];vector[0]=1.;
    let deadline=Instant::now()+std::time::Duration::from_secs(5);
    f.projection.snapshot_until(true,archive,deadline,|tx,view|Retrieval::current(tx,view,&request,&vector,archive,deadline)).unwrap()
}
#[test]
fn raw_pool_fresh_fallback_prefilters_forbidden_sources_and_labels_actual_parking() {
    let f=Fixture::new();
    let fresh=raw_point(&f,"fresh",("synthetic","user","Fresh salinity evidence remains unprocessed"),json!({}),0.9,-1);
    let legacy="# AGENTS.md instructions for /fixture\n\n<INSTRUCTIONS>\nRetained developer salinity \
        instruction body\n</INSTRUCTIONS>";
    // More forbidden higher-scoring points than either fallback fetch limit:
    // filtering after top K would lose the eligible fresh passage.
    for n in 0..48 {
        let (source,kind,text,metadata)=match n%8 {
            0=>("synthetic","developer","Excluded developer evidence",json!({})),
            1=>("synthetic","native_record","Excluded native source record",json!({})),
            2=>("synthetic","native_live_record","Excluded live source record",json!({})),
            3=>("synthetic","native_hook","Excluded hook source record",json!({})),
            4=>("synthetic","user","Excluded skipped source evidence",json!({"extraction_mode":"skip"})),
            5=>("synthetic","user","Excluded ineligible source evidence",json!({"evidence_eligible":false})),
            6=>("native:fixture:codex","user",legacy,json!({})),
            _=>("synthetic","user","Excluded forgotten source evidence",json!({})),
        };
        let event=format!("forbidden-{n}");
        let point=raw_point(&f,&event,(source,kind,text),metadata,0.99,-2-n);
        if n%8==7 {
            f.store.write(|tx| {tx.sql().execute("INSERT INTO forgotten_sources VALUES(?,?,?, 'fixture')",params![source,event,point.chunk])?;tx.touch_source(source,&event)?;Ok(())}).unwrap();
        }
    }
    f.projection.rebuild(Tier::Hot,&AtomicBool::new(false)).unwrap();
    f.projection.rebuild(Tier::Cold,&AtomicBool::new(false)).unwrap();
    // Explicit non-deep recall still falls back to Cold raw passages; automatic recall stays on Hot curated memory only.
    let rows=raw_current(&f,false,false,None,true).0;
    assert_eq!(rows.len(),1);
    assert_eq!(rows[0]["id"],fresh.chunk);
    assert_eq!(rows[0]["episode_id"],fresh.episode);
    assert_eq!(rows[0]["tier"],"raw");
    assert_eq!(rows[0]["confirmed"],false);
    assert_eq!(rows[0]["historical"],false);
    assert_ne!(rows[0]["category"],"historical_raw");
    assert!(raw_current(&f,false,false,Some("personal"),true).0.is_empty());
    assert_eq!(raw_current(&f,true,false,None,false),(vec![],false));
    assert_eq!(raw_current(&f,true,false,None,true),(vec![],false));
    let mut query=[0.;768];query[0]=1.;
    let keyword=f.projection.snapshot(true,true,|tx,view|Retrieval::raw_fallback(tx,view,"salinity",&query,10,true,Utc::now())).unwrap();
    assert_eq!(keyword.len(),1);
    assert_eq!(keyword[0]["id"],fresh.chunk);
    assert_eq!(keyword[0]["historical"],false);
    // Deep Ordinary remains broader than normal raw fallback.
    let deep=raw_current(&f,false,true,None,true).0;
    assert!(deep.iter().any(|r|r["id"]!=fresh.chunk));
    assert!(raw_current(&f,false,true,Some("personal"),true).0.is_empty());
    let citation=f.graph.cite(memento_domain::dto::Citation{event_id:"fresh-citation".into(),ids:vec![fresh.chunk.clone()],query:None,shown:vec![]}).unwrap();
    assert!(citation["demand_jobs"].as_array().unwrap().is_empty());
    f.store.write(|tx| {
        tx.sql().execute("INSERT INTO historical_parking(source,conversation_id,parked_through,live_seq,live_offset) \
            SELECT source,conversation_id,seq,seq,0 FROM episodes WHERE id=?",[&fresh.episode])?;
        tx.touch_conversation("synthetic","fresh")?;Ok(())
    }).unwrap();
    let parked=raw_current(&f,false,false,None,true).0;
    assert_eq!(parked[0]["id"],fresh.chunk);
    assert_eq!(parked[0]["historical"],true);
    assert!(raw_current(&f,true,false,None,true).0.is_empty());
    let citation=f.graph.cite(memento_domain::dto::Citation{event_id:"parked-citation".into(),ids:vec![fresh.chunk],query:None,shown:vec![]}).unwrap();
    assert_eq!(citation["demand_jobs"].as_array().unwrap().len(),1);
}
#[test]
fn raw_pool_curated_answer_does_not_wait_for_cold_or_mix_unscoped_raw() {
    let mut f=Fixture::new();
    let curated=f.add("Supported curated salinity fact","knowledge","2026-10-26T00:00:00Z",0.5,0.95,"personal");
    raw_point(&f,"new-raw",("synthetic","user","Fresh unprocessed raw source evidence"),json!({}),0.99,-1);
    f.projection.rebuild(Tier::Hot,&AtomicBool::new(false)).unwrap();
    assert!(!f.projection.ready(Tier::Cold));
    for automatic in [false,true] {
        let (rows,needs_cold)=raw_current(&f,automatic,false,None,false);
        assert!(!needs_cold);
        assert_eq!(rows[0]["id"],curated);
        assert!(rows.iter().all(|r|r["tier"]!="raw"));
        assert!(!f.projection.ready(Tier::Cold));
    }
}

fn say(f: &Fixture, event: &str, conversation: &str, kind: &str, text: &str) -> String {
    f.store.capture(serde_json::from_value(json!({
        "source":"native:synthetic:pi", "event_id":event, "conversation_id":conversation,
        "kind":kind, "text":text, "metadata":{}
    })).unwrap()).unwrap().id
}
fn ask(f: &Fixture, query: &str, effort: &str, limit: usize) -> Vec<Value> {
    let mut vector = [0.; 768];
    vector[0] = 1.;
    let request = RecallRequest { query: query.into(), effort: effort.into(), limit, ..Default::default() };
    let deadline = Instant::now() + Duration::from_secs(10);
    let timings = RecallTimings::default();
    if let Some(rows) = Retrieval::explicit_names(&f.projection, &request, deadline, &timings).unwrap() {
        return rows;
    }
    // Scores a passage by how many of its words the question has.
    let words = unicode::name_tokens(query);
    let score = |docs: &[&str], _: Instant| Ok(docs.iter().map(|doc| {
        unicode::name_tokens(doc).iter().filter(|word| words.contains(word)).count() as f32 - 2.
    }).collect());
    Retrieval::passes(&f.projection, &request, &vector, deadline, &score, &timings).unwrap()
}
fn searchable(f: &Fixture) {
    f.projection.rebuild(Tier::Hot, &AtomicBool::new(false)).unwrap();
    f.projection.rebuild(Tier::Cold, &AtomicBool::new(false)).unwrap();
}

#[test]
fn a_two_word_name_finds_the_message_before_entries_that_know_one_word() {
    let mut f = Fixture::new();
    for _ in 0..12 {
        f.add("Pi", "tool", "2026-10-26T00:00:00Z", 1., 0.99, "professional");
    }
    searchable(&f);
    // Captured after the index was built: no vector and no extraction yet.
    say(&f, "copy", "roaming", "native_record", "Can we enable Pi Roam for travel?");
    let message = say(&f, "said", "roaming", "user", "Can we enable Pi Roam for travel?");
    for effort in ["normal", "deep"] {
        for limit in [1, 2, 5, 10] {
            let rows = ask(&f, "Pi Roam", effort, limit);
            assert_eq!(rows[0]["episode_id"], message, "{effort} limit {limit}");
            assert!(rows.len() <= limit);
        }
    }
}

#[test]
fn messages_use_only_the_last_places_of_a_result_full_of_memories() {
    let mut f = Fixture::new();
    let nodes: Vec<_> = (0..12).map(|i| {
        f.add(&format!("The orchard gate opens at hour {i}"), "knowledge", "2026-10-26T00:00:00Z", 0.6,
            0.95 - i as f32 / 100., "personal")
    }).collect();
    searchable(&f);
    let message = say(&f, "said", "chat", "user", "remind me when the orchard gate opens, I always forget");
    // Raw copies and other people's words in the same chat take no place of their own.
    for i in 0..5 {
        say(&f, &format!("copy{i}"), "chat", "native_record", "when the orchard gate opens");
        say(&f, &format!("echo{i}"), "chat", "assistant", &format!("orchard gate, note {i}"));
    }
    let rows = ask(&f, "remind me when the orchard gate opens", "normal", 10);
    let raw: Vec<usize> = (0..rows.len()).filter(|i| rows[*i]["tier"] == "raw").collect();
    assert_eq!(rows.iter().take(7).map(key).collect::<Vec<_>>(), nodes[..7].iter().collect::<Vec<_>>());
    assert!(!raw.is_empty() && raw.iter().all(|i| *i >= 7), "{raw:?}");
    assert_eq!(rows[raw[0]]["episode_id"], message);
}

#[test]
fn a_quoted_message_is_found_behind_newer_ones_with_the_same_common_words() {
    let f = Fixture::new();
    let message = say(&f, "said", "old chat", "user", "save them to the project's working folder for now");
    for i in 0..400 {
        say(&f, &format!("new{i}"), &format!("new{i}"), "assistant",
            &format!("the project {i} is working for them now; I save to a folder when asked, {}", "and more ".repeat(20)));
    }
    searchable(&f);
    let rows = ask(&f, "save them to the project's working folder", "normal", 10);
    assert_eq!(rows[0]["episode_id"], message);
    // The question itself, captured a moment ago, is not an answer to it.
    let asked = say(&f, "asked", "this chat", "user", "Save them to the project's working folder");
    let rows = ask(&f, "save them to the project's working folder", "normal", 10);
    assert_eq!(rows[0]["episode_id"], message);
    assert!(rows.iter().all(|row| row["episode_id"] != asked), "{asked} {rows:?}");
}

#[test]
fn places_of_messages_that_memories_already_cite_go_to_the_next_memories() {
    let mut f = Fixture::new();
    // Only the messages behind the three best memories hold every word of the question.
    let nodes: Vec<_> = (0..12).map(|i| {
        let who = if i < 3 { "for visitors" } else { "for staff" };
        f.add(&format!("The orchard gate opens at hour {i} {who}"), "knowledge", "2026-10-26T00:00:00Z", 0.6,
            0.95 - i as f32 / 100., "personal")
    }).collect();
    searchable(&f);
    let question = "the orchard gate opens at hour for visitors";
    for limit in [10, 12, 5, 1] {
        let rows = ask(&f, question, "normal", limit);
        assert_eq!(rows.iter().map(key).collect::<Vec<_>>(), nodes[..limit].iter().collect::<Vec<_>>(), "limit {limit}");
    }
    // A message no memory cites still has its place, and the rest is full.
    let message = say(&f, "said", "chat", "user", "remind me at which hour the orchard gate opens for visitors");
    let rows = ask(&f, question, "normal", 10);
    assert_eq!(rows.iter().take(9).map(key).collect::<Vec<_>>(), nodes[..9].iter().collect::<Vec<_>>());
    assert_eq!((rows.len(), &rows[9]["episode_id"]), (10, &json!(message)));
}

#[test]
fn a_long_question_is_not_its_own_answer() {
    let question = format!("Where did we leave the drying racks {}and who has the key", "after the long rainy week in the old kiln shed ".repeat(8));
    assert!(question.chars().count() > 300);
    for indexed in [true, false] {
        let f = Fixture::new();
        let answer = raw_point(&f, "answer", ("synthetic", "user", "The drying racks are behind the kiln shed"), json!({}), 0.9, -1).episode;
        let asked = if indexed {
            raw_point(&f, "asked", ("synthetic", "user", &question), json!({}), 0.99, -2).episode
        } else {
            say(&f, "asked", "this chat", "user", &question)
        };
        searchable(&f);
        for effort in ["normal", "deep"] {
            let rows = ask(&f, &question, effort, 10);
            assert_eq!(rows[0]["episode_id"], answer, "indexed {indexed} {effort}");
            assert!(rows.iter().all(|row| row["episode_id"] != asked), "indexed {indexed} {effort}: {rows:?}");
        }
    }
}

/// One message of a long chat, with a passage vector this near to the question when `cosine` is given.
fn chat(f: &Fixture, event: &str, kind: &str, text: &str, eligible: bool, cosine: Option<f32>, seq: i64) -> String {
    let metadata = if eligible { json!({}) } else { json!({"evidence_eligible":false}) };
    let id = f.store.capture(serde_json::from_value(json!({
        "source":"native:synthetic:claude", "event_id":event, "conversation_id":"long chat",
        "kind":kind, "text":text, "metadata":metadata
    })).unwrap()).unwrap().id;
    if let Some(cosine) = cosine {
        let mut vector = [0.; 768];
        vector[0] = cosine;
        vector[1] = (1. - cosine * cosine).sqrt();
        f.store.write(|tx| {
            tx.sql().execute("INSERT INTO episode_chunks VALUES(?,?,0,?)", params![event, id, text.chars().count() as i64])?;
            tx.put_vector(&VectorWrite { seq, target: event.into(), kind: VectorKind::Episode, version: 1, current: true,
                tier: Tier::Cold, embedding: F32Blob::from_values(&vector)? })?;
            Ok(())
        }).unwrap();
    }
    id
}

#[test]
fn an_original_statement_wins_over_what_repeats_it_later_in_its_chat() {
    let said = "I keep an eye on Pi Roam, check whether the kiln updates matter for us";
    let summary = format!("This session is being continued from a previous conversation that ran out of context. The user said: {said}");
    let tool = format!("[{{\"type\":\"tool_use\",\"input\":{{\"command\":\"echo {said}\"}}}}]");
    let reply = format!("You wrote \"{said}\", so I checked it");
    // Found by its words alone, and then also when every message has its vector and the
    // repeats are nearer to the question than the original.
    for vectors in [false, true] {
        let f = Fixture::new();
        let near = |cosine: f32| vectors.then_some(cosine);
        let thinking = format!("[{{\"type\":\"thinking\",\"thinking\":\"They will say: {said}\"}}]");
        chat(&f, "thinking", "assistant", &thinking, true, near(0.96), -9);
        let original = chat(&f, "original", "user", said, true, near(0.90), -1);
        for i in 0..150 {
            chat(&f, &format!("call{i}"), "assistant", &tool, false, None, 0);
            chat(&f, &format!("output{i}"), "tool", said, false, None, 0);
        }
        chat(&f, "reply", "assistant", &reply, true, near(0.91), -2);
        for i in 0..3 {
            chat(&f, &format!("summary{i}"), "user", &summary, true, near(0.95), -3 - i);
        }
        searchable(&f);
        for query in ["Pi Roam", "check whether the kiln updates matter for us", "do those updates of the oven concern our work"] {
            let rows = ask(&f, query, "normal", 10);
            let shown: Vec<_> = rows.iter().filter(|row| row["conversation_id"] == "long chat").collect();
            if vectors || !query.starts_with("do those") {
                assert_eq!(shown[0]["episode_id"], original, "vectors {vectors} {query}: {shown:?}");
            }
        }
    }
    // What was said and is near counts more than a summary that alone holds the words.
    let f = Fixture::new();
    let near = chat(&f, "near", "user", "Tell me if the oven firmware matters here", true, Some(0.93), 0);
    chat(&f, "summary", "user", &summary, true, Some(0.95), -1);
    searchable(&f);
    for query in ["Pi Roam", "check whether the kiln updates matter for us"] {
        let rows = ask(&f, query, "normal", 10);
        let shown: Vec<_> = rows.iter().filter(|row| row["conversation_id"] == "long chat").collect();
        assert_eq!(shown[0]["episode_id"], near, "{query}: {shown:?}");
    }
    // A summary is still better than nothing when it alone holds the words.
    let f = Fixture::new();
    let alone = chat(&f, "summary", "user", &summary, true, None, 0);
    searchable(&f);
    assert_eq!(ask(&f, "Pi Roam", "normal", 10)[0]["episode_id"], alone);
}

#[test]
fn words_searched_beside_the_recall_name_messages_that_the_cut_checks_again() {
    let f = Fixture::new();
    let kept = say(&f, "kept", "one chat", "user", "the walnut shelf goes in the hallway");
    let dropped = say(&f, "dropped", "other chat", "user", "walnut shelf again: hallway or kitchen?");
    searchable(&f);
    let request = RecallRequest { query: "walnut shelf hallway".into(), limit: 10, ..Default::default() };
    let mut vector = [0.; 768];
    vector[0] = 1.;
    let score = |docs: &[&str], _: Instant| Ok(vec![-2.; docs.len()]);
    let run = |search: Duration, between: &dyn Fn()| {
        let deadline = Instant::now() + Duration::from_secs(10);
        let timings = RecallTimings::default();
        let rows = std::thread::scope(|scope| {
            let said = scope.spawn(|| messages::Said::ahead(&f.store, &request, Instant::now() + search));
            while !said.is_finished() {
                std::thread::yield_now();
            }
            between();
            let ahead = Ahead { said: Some(said).into(), ..Default::default() };
            Retrieval::passes_with(&f.projection, &request, &vector, ahead, deadline, &score, &timings).unwrap()
        });
        let ids: HashSet<String> = rows.iter().map(|row| row["episode_id"].as_str().unwrap().to_owned()).collect();
        (ids, timings.status())
    };
    let both = HashSet::from([kept.clone(), dropped.clone()]);
    assert_eq!(run(Duration::from_secs(5), &|| ()), (both, "complete"));
    // A search without time to end says so.
    assert_eq!(run(Duration::ZERO, &|| ()).1, "archive_incomplete");
    // Forgotten after the search saw it.
    let forget = || {
        f.store.write(|tx| {
            tx.sql().execute("INSERT INTO forgotten_sources VALUES('native:synthetic:pi','dropped',?,'fixture')", [&dropped])?;
            tx.touch_source("native:synthetic:pi", "dropped")?;
            Ok(())
        }).unwrap();
    };
    assert_eq!(run(Duration::from_secs(5), &forget), (HashSet::from([kept]), "complete"));
}
