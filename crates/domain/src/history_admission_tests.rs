//! Synthetic extraction admission through the same claim and commit paths as a runner.
use super::*;
use chrono::{Duration, Utc};

fn input(f: &Fixture, chat: &str, text: &str, age: i64, lag: i64) {
    input_with_metadata(f, chat, text, age, lag, json!({}));
}
fn input_with_metadata(f: &Fixture, chat: &str, text: &str, age: i64, lag: i64, metadata: Value) {
    let now = Utc::now();
    let written = util::format_time(now - Duration::hours(age));
    let captured = util::format_time(now - Duration::hours(lag));
    let id = util::id();
    f.graph.store.write(|tx| {
        tx.sql().execute("INSERT INTO episodes(id,source,event_id,conversation_id,kind,text,occurred_at,metadata,captured_at)
          VALUES(?1,'source',?1,?2,'user',?3,?4,?6,?5)",params![id,chat,text,written,captured,metadata.to_string()])?;
        let seq=tx.sql().last_insert_rowid();
        tx.sql().execute("INSERT INTO processing_progress(source,conversation_id,latest_seq,latest_at,compact_through)
            VALUES('source',?1,?2,?3,?2) ON CONFLICT(source,conversation_id)
            DO UPDATE SET latest_seq=excluded.latest_seq,latest_at=excluded.latest_at,compact_through=excluded.latest_seq",
            params![chat,seq,captured])?;
        Ok(())
    }).unwrap();
}

fn claim(f: &Fixture) -> Value {
    f.processing
        .claim(
            serde_json::from_value(json!({"agent":"fixture","timezone":"UTC","kinds":["extract"]}))
                .unwrap(),
        )
        .unwrap()["work"][0]
        .clone()
}
fn finish(f: &Fixture, work: &Value) {
    let windows: Vec<_> = work["input"]["windows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| json!({"id":w["id"],"candidates":[]}))
        .collect();
    f.complete(work, json!({"windows":windows})).unwrap();
}

#[test]
fn class_order_and_rotation_survive_large_imports() {
    let mut f = Fixture::new();
    f.processing = f.processing.with_history_limits(9, 4).unwrap();
    input(&f, "large", &"A".repeat(150000), 200, 1);
    input(&f, "small", "B", 200, 1);
    input(&f, "current", "C", 4, 1);
    input(&f, "late", "D", 90, 80);
    for expected in ["C", "D", "A", "E", "B", "A"] {
        if expected == "B" {
            // A raw citation between turns must not reset history rotation.
            f.graph.store.write(|tx| {
                tx.sql().execute(r#"INSERT INTO jobs(id,job_key,kind,payload,state,available_at,attempts)
                    VALUES('citation','extract/demand/citation','extract','{"mode":"demand"}','done',0,1)"#,[])?;
                Ok(())
            }).unwrap();
        }
        if expected == "E" {
            input(&f, "interrupt", "E", 3, 1);
        }
        let work = claim(&f);
        assert!(
            work["input"]["windows"][0]["text"]
                .as_str()
                .unwrap()
                .starts_with(expected),
            "{expected}"
        );
        finish(&f, &work);
    }
}

#[test]
fn high_backlog_holds_late_and_imports_but_mixed_chats_stay_in_order() {
    let mut f = Fixture::new();
    for n in 0..2 {
        f.capture(
            &n.to_string(),
            "facts",
            FACT,
            "user",
            "contract",
            json!({}),
            "2026-01-01T00:00:00Z",
        );
        f.extract("contract", "facts", FACT, "knowledge", false);
    }
    f.processing = f.processing.with_history_limits(2, 1).unwrap();
    input(&f, "late", "late", 96, 95);
    input(&f, "old", "old", 96, 1);
    input(&f, "mixed", "before", 96, 1);
    input(&f, "mixed", "now", 1, 1);
    let work = claim(&f);
    let windows = &work["input"]["windows"];
    assert_eq!(windows[0]["text"], "before");
    assert_eq!(windows[1]["text"], "now");
    let report = f.processing.history_admission().unwrap();
    assert_eq!(report["mixed_exempt_conversations"], 1);
    assert_eq!(report["late"]["waiting_over_24h"], true);
    assert_eq!(report["history"]["conversations"], 1);
    assert_eq!(report["pending"], 2);
    finish(&f, &work);
    assert!(claim(&f).is_null());
    let pool = f
        .processing
        .pool(serde_json::from_value(json!({"kind":"extract"})).unwrap())
        .unwrap();
    assert_eq!(pool["eligible_extract_conversations"], 0);
    assert_eq!(pool["pending_extract_conversations"], 2);
    assert_eq!(
        f.processing.history_admission().unwrap()["held_conversations"],
        2
    );
    // Turning the gate off reuses the stored cursors.
    f.processing = Processing::new(f.graph.clone());
    assert!(f.processing.history_admission().is_none());
    assert!(!claim(&f).is_null());
}

#[test]
fn queued_work_survives_a_pause_and_only_ready_candidates_count() {
    let mut f = Fixture::new();
    admit(&f, "facts", "fact", 6);
    f.graph.store.write(|tx| {
        tx.sql().execute_batch(
            "INSERT INTO candidate_decisions SELECT 'defer',id,'fixture','defer',NULL,1e12 FROM candidates WHERE rowid=1;
             INSERT INTO candidate_decisions SELECT 'review',id,'fixture','review',NULL,NULL FROM candidates WHERE rowid=2;
             INSERT INTO historical_parked_candidates SELECT id,NULL FROM candidates WHERE rowid=3;
             INSERT INTO candidate_decisions SELECT 'done',id,'fixture','reject',NULL,NULL FROM candidates WHERE rowid=4;"
        )?;
        Ok(())
    }).unwrap();
    input(&f, "queued", "already queued", 200, 1);
    // Scheduling a different lane also discovers extraction work.
    f.processing
        .claim(
            serde_json::from_value(json!({"agent":"fixture","timezone":"UTC",
        "kinds":["consolidate"]}))
            .unwrap(),
        )
        .unwrap();
    assert_eq!(
        f.stored::<i64>("SELECT count(*) FROM jobs WHERE kind='extract' AND state='pending'"),
        1
    );
    f.processing = f.processing.with_history_limits(2, 1).unwrap();
    input(&f, "held", "later", 200, 1);
    let work = claim(&f);
    assert_eq!(work["input"]["windows"][0]["text"], "already queued");
    let status = f.processing.history_admission().unwrap();
    assert_eq!(status["pending"], 2);
    assert_eq!(status["paused"], true);
    finish(&f, &work);
    assert!(claim(&f).is_null());
    // A fresh observation beneath the low limit must resume the held chat.
    f.graph.store.write(|tx| {
        tx.sql().execute_batch("INSERT INTO candidate_decisions SELECT 'close',id,'fixture','reject',NULL,NULL FROM candidates WHERE rowid=5;")?;
        Ok(())
    }).unwrap();
    f.processing = Processing::new(f.graph.clone())
        .with_history_limits(2, 1)
        .unwrap();
    let next = claim(&f);
    assert_eq!(next["input"]["windows"][0]["text"], "later");
    assert_eq!(f.processing.history_admission().unwrap()["pending"], 1);
    finish(&f, &next);
}

#[test]
fn a_long_old_prefix_does_not_hide_the_latest_current_message() {
    let mut f = Fixture::new();
    admit(&f, "facts", "fact", 2);
    f.processing = f.processing.with_history_limits(2, 1).unwrap();
    for _ in 0..135 {
        input(&f, "long", "prefix", 200, 1);
    }
    input(&f, "long", "current", 1, 1);
    input_with_metadata(&f, "long", "hook", 1, 1, json!({"extraction_mode":"skip"}));
    let work = claim(&f);
    assert_eq!(work["input"]["windows"][0]["text"], "prefix");
    let status = f.processing.history_admission().unwrap();
    assert_eq!(status["unknown_conversations"], 0);
    assert_eq!(status["mixed_exempt_conversations"], 1);
    assert_eq!(status["current"]["conversations"], 1);
    assert_eq!(status["paused"], true);
    finish(&f, &work);
    let mut count = work["input"]["windows"].as_array().unwrap().len();
    let mut last = Value::Null;
    for _ in 0..4 {
        let next = claim(&f);
        if next.is_null() {
            break;
        }
        let windows = next["input"]["windows"].as_array().unwrap();
        count += windows.len();
        last = windows.last().unwrap()["text"].clone();
        finish(&f, &next);
    }
    assert_eq!(count, 136);
    assert_eq!(last, "current");
}

#[test]
fn a_current_prefix_and_old_tail_stay_in_one_batch_while_paused() {
    let mut f = Fixture::new();
    admit(&f, "facts", "fact", 2);
    f.processing = f.processing.with_history_limits(2, 1).unwrap();
    for i in 0..10 {
        input(&f, "mixed", &format!("now {i}"), 1, 1);
    }
    input(&f, "mixed", "old suffix", 96, 1);
    let work = claim(&f);
    assert_eq!(f.processing.history_admission().unwrap()["paused"], true);
    let windows = work["input"]["windows"].as_array().unwrap();
    assert_eq!(windows.len(), 11);
    for (i, window) in windows[..10].iter().enumerate() {
        assert_eq!(window["text"], format!("now {i}"));
    }
    assert_eq!(windows[10]["text"], "old suffix");
    finish(&f, &work);
    assert!(claim(&f).is_null());
}

#[test]
fn restart_admits_the_earliest_current_chat_on_the_first_paused_observation() {
    let mut f = Fixture::new();
    admit(&f, "facts", "fact", 2);
    f.processing = f.processing.with_history_limits(2, 1).unwrap();
    input(&f, "waiting", "current", 4, 4);
    f.graph.store.write(|tx|{
        tx.sql().execute_batch(
            "WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i<57998)
             INSERT INTO episodes(id,source,event_id,conversation_id,kind,text,occurred_at,metadata,captured_at)
             SELECT 'bulk-'||i,'source','bulk-'||i,'import-'||(i%219),'user','old',
             '2001-01-01T00:00:00Z','{}',strftime('%Y-%m-%dT%H:%M:%SZ','now','-1 hour') FROM n;
             INSERT INTO processing_progress(source,conversation_id,latest_seq,latest_at,compact_through)
             SELECT source,conversation_id,max(seq),max(captured_at),max(seq) FROM episodes
             WHERE conversation_id LIKE 'import-%' GROUP BY source,conversation_id;"
        )?;
        Ok(())
    }).unwrap();
    let work = claim(&f);
    assert_eq!(work["input"]["windows"][0]["text"], "current");
    let report = f.processing.history_admission().unwrap();
    assert_eq!(report["paused"], true);
    assert_eq!(report["current"]["conversations"], 1);
    assert_eq!(report["held_conversations"], 219);
    finish(&f, &work);
}

#[test]
fn a_pending_retry_moves_ahead_of_other_imports_when_its_chat_becomes_current() {
    let mut f = Fixture::new();
    f.processing = f.processing.with_history_limits(9, 4).unwrap();
    input(&f, "active", "prefix", 200, 1);
    f.processing
        .claim(
            serde_json::from_value(json!({"agent":"fixture","timezone":"UTC",
        "kinds":["consolidate"]}))
            .unwrap(),
        )
        .unwrap();
    f.graph.store.write(|tx| {
        assert_eq!(tx.sql().execute("UPDATE jobs SET attempts=1 WHERE kind='extract' AND state='pending' AND json_extract(payload,'$.admission_class')=2",[])?,1);
        Ok(())
    }).unwrap();
    input(&f, "other", "import", 100, 1);
    input(&f, "active", "current", 1, 1);
    for text in ["prefix", "current", "import"] {
        let work = claim(&f);
        assert_eq!(work["input"]["windows"][0]["text"], text);
        finish(&f, &work);
    }
}
