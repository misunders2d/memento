//! Which extracted facts may open a loop; invented data, no model calls.
use super::*;

const TRACKER: &str = r#"{"id":"T-101","name":"Pick jar supplier","status":"to do","assignee":"Robin","due":"2026-11-10"}"#;
const TRACKER_STEP: &str = "Next action: Robin to send the final jar drawing to Kim.";
const DIGEST: &str = "Still open, others owe you: Kim, label file for the lamp.";
const README: &str = "Pushes stay disabled pending Robin's decision.";
const MESSAGE: &str = "Kim: I'll send you the label file tomorrow.";
const MEETING: &str = "Robin committed to share the budget with Kim.";
const OWNER: &str = "I promised Kim the photos by Friday.";

fn with_basis(quote: &str, basis: Value) -> Value {
    let mut draft = draft(quote, "knowledge", true);
    draft["loop_basis"] = basis;
    draft
}
/// One retrieved text holding `drafts`' quotes, extracted exactly as a model returned it.
fn extracted(f: &Fixture, mut drafts: Vec<Value>) -> Value {
    for (index, draft) in drafts.iter_mut().enumerate() {
        draft["key"] = json!(format!("fact{index}"));
    }
    let text = drafts
        .iter()
        .map(|draft| draft["quote"].as_str().unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    f.capture(
        "read",
        "thread",
        &text,
        "tool",
        "contract",
        json!({}),
        "2026-11-20T10:00:00Z",
    );
    let work = f.claim("contract", "thread", Some(vec!["extract".into()]))["work"][0].clone();
    let window = &work["input"]["windows"][0]["id"];
    f.complete(
        &work,
        json!({"windows":[{"id":window,"candidates":drafts}]}),
    )
    .unwrap()
}
fn command(f: &Fixture, value: Value) -> Value {
    f.graph
        .loop_command(serde_json::from_value(value).unwrap())
        .unwrap()
}
fn open_texts(f: &Fixture) -> Vec<String> {
    let listed = command(
        f,
        json!({"action":"list","responsibility":"unknown","limit":100}),
    );
    let mut texts = listed["loops"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["text"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    texts.sort();
    texts
}
/// Promotes the only candidate while the model still calls it an open loop.
fn promoted_as_open(f: &Fixture) -> String {
    let work = f.consolidate_work();
    let candidate = &work["input"]["candidates"][0];
    let mut keep = action(candidate, "remember");
    keep["open_loop"] = json!(true);
    let result = f.complete(&work, json!({"actions":[keep]})).unwrap();
    result["results"][candidate["id"].as_str().unwrap()]["id"]
        .as_str()
        .unwrap()
        .to_owned()
}
fn state(f: &Fixture, id: &str) -> Value {
    f.graph.history(id).unwrap()[0]["loop"]["state"].clone()
}

#[test]
fn tracker_rows_agent_lists_and_documents_stay_facts_without_a_loop() {
    let f = Fixture::new();
    let mut dated = with_basis(TRACKER, json!("tracker"));
    // The dropped marker's date must not refuse the whole batch either.
    dated["due"] = json!({"at":"2026-11-10","quote":"2026-11-10","overdue":true});
    let result = extracted(
        &f,
        vec![
            dated,
            with_basis(TRACKER_STEP, json!("tracker")),
            with_basis(DIGEST, json!("agent_text")),
            with_basis(README, json!("document")),
            with_basis("Robin still has to choose a colour.", Value::Null),
        ],
    );
    assert_eq!(result["candidate_count"], 5);
    assert_eq!(f.stored::<i64>("SELECT count(*) FROM candidates"), 5);
    assert_eq!(f.stored::<i64>("SELECT count(*) FROM loop_events"), 0);
    assert!(open_texts(&f).is_empty());
}

#[test]
fn an_exchange_between_people_still_opens_a_loop_beside_tracker_rows() {
    let f = Fixture::new();
    extracted(
        &f,
        vec![
            with_basis(TRACKER, json!("tracker")),
            with_basis(MESSAGE, json!("message")),
            with_basis(MEETING, json!("meeting")),
            with_basis(OWNER, json!("owner_words")),
        ],
    );
    assert_eq!(open_texts(&f), [OWNER, MESSAGE, MEETING]);
}

#[test]
fn consolidation_never_opens_a_loop_that_extraction_did_not_mark() {
    let f = Fixture::new();
    extracted(&f, vec![with_basis(TRACKER, json!("tracker"))]);
    let target = promoted_as_open(&f);
    assert_eq!(state(&f, &target), Value::Null);
    assert_eq!(f.stored::<i64>("SELECT count(*) FROM loop_events"), 0);
}

#[test]
fn a_cleaned_up_marker_stays_gone_after_promotion() {
    for cleanup in [
        json!({"action":"decline","evidence":[{"quote":MESSAGE}]}),
        json!({"action":"close"}),
    ] {
        let f = Fixture::new();
        extracted(&f, vec![with_basis(MESSAGE, json!("message"))]);
        assert_eq!(open_texts(&f), [MESSAGE]);
        let mut request = cleanup.clone();
        request["id"] = json!(f.stored::<String>("SELECT id FROM candidates"));
        request["why"] = json!("cleanup");
        request["command_id"] = json!("cleanup");
        if request["action"] == "decline" {
            request["evidence"][0]["episode_id"] =
                json!(f.stored::<String>("SELECT episode_id FROM graph_evidence"));
        }
        command(&f, request);
        assert!(open_texts(&f).is_empty(), "{cleanup}");
        if cleanup["action"] == "close" {
            // A mistaken cleanup is undone by opening the marker again.
            let marker = json!(f.stored::<String>("SELECT id FROM candidates"));
            for action in ["open", "close"] {
                command(
                    &f,
                    json!({"action":action,"id":marker,"command_id":action,"why":"undo"}),
                );
                assert_eq!(open_texts(&f).is_empty(), action == "close");
            }
        }
        let target = promoted_as_open(&f);
        assert_ne!(state(&f, &target), "open", "{cleanup}");
        assert!(open_texts(&f).is_empty(), "{cleanup}");
    }
}

#[test]
fn schema_and_instruction_name_every_loop_basis() {
    for draft in ["EntityDraft", "SingleScopeDraft"] {
        let basis = &crate::pipeline_schema::EXTRACTION["$defs"][draft]["properties"]["loop_basis"];
        for name in basis["anyOf"][0]["enum"].as_array().unwrap() {
            let line = format!("\n- {}: ", name.as_str().unwrap());
            assert!(crate::pipeline_schema::EXTRACTION_INSTRUCTION.contains(&line));
        }
    }
}
