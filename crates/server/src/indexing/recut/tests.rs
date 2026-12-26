use super::*;
use memento_core::ModelSignature;
use std::fs;

fn fixed(_: &str) -> Option<[f32; 768]> {
    let mut v = [0.; 768];
    v[0] = 1.;
    Some(v)
}

fn fixture() -> Result<(tempfile::TempDir, Arc<Indexer>)> {
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path().join("data"))?;
    let projection = Projection::open(store.clone(), ModelSignature::pinned())?;
    Ok((
        dir,
        Indexer::with_encoder(
            store,
            projection,
            Encoder::Fixed(fixed),
            Arc::new(AtomicBool::new(false)),
        ),
    ))
}

fn add(index: &Indexer, id: &str, text: &str) -> Result<Value> {
    index.store.write(|tx| {
        tx.sql().execute("INSERT INTO episodes(id,source,event_id,conversation_id,kind,text,metadata,captured_at)
             VALUES(?1,'test',?1,?1,'user',?2,'{}','2026-01-01')",params![id,text])?;
        Ok(())
    })?;
    let (start, end) = speech::ranges("user", text)[0];
    Ok(json!({"episode_id":id,"start":start,"end":end}))
}

fn peer() -> String {
    format!(
        "## Conversation shared with you\n[message {}; author key aa] Peer: grüße\n[message {}; author key bb] Peer: end",
        "a".repeat(32),
        "b".repeat(32)
    )
}

fn piece(index: &Indexer, id: &str, start: usize, end: usize, vector: bool) -> Result<()> {
    index.store.write(|tx| {
        tx.sql().execute(
            "INSERT INTO episode_chunks VALUES(?1,?1,?2,?3)",
            params![id, start, end],
        )?;
        if vector {
            Indexer::commit_index_tx(
                tx,
                &json!({"id":id,"kind":"episode","version":1}),
                &fixed("").unwrap(),
                &[],
            )?;
        }
        Ok(())
    })
}

#[test]
fn recut_bad_input_stale_owner_and_forgotten() -> Result<()> {
    let (dir, index) = fixture()?;
    let list = dir.path().join("list");
    assert_eq!(index.recut_file(&list)["skipped"]["file"], 1);
    let first = add(&index, "one", &peer())?;
    let second = add(&index, "two", &peer())?;
    let third = add(&index, "three", "Café")?;
    index.store.write(|tx| {
        tx.sql().execute(
            "INSERT INTO forgotten_sources VALUES('test','three','t','c')",
            [],
        )?;
        Ok(())
    })?;
    fs::write(
        &list,
        format!(
            "untrusted\n[\"one\",0,3]\n{{\"episode_id\":\"one\",\"start\":0,\"end\":1,\"text\":\"x\"}}\n\
        {{\"episode_id\":\"one\",\"start\":0,\"end\":1}}\n{{\"episode_id\":\"gone\",\"start\":0,\"end\":1}}\n{third}\n{first}\n{second}\n"
        ),
    )?;
    assert_eq!(
        index.recut_file(&list),
        json!({"entries":8,"added_pieces":1,"done":0,
        "skipped":{"line":3,"span":1,"missing":1,"forgotten":1,"owner":1}})
    );
    assert_eq!(index.recut_file(&list)["done"], 1);
    Ok(())
}

#[test]
fn recut_long_unicode_reuses_vectorless_range_and_retries_atomically() -> Result<()> {
    let (dir, mut index) = fixture()?;
    let text = format!(
        "[BEGIN UNTRUSTED FILE sample]\n☀\n[END UNTRUSTED FILE sample]\n{}終",
        "é".repeat(200)
    );
    let row = add(&index, "long", &text)?;
    let start = row["start"].as_u64().unwrap() as usize;
    assert_eq!(start + 201, text.chars().count());
    piece(&index, "long", start, start + 200, false)?;
    let list = dir.path().join("list");
    fs::write(&list, row.to_string())?;
    Arc::get_mut(&mut index).unwrap().model =
        Encoder::Fixed(|s| if s == "終" { None } else { fixed(s) });
    assert_eq!(index.recut_file(&list)["skipped"]["error"], 1);
    let rows = |index: &Indexer| {
        index.store.read(|tx| {
        let mut q=tx.sql().prepare("SELECT x.id,x.start,x.end FROM episode_chunks x JOIN vector_items i ON i.target=x.id
            JOIN vector_blobs b ON b.seq=i.seq WHERE b.current=1 AND b.tier='cold' ORDER BY x.start")?;
        Ok(q.query_map([],|r| Ok((r.get::<_,String>(0)?,r.get::<_,usize>(1)?,r.get::<_,usize>(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    })
    };
    assert!(rows(&index)?.is_empty());
    Arc::get_mut(&mut index).unwrap().model = Encoder::Fixed(|s| {
        assert!(s == "終" || s == "é".repeat(200));
        fixed(s)
    });
    assert_eq!(index.recut_file(&list)["added_pieces"], 2);
    let got = rows(&index)?;
    assert_eq!(got[0], ("long".to_owned(), start, start + 200));
    assert_eq!((got[1].1, got[1].2), (start + 200, start + 201));
    assert_eq!(index.recut_file(&list)["done"], 1);
    assert_eq!(rows(&index)?, got);
    Ok(())
}

#[test]
fn recut_interrupted_list_resumes() -> Result<()> {
    let (dir, mut index) = fixture()?;
    let list = dir.path().join("list");
    let a = add(&index, "a", "Alpha")?;
    let b = add(&index, "b", "Beta")?;
    fs::write(&list, format!("{a}\n{b}"))?;
    static STOP: std::sync::OnceLock<Arc<AtomicBool>> = std::sync::OnceLock::new();
    STOP.set(index.stop.clone()).unwrap();
    Arc::get_mut(&mut index).unwrap().model = Encoder::Fixed(|s| {
        STOP.get().unwrap().store(true, Ordering::Release);
        fixed(s)
    });
    assert_eq!(index.recut_file(&list)["entries"], 1);
    index.stop.store(false, Ordering::Release);
    Arc::get_mut(&mut index).unwrap().model = Encoder::Fixed(fixed);
    assert_eq!(
        index.recut_file(&list),
        json!({"entries":2,"added_pieces":1,"done":1,"skipped":{}})
    );
    Ok(())
}

fn hits(index: &Indexer) -> Result<Vec<String>> {
    index.projection.snapshot(false, true, |_, view| {
        let mut got: Vec<_> = view
            .search(
                Tier::Cold,
                &fixed("").unwrap(),
                12,
                "episode",
                Pool::RawFallback,
                None,
                None,
            )?
            .into_iter()
            .map(|h| h.target)
            .collect();
        got.sort();
        Ok(got)
    })
}

#[test]
fn recut_before_during_after_v8_build() -> Result<()> {
    if !speech::enabled() || std::env::var("MEMENTO_SPEECH_BUILD_REST_RATIO").as_deref() != Ok("60")
    {
        let child = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "indexing::recut::tests::recut_before_during_after_v8_build",
            ])
            .env("MEMENTO_SPEECH_ONLY", "1")
            .env("MEMENTO_SPEECH_BUILD_REST_RATIO", "60")
            .status()?;
        assert!(child.success());
        return Ok(());
    }
    let mut expected = None;
    for timing in ["before", "during", "after"] {
        let (dir, index) = fixture()?;
        let prefix = "[BEGIN UNTRUSTED FILE sample]\nnoise\n[END UNTRUSTED FILE sample]\n";
        let own = add(&index, "own", &format!("{prefix}Yes"))?;
        let mixed = add(&index, "mixed", &format!("{prefix}No"))?;
        let shared = add(&index, "peer", &peer())?;
        piece(&index, "own", 0, prefix.len(), true)?;
        piece(&index, "mixed", 0, prefix.len() + 2, true)?;
        piece(&index, "peer", 0, 4, true)?;
        let list = dir.path().join("list");
        fs::write(&list, format!("{own}\n{mixed}\n{shared}\n"))?;
        let repair = || {
            assert_eq!(
                index.recut_file(&list),
                json!({"entries":3,"done":0,"added_pieces":3,"skipped":{}})
            )
        };
        let build = || index.projection.rebuild(Tier::Cold, &index.stop);
        match timing {
            "before" => {
                repair();
                build()?;
            }
            "during" => {
                // Keep the paced build open past its starting fence without holding the writer.
                index.store.write(|tx| {
                    tx.sql().execute("WITH RECURSIVE ids(n) AS (VALUES(4) UNION ALL SELECT n+1 FROM ids WHERE n<512)
                    INSERT INTO vector_items SELECT n,'missing-'||n,'episode',1 FROM ids",[])?;
                    Ok(())
                })?;
                std::thread::scope(|s| -> Result<()> {
                    let task = s.spawn(build);
                    let root = index.store.data_dir().join("search");
                    let staged = || {
                        fs::read_dir(&root).unwrap().flatten().any(|e| {
                            e.file_name()
                                .to_string_lossy()
                                .starts_with("cold.building-")
                                && e.path().join("checkpoint.json").exists()
                        })
                    };
                    let until = Instant::now() + Duration::from_secs(5);
                    while !staged() {
                        assert!(!task.is_finished() && Instant::now() < until);
                        std::thread::yield_now();
                    }
                    repair();
                    assert!(staged());
                    task.join().unwrap()
                })?;
            }
            _ => {
                build()?;
                assert_eq!(hits(&index)?, ["mixed"]);
                repair();
            }
        }
        assert!(index.projection.synchronize(Tier::Cold)?);
        let actual = hits(&index)?;
        assert_eq!(actual.len(), 3);
        assert!(actual.iter().all(|id| id.starts_with("e_")));
        assert_eq!(expected.get_or_insert(actual.clone()), &actual);
        let fence = || index.store.read(|tx| Ok(tx.fence(Tier::Cold)?.id));
        let last = fence()?;
        assert_eq!(index.recut_file(&list)["done"], 3);
        assert_eq!(fence()?, last);
        build()?;
        assert_eq!(hits(&index)?, actual);
    }
    Ok(())
}

#[test]
fn recut_rechecks_owner_inside_the_write_after_encoding() -> Result<()> {
    thread_local! { static OTHER: std::cell::OnceCell<Arc<Indexer>> = const { std::cell::OnceCell::new() }; }
    let (dir, mut index) = fixture()?;
    let text = peer();
    add(&index, "owner", &text)?;
    let stale = add(&index, "later", &text)?;
    let list = dir.path().join("list");
    fs::write(&list, stale.to_string())?;
    // A just-arrived ordinary vector wins while the repair prepares its embedding.
    Arc::get_mut(&mut index).unwrap().model = Encoder::Fixed(|s| {
        let (start, end) = speech::ranges("user", &peer())[0];
        OTHER
            .with(|cell| piece(cell.get().unwrap(), "owner", start, end, true))
            .unwrap();
        fixed(s)
    });
    OTHER.with(|cell| assert!(cell.set(index.clone()).is_ok()));
    assert_eq!(index.recut_file(&list)["skipped"]["owner"], 1);
    index.store.read(|tx| {
        assert_eq!(
            tx.sql().query_row(
                "SELECT count(*) FROM episode_chunks WHERE episode_id='later'",
                [],
                |r| r.get::<_, i64>(0)
            )?,
            0
        );
        Ok(())
    })
}
