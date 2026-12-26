//! Synthetic extraction admission through the same claim and commit paths as a runner.
use super::*;
use chrono::{Duration, Utc};

fn input(f: &Fixture, chat: &str, text: &str, age: i64, lag: i64) {
    let now = Utc::now();
    let written = util::format_time(now - Duration::hours(age));
    let captured = util::format_time(now - Duration::hours(lag));
    let id = util::id();
    f.graph.store.write(|tx| {
        tx.sql().execute("INSERT INTO episodes(id,source,event_id,conversation_id,kind,text,occurred_at,metadata,captured_at)
          VALUES(?1,'source',?1,?2,'user',?3,?4,'{}',?5)",params![id,chat,text,written,captured])?;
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
    for expected in ["C", "D", "A", "B", "A"] {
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
    assert_eq!(report["history"]["messages"], 2);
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
