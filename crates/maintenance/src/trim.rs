//! Offline only. The source is never opened for writing. Build a fresh native
//! store so neither free pages nor a stale search checkpoint follow the copy.
use crate::{binding, copy_verified, fs_safe, portable, quote};
use memento_core::{Error, Result, Store};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::{fs, os::unix::fs::DirBuilderExt, path::Path};

fn number(db: &Connection, sql: &str) -> Result<i64> {
    Ok(db.query_row(sql, [], |r| r.get(0))?)
}

fn measure(db: &Connection) -> Result<Value> {
    let mut q = db.prepare("SELECT kind,count(*),sum(length(CAST(text AS BLOB))) FROM episodes GROUP BY kind ORDER BY kind")?;
    let groups = q.query_map([], |r| Ok(json!({
        "kind":r.get::<_,String>(0)?, "rows":r.get::<_,i64>(1)?, "inline_text_bytes":r.get::<_,i64>(2)?
    })))?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(json!({
        "database_bytes":number(db,"PRAGMA page_count")? * number(db,"PRAGMA page_size")?,
        "episodes":groups,
        "compressed_payload_bytes":number(db,"SELECT coalesce(sum(length(data)),0) FROM raw_frames")?,
        "vector_payload_bytes":number(db,"SELECT count(*)*3072 FROM vector_blobs")?,
        "raw_artifact_bytes":number(db,"SELECT coalesce(sum(size),0) FROM blobs WHERE mime='application/x-memento-raw-run'")?
    }))
}

fn columns(db: &Connection, schema: &str, name: &str) -> Result<Vec<String>> {
    let mut q = db.prepare(&format!("PRAGMA {schema}.table_info({})", quote(name)))?;
    Ok(q.query_map([], |r| r.get(1))?
        .collect::<rusqlite::Result<_>>()?)
}

// Pins include old versions, undecided work, reviews, user-visible chunk
// handles and the high water mark. The latter prevents reuse of sequence IDs.
const SELECT_HISTORY: &str = r#"
CREATE TEMP TABLE pin(id TEXT PRIMARY KEY) WITHOUT ROWID;
INSERT OR IGNORE INTO pin SELECT episode_id FROM src.graph_evidence;
INSERT OR IGNORE INTO pin SELECT episode_id FROM src.extraction_runs;
INSERT OR IGNORE INTO pin SELECT episode_id FROM src.captured_media_refs;
INSERT OR IGNORE INTO pin SELECT c.episode_id FROM src.episode_chunks c JOIN src.node_stats n ON n.node_id=c.id;
INSERT OR IGNORE INTO pin SELECT id FROM src.episodes ORDER BY seq DESC LIMIT 1;
INSERT OR IGNORE INTO pin SELECT e.id FROM src.episodes e JOIN src.forgotten_sources f
  ON e.source=f.source AND e.event_id=f.event_id;
INSERT OR IGNORE INTO pin SELECT j.atom FROM src.review_proposals p,json_tree(p.command) j WHERE j.key='episode_id';
INSERT OR IGNORE INTO pin SELECT j.atom FROM src.jobs w,json_tree(w.payload) j
  WHERE w.state IN ('pending','leased','failed') AND j.key='episode_id';
INSERT OR IGNORE INTO pin SELECT j.atom FROM src.jobs w,json_tree(w.context) j
  WHERE w.state IN ('pending','leased','failed') AND j.key='episode_id';
INSERT OR IGNORE INTO pin SELECT j.atom FROM src.graph_commits c,json_tree(c.request) j WHERE j.key='episode_id';
INSERT OR IGNORE INTO pin SELECT (SELECT id FROM src.episodes e WHERE e.source=p.source
  AND e.conversation_id=p.conversation_id AND e.seq>p.seq ORDER BY seq LIMIT 1)
  FROM src.processing_progress p WHERE p.offset>0;
INSERT OR IGNORE INTO pin SELECT (SELECT id FROM src.episodes e WHERE e.source=p.source
  AND e.conversation_id=p.conversation_id AND e.seq>p.live_seq ORDER BY seq LIMIT 1)
  FROM src.historical_parking p WHERE p.live_offset>0;
CREATE TEMP TABLE omit(seq INTEGER PRIMARY KEY);
INSERT INTO omit SELECT seq FROM src.episodes e WHERE source GLOB 'native:*' AND
 (kind IN ('native_record','native_live_record','tool','developer') OR
  (kind='native_hook' AND json_type(metadata,'$.exposure') IS NULL) OR
  json_type(metadata,'$.native_context_kinds') IS NOT NULL)
 AND id NOT IN pin;
CREATE TEMP TABLE edits(seq INTEGER PRIMARY KEY, text TEXT NOT NULL, metadata TEXT NOT NULL);
-- Old bridges uploaded conversation and envelope lanes independently. Match
-- only a unique, single-part envelope for the same device, chat and event.
CREATE TEMP TABLE envelopes(source TEXT, chat TEXT, native_id TEXT, id TEXT,
  PRIMARY KEY(source,chat,native_id)) WITHOUT ROWID;
INSERT OR IGNORE INTO envelopes(source,chat,native_id)
  SELECT source,conversation_id,json_extract(metadata,'$.native_id') FROM src.episodes
  WHERE source GLOB 'native:*' AND kind='assistant' AND substr(text,1,1)='['
    AND coalesce(json_extract(metadata,'$.evidence_eligible'),1)<>0 AND id NOT IN pin;
INSERT INTO envelopes(source,chat,native_id,id)
  SELECT r.source,r.conversation_id,j.native_id,r.id FROM src.episodes r CROSS JOIN envelopes j
  WHERE r.kind='native_record' AND r.source=j.source AND r.conversation_id=j.chat
    AND json_extract(r.metadata,'$.native_id')=j.native_id
  ON CONFLICT(source,chat,native_id) DO UPDATE SET id=CASE WHEN id IS NULL THEN excluded.id ELSE '' END;
"#;

fn select_history(db: &Connection, src: &Connection, data: &Path) -> Result<()> {
    db.execute_batch(SELECT_HISTORY)?;
    // Older clients flattened structured turns into JSON. A string that
    // merely looks like JSON is still dialogue. Require a tagged call or
    // corroborate the original block array in the native journal envelope.
    let mut q = db.prepare("SELECT seq,text,metadata FROM src.episodes WHERE source GLOB 'native:*' AND kind='assistant'
        AND raw_frame IS NULL AND text_runs IS NULL AND id NOT IN pin
        AND coalesce(json_extract(metadata,'$.chunk_count'),'0000000001')='0000000001'
        AND (json_extract(metadata,'$.evidence_eligible')=0 OR substr(text,1,1)='[')")?;
    let mut rows = q.query([])?;
    let mut raw = db.prepare("SELECT j.id FROM src.episodes e JOIN envelopes j
        ON e.source=j.source AND e.conversation_id=j.chat AND json_extract(e.metadata,'$.native_id')=j.native_id
        JOIN src.episodes r ON r.id=j.id WHERE e.seq=? AND r.text_runs IS NULL AND j.id<>''")?;
    let mut omit = db.prepare("INSERT OR IGNORE INTO omit VALUES(?)")?;
    let mut edit = db.prepare("INSERT INTO edits VALUES(?,?,?)")?;
    while let Some(row) = rows.next()? {
        let seq: i64 = row.get(0)?;
        let text: String = row.get(1)?;
        let mut meta: Value = serde_json::from_str(&row.get::<_, String>(2)?)?;
        let call = meta["evidence_eligible"] == false;
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if call
            && matches!(
                value["type"].as_str(),
                Some("function_call" | "custom_tool_call")
            )
        {
            omit.execute([seq])?;
            continue;
        }
        let Some(blocks) = value.as_array() else {
            continue;
        };
        if !call {
            if !blocks.iter().any(|b| {
                matches!(
                    b["type"].as_str(),
                    Some("thinking" | "redacted_thinking" | "reasoning")
                )
            }) {
                continue;
            }
            let mut found = raw.query([seq])?;
            let Some(record) = found.next()? else {
                continue;
            };
            let Some(original) =
                memento_core::raw::read_original(src, data, &record.get::<_, String>(0)?)?
            else {
                continue;
            };
            let Ok(native) = serde_json::from_str::<Value>(&original) else {
                continue;
            };
            if ![&native["message"], &native["payload"], &native]
                .iter()
                .any(|m| m["role"] == "assistant" && m["content"] == value)
            {
                continue;
            }
        }
        let Some(words) = memento_core::capture::spoken_blocks(blocks) else {
            continue;
        };
        if words.is_empty() {
            omit.execute([seq])?;
        } else {
            meta.as_object_mut()
                .ok_or(Error::Validation("Invalid message metadata"))?
                .remove("evidence_eligible");
            edit.execute(rusqlite::params![
                seq,
                words,
                memento_core::canonical::canonical_compact_json(&meta)?
            ])?;
        }
    }
    db.execute_batch("CREATE TEMP TABLE old_chunks(id TEXT PRIMARY KEY) WITHOUT ROWID;
        INSERT INTO old_chunks SELECT c.id FROM src.episode_chunks c JOIN src.episodes e ON c.episode_id=e.id
        WHERE e.seq IN omit OR e.seq IN (SELECT seq FROM edits);
        CREATE TEMP TABLE old_vectors(seq INTEGER PRIMARY KEY);
        INSERT INTO old_vectors SELECT seq FROM src.vector_items WHERE kind='episode' AND target IN old_chunks;")?;
    Ok(())
}

fn populate(db: &Connection) -> Result<()> {
    // Only the brand-new destination has its insert triggers suspended while
    // authoritative rows and their existing IDs are copied together.
    let triggers = db
        .prepare("SELECT name,sql FROM main.sqlite_schema WHERE type='trigger'")?
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (name, _) in &triggers {
        db.execute_batch(&format!("DROP TRIGGER main.{}", quote(name)))?;
    }
    let mut q = db.prepare("PRAGMA src.table_list")?;
    let tables = q
        .query_map([], |r| Ok((r.get::<_, String>(1)?, r.get::<_, String>(2)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (table, kind) in tables {
        if !matches!(kind.as_str(), "table" | "virtual") || table.starts_with("sqlite_") {
            continue;
        }
        let filter = match table.as_str() {
            "episodes_fts" | "runtime_state" | "projection_ack" | "projection_events" => continue,
            "episodes" => " WHERE seq NOT IN omit",
            "raw_frames" => {
                " WHERE id IN (SELECT json_extract(j.value,'$[0]') FROM src.episodes e,json_each(e.raw_frame) j WHERE e.raw_frame IS NOT NULL AND e.seq NOT IN omit)"
            }
            "episode_chunks" => " WHERE id NOT IN old_chunks",
            "vector_items" | "vector_blobs" => " WHERE seq NOT IN old_vectors",
            "index_failures" => " WHERE target NOT IN old_chunks",
            _ => "",
        };
        let mut names = columns(db, "src", &table)?;
        let mut target = columns(db, "main", &table)?;
        names.sort();
        target.sort();
        if names.is_empty() || names != target {
            return Err(Error::Validation(
                "Unsupported source table or columns; upgrade the offline copy first",
            ));
        }
        let cols = names.iter().map(|s| quote(s)).collect::<Vec<_>>().join(",");
        // Never put discarded blocks into destination pages, even transiently.
        let values = names
            .iter()
            .map(|field| {
                let col = quote(field);
                if table == "episodes" && matches!(field.as_str(), "text" | "metadata") {
                    format!(
                        "coalesce((SELECT {col} FROM edits WHERE edits.seq=episodes.seq),{col})"
                    )
                } else {
                    col
                }
            })
            .collect::<Vec<_>>()
            .join(",");
        let name = quote(&table);
        db.execute_batch(&format!("DELETE FROM main.{name}; INSERT INTO main.{name}(rowid,{cols}) SELECT rowid,{values} FROM src.{name}{filter} ORDER BY rowid"))?;
        if filter.is_empty()
            && crate::digest_rows(db, "src", &table, &names)?
                != crate::digest_rows(db, "main", &table, &names)?
        {
            return Err(Error::Unavailable("Copied history failed validation"));
        }
    }
    db.execute_batch("UPDATE main.runtime_state SET generation=(SELECT generation FROM src.runtime_state);
        INSERT INTO main.episodes_fts(rowid,text) SELECT seq,text FROM main.episodes WHERE
        kind NOT IN ('native_record','native_live_record','native_hook') AND
        coalesce(json_extract(metadata,'$.extraction_mode'),'message')<>'skip' AND
        (source NOT GLOB 'native:*' OR (kind<>'tool' AND coalesce(json_extract(metadata,'$.evidence_eligible'),1)<>0));")?;
    for (_, ddl) in triggers {
        db.execute_batch(&ddl)?;
    }
    if number(db,"SELECT EXISTS(SELECT 1 FROM main.graph_evidence g LEFT JOIN main.episodes e ON e.id=g.episode_id WHERE e.id IS NULL)
        OR EXISTS(SELECT 1 FROM main.captured_media_refs r LEFT JOIN main.episodes e ON e.id=r.episode_id WHERE e.id IS NULL)
        OR EXISTS(SELECT 1 FROM main.episode_chunks c LEFT JOIN main.episodes e ON e.id=c.episode_id WHERE e.id IS NULL)
        OR (SELECT count(*) FROM main.episodes)+(SELECT count(*) FROM omit)<>(SELECT count(*) FROM src.episodes)")? !=0 {
        return Err(Error::Unavailable("Missing retained episode"));
    }
    Ok(())
}

/// No destination = offline inventory only. Use the same checkpoint, private
/// staging, original binding and full verification rules as native restore.
pub fn run(data: &Path, destination: Option<&Path>) -> Result<Value> {
    let data = fs_safe::private_dir(data)?;
    let lock = data.join("writer.lock");
    let _lease = if lock.try_exists()? {
        let f = fs_safe::regular(&lock)?;
        f.try_lock_shared()
            .map_err(|_| Error::Conflict("Source has an active writer"))?;
        Some(f)
    } else {
        None
    };
    for name in ["memory.sqlite-wal", "memory.sqlite-journal"] {
        let path = data.join(name);
        if path.try_exists()? && fs_safe::regular(&path)?.metadata()?.len() > 0 {
            return Err(Error::Conflict("Use a checkpointed offline snapshot"));
        }
    }
    let file = data.join("memory.sqlite");
    fs_safe::regular(&file)?;
    let uri = crate::source_uri(&file);
    let src = Connection::open_with_flags(
        &uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )?;
    let header = portable::header(&src)?;
    if header != 5 {
        return Err(Error::UnsupportedHeader(header));
    }
    let before = measure(&src)?;
    let Some(destination) = destination else {
        return Ok(before);
    };
    let dest = fs_safe::plain(destination)?;
    let parent = dest
        .parent()
        .ok_or(Error::Validation("Destination requires a private parent"))?;
    if dest.starts_with(&data) || dest.try_exists()? {
        return Err(Error::Conflict("Use a new destination outside source"));
    }
    let publish = fs_safe::Destination::inspect(&dest)?;
    let stage = fs_safe::Stage::new(parent, "dialogue")?;
    let dir = &stage.0;
    let source_hash = crate::hash_file(&file)?;
    let bindings = binding::read_binding(&data)?;
    for blob in portable::registered(&src)? {
        if blob.remote.is_some() {
            if bindings.is_none() {
                return Err(Error::Validation("Missing original Drive binding"));
            }
            continue;
        }
        let path = portable::blob_name(&blob.sha);
        let original = fs_safe::plain(&data.join(&path))?;
        let out = dir.join(path);
        let folder = out.parent().unwrap();
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(folder)?;
        copy_verified(&original, &out, &blob.sha, blob.size)?;
        fs_safe::sync_dir(folder)?;
    }
    if let Some(binding) = bindings {
        fs_safe::atomic_private(
            &dir.join("drive-binding.json"),
            &serde_json::to_vec(&binding)?,
        )?;
    }
    drop(Store::open(dir)?);
    let database = dir.join("memory.sqlite");
    let mut db = Connection::open(&database)?;
    db.execute_batch(
        "PRAGMA journal_mode=DELETE; PRAGMA temp_store=FILE; PRAGMA synchronous=FULL;",
    )?;
    db.execute("ATTACH DATABASE ? AS src", [&uri])?;
    if unsafe { rusqlite::ffi::sqlite3_db_readonly(db.handle(), c"src".as_ptr()) } != 1 {
        return Err(Error::Unavailable("Source attachment is not read-only"));
    }
    let tx = db.transaction()?;
    select_history(&tx, &src, &data)?;
    populate(&tx)?;
    let omitted = number(&tx, "SELECT count(*) FROM omit")?;
    let rewritten = number(&tx, "SELECT count(*) FROM edits")?;
    tx.commit()?;
    drop(db);
    let check = portable::open_read(&database)?;
    portable::validate_native(&check, dir)?;
    let after = measure(&check)?;
    drop(check);
    if crate::hash_file(&file)? != source_hash {
        return Err(Error::Conflict("Offline source changed"));
    }
    fs_safe::sync_dir(dir)?;
    publish.publish(dir, &dest)?;
    Ok(json!({"before":before,"after":after,"omitted":omitted,"rewritten":rewritten}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    #[test]
    fn smaller_copy_preserves_citations_blobs_dialogue_and_sequence() -> Result<()> {
        let root = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let src = root.path().join("old");
        let dst = root.path().join("new");
        let store = Store::open(&src)?;
        let add = |id: &str, kind: &str, text: &str, metadata: Value| -> Result<String> {
            Ok(store
                .capture(serde_json::from_value(
                    json!({"event_id":id,"kind":kind,"text":text,
                "metadata":metadata,"conversation_id":"one","source":"native:fixture:pi"}),
                )?)?
                .id)
        };
        assert!(run(&src, Some(&dst)).is_err());
        let spoken = "I ran git status.\n  Привет";
        let protected = add(
            "result",
            "tool",
            "Evidence is quartz.",
            json!({"extraction_mode":"tool_output"}),
        )?;
        let graph = memento_domain::Graph::new(store.clone());
        let node=graph.remember(serde_json::from_value(json!({"command_id":"save","actor":"test","why":"fixture",
            "type":"knowledge","text":"Quartz","scope":["professional"],"evidence":[{"episode_id":protected,"quote":"quartz"}]}))?)?;
        let id = node["id"].as_str().unwrap();
        let history = graph.history(id)?;
        let blocks = json!([{"type":"thinking","thinking":"hidden"},{"type":"text","text":spoken}]);
        let answer = add(
            "a",
            "assistant",
            &blocks.to_string(),
            json!({"native_id":"answer","extraction_mode":"message"}),
        )?;
        let literal = add(
            "literal",
            "assistant",
            &blocks.to_string(),
            json!({"native_id":"literal"}),
        )?;
        let tool = add(
            "t",
            "tool",
            &"discarded ".repeat(51000),
            json!({"extraction_mode":"tool_output"}),
        )?;
        let raw = add(
            "r",
            "native_record",
            &json!({"message":{"role":"assistant","content":blocks}}).to_string(),
            json!({"native_id":"answer","extraction_mode":"skip"}),
        )?;
        let call = add(
            "c",
            "assistant",
            r#"[{"type":"text","text":"Kept"},{"type":"tool_use","name":"shell"}]"#,
            json!({"extraction_mode":"message","evidence_eligible":false}),
        )?;
        let file = store.blobs().put(&mut &b"example attachment"[..], 100)?;
        store.write(|tx| tx.register_blob(&file, "text/plain"))?;
        let upload = add(
            "upload",
            "user",
            "check the notes",
            json!({"artifacts":[{
            "type":"document","artifact_status":"queued","sha256":file.sha256,"mime":"text/plain"}]}),
        )?;
        let last = add(
            "receipt",
            "native_hook",
            "",
            json!({"extraction_mode":"skip","exposure":[["a",1]]}),
        )?;
        while store.compress_raw_step()? {}
        drop(graph);
        drop(store);
        Connection::open(src.join("memory.sqlite"))?
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
        let before = crate::hash_file(&src.join("memory.sqlite"))?;
        let report = run(&src, Some(&dst))?;
        assert_eq!(report["omitted"], 2);
        assert_eq!(report["rewritten"], 2);
        assert!(
            report["after"]["database_bytes"].as_i64()
                < report["before"]["database_bytes"].as_i64()
        );
        assert_eq!(crate::hash_file(&src.join("memory.sqlite"))?, before);
        assert!(run(&src, Some(&dst)).is_err());
        let next = Store::open(&dst)?;
        assert_eq!(
            fs::read(next.blobs().verify(&file.sha256)?)?,
            b"example attachment"
        );
        assert_eq!(
            next.read(|tx| Ok(tx.sql().query_row(
                "SELECT episode_id FROM captured_media_refs WHERE sha256=?",
                [&file.sha256],
                |r| r.get::<_, String>(0)
            )?))?,
            upload
        );
        assert!(next.episode(&tool)?.is_none() && next.episode(&raw)?.is_none());
        assert_eq!(next.episode(&literal)?.unwrap()["text"], blocks.to_string());
        assert_eq!(next.episode(&answer)?.unwrap()["text"], spoken);
        assert_eq!(next.episode(&call)?.unwrap()["text"], "Kept");
        assert_eq!(
            next.episode(&last)?.unwrap()["metadata"]["exposure"][0][0],
            "a"
        );
        assert_eq!(
            next.search_episodes(Some("Kept"), 5, None, None, None)?
                .len(),
            1
        );
        assert!(
            next.search_episodes(Some("discarded"), 5, None, None, None)?
                .is_empty()
        );
        assert_eq!(
            memento_domain::Graph::new(next.clone()).history(id)?,
            history
        );
        next.capture(serde_json::from_value(
            json!({"event_id":"next","kind":"user","text":"next",
            "conversation_id":"one","source":"native:fixture:pi"}),
        )?)?;
        assert_eq!(
            next.read(|tx| number(tx.sql(), "SELECT max(seq) FROM episodes"))?,
            9
        );
        Ok(())
    }
}
