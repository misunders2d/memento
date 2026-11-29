//! consolidate-v16 durable-finding and echo rule: deterministic transaction checks only.
//! The model's judgment is measured by the separate F1 run, never here.
use super::*;

fn normalized_policy() -> String {
    pipeline_schema::CONSOLIDATION_INSTRUCTION
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn counts(f: &Fixture) -> (i64, i64, i64, i64) {
    (
        f.stored("SELECT count(DISTINCT id) FROM node_versions"),
        f.stored("SELECT count(*) FROM node_versions"),
        f.stored("SELECT count(*) FROM graph_evidence"),
        f.stored("SELECT count(*) FROM edge_versions"),
    )
}

/// Captures `text`, extracts it as one candidate and returns the claimed consolidation work.
fn one_candidate(f: &Fixture, event: &str, text: &str, typ: &str, open_loop: bool, date: &str) -> Value {
    f.capture(event, "thread", text, "user", "contract", json!({}), date);
    f.extract("contract", "thread", text, typ, open_loop);
    f.consolidate_work()
}

fn remember_existing(f: &Fixture, event: &str, text: &str, date: &str) -> String {
    let episode = f.capture(event, "stored", text, "user", "contract", json!({}), date);
    let saved = f
        .graph
        .remember(
            serde_json::from_value(json!({
                "command_id":format!("save-{event}"),
                "actor":"owner",
                "why":"Existing stored fact",
                "type":"knowledge",
                "text":text,
                "scope":["personal"],
                "evidence":[{"episode_id":episode,"quote":text}]
            }))
            .unwrap(),
        )
        .unwrap();
    // The stored conversation is already processed; only new candidates reach extraction.
    f.graph
        .store
        .write(|tx| {
            tx.sql()
                .execute("UPDATE processing_progress SET seq=latest_seq", [])?;
            Ok(())
        })
        .unwrap();
    saved["id"].as_str().unwrap().to_owned()
}

#[test]
fn v16_policy_pins_durable_finding_and_echo_rule() {
    assert_eq!(consolidation::VERSION, "consolidate-v16");
    let policy = normalized_policy();
    for rule in [
        "Durable findings: keep a supported claim that stays true and useful after this work ends:",
        "a defect or limitation and its scope, until corrected, with its reported uncertainty;",
        "how a named system, document, plan or version is designed or implemented to behave;",
        "Reject as transient noise: momentary state",
        "a single run, test, CI or probe outcome with no established cause or recorded decision;",
        "deploy, restart, push, merge or cutover receipts; progress or status reports;",
        "an agent-only promise; correction narration naming no specific claim;",
        "Such noise, including completion or cancellation receipts, only closes or keeps a supplied loop; reject a \
         receipt-only candidate.",
        "A mixed candidate keeps its otherwise eligible, independently supported fact, obligation or changed deadline, \
         minus the receipt.",
        "A sourced retraction of a specific supplied claim is a same-ID correction keeping its uncertainty, even \
         without a replacement.",
        "A genuine outstanding obligation stays its fact with open_loop true.",
        "Framing (attribution, hedges, a question mark) never decides eligibility; an eligible cause, finding or \
         limitation only an assistant or review reports keeps that source and uncertainty (\"the assistant reported…\", \
         \"a review found…\") until independent evidence supports it, not a paraphrase or repeat of that report.",
        "Lessons keep their own evidence bar.",
        "Hint, never a reason to drop a supported relationship or historical fact: would it change a later decision?",
        "Echoes: reject a question or lookup that supplied memory fully covers (same referent, scope and time) with \
         nothing independently supported added; never duplicate, attach or supersede with it, but keep any otherwise \
         eligible new assertion.",
        "A premise with new specific content (a name, date or attribute) is kept, citing the question quote as \
         evidence and keeping the asked part uncertain",
        "A question asking only whether an identity or relation holds asserts nothing.",
        // Retained loop criterion and retrieval-copy rule.
        "Standing approvals, policies or conditional workflow steps are not by themselves pending obligations; a loop \
         needs a concrete, currently outstanding instance.",
        "Retrieved memory copies are not independent corroboration.",
        "Do not combine closed_targets with open_loop true; an action opening a new obligation closes the old one by an \
         evidenced close_loop repair.",
        // Unchanged retirement criterion.
        "Use retire only for supplied memory-category assertions whose original evidence establishes non-durable \
         retrieval bookkeeping or temporary task scaffolding without lasting usefulness.",
    ] {
        assert!(policy.contains(rule), "missing: {rule}");
    }
    // Replaced overlap is gone, not duplicated.
    assert!(!policy.contains("Do not store retrieved-memory score/hit lists"));
    assert!(!policy.contains("Reject a candidate that only narrates"));
    assert!(!policy.contains("a correction whose corrected content is absent"));
    assert!(!policy.contains("adds no version"));
    assert_eq!(policy.matches("Standing approvals").count(), 1);
}

#[test]
fn v16_bump_fences_a_v15_lease_and_never_readmits_decided_work() {
    let f = Fixture::new();
    f.seed();
    f.extract("contract", "thread", FACT, "knowledge", false);
    let work = f.consolidate_work();
    // A lease prepared under v15 cannot complete under v16 and writes nothing.
    f.graph
        .store
        .write(|tx| {
            tx.sql().execute(
                "UPDATE jobs SET context=json_set(context,'$.loop_policy_version','consolidate-v15') \
                 WHERE kind='consolidate' AND state='leased'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    let before = counts(&f);
    let candidate = &work["input"]["candidates"][0];
    let error = f
        .complete(&work, json!({"actions":[action(candidate, "remember")]}))
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Consolidation loop policy changed; derive a fresh plan"
    );
    assert_eq!(counts(&f), before);
    assert_eq!(f.stored::<i64>("SELECT count(*) FROM candidate_decisions"), 0);
    f.processing
        .release(
            serde_json::from_value(
                json!({"id":work["id"],"owner":work["owner"],"error":"service_rejected"}),
            )
            .unwrap(),
        )
        .unwrap();
    f.graph
        .store
        .write(|tx| {
            tx.sql()
                .execute("UPDATE jobs SET available_at=0 WHERE kind='consolidate'", [])?;
            Ok(())
        })
        .unwrap();
    // The same job and candidate are re-derived under v16.
    let retry = f.consolidate_work();
    assert_eq!(retry["id"], work["id"]);
    assert_eq!(
        retry["input"]["candidates"][0]["id"],
        work["input"]["candidates"][0]["id"]
    );
    assert_eq!(
        f.stored::<String>(
            "SELECT json_extract(context,'$.loop_policy_version') FROM jobs WHERE \
             kind='consolidate' AND state='leased'"
        ),
        "consolidate-v16"
    );
    f.complete(
        &retry,
        json!({"actions":[action(&retry["input"]["candidates"][0], "remember")]}),
    )
    .unwrap();
    // A job done under an older policy stays done: the bump starts no reprocessing.
    f.graph
        .store
        .write(|tx| {
            tx.sql().execute(
                "UPDATE jobs SET payload=json_set(payload,'$.version','consolidate-v15') WHERE kind='consolidate'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    let after = counts(&f);
    let again = f.claim("contract", "thread", Some(vec!["consolidate".into()]));
    assert!(
        again["work"].as_array().unwrap().is_empty(),
        "decided candidate re-admitted: {again}"
    );
    assert_eq!(f.stored::<i64>("SELECT count(*) FROM candidate_decisions"), 1);
    assert_eq!(
        f.stored::<i64>("SELECT count(*) FROM jobs WHERE kind='consolidate' AND state<>'done'"),
        0
    );
    assert_eq!(counts(&f), after);
}

#[test]
fn entailed_echo_reject_creates_no_identity_version_evidence_or_edge() {
    let f = Fixture::new();
    let stored = "The synthetic user has a son named Tomas.";
    let target = remember_existing(&f, "son", stored, "2026-10-01T09:00:00Z");
    let question = "Do I have a son?";
    let work = one_candidate(&f, "echo", question, "knowledge", false, "2026-10-20T09:00:00Z");
    assert!(
        work["input"]["existing_nodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|node| node["id"] == target),
        "entailing fact must be supplied"
    );
    let before = counts(&f);
    let echo = &work["input"]["candidates"][0];
    let committed = f
        .complete(&work, json!({"actions":[action(echo, "reject")]}))
        .unwrap();
    assert_eq!(counts(&f), before, "{committed}");
    assert_eq!(
        f.stored::<String>("SELECT decision FROM candidate_decisions"),
        "reject"
    );
    let history = f.graph.history(&target).unwrap();
    assert_eq!(history.len(), 1, "no version bump on the entailing fact");
    assert_eq!(
        f.stored::<i64>(&format!(
            "SELECT count(*) FROM graph_evidence WHERE target='{target}'"
        )),
        1,
        "no evidence attached to the entailing fact"
    );
}

#[test]
fn first_time_question_premise_commits_with_the_question_quote() {
    let f = Fixture::new();
    let question = "Is my son Leo 12 now?";
    let work = one_candidate(&f, "leo", question, "knowledge", false, "2026-10-20T09:00:00Z");
    let candidate = &work["input"]["candidates"][0];
    let mut keep = action(candidate, "remember");
    keep["text"] = json!("The synthetic user has a son named Leo; his age (possibly 12) is unconfirmed.");
    keep["scope"] = json!(["personal"]);
    let committed = f.complete(&work, json!({"actions":[keep]})).unwrap();
    let node: String = f.stored("SELECT target_id FROM candidate_decisions");
    let history = f.graph.history(&node).unwrap();
    assert_eq!(history.len(), 1, "{committed}");
    let evidence: String = f.stored(&format!(
        "SELECT e.text FROM graph_evidence g JOIN episodes e ON e.id=g.episode_id WHERE g.target='{node}'"
    ));
    assert_eq!(evidence, question);
}

#[test]
fn lifecycle_only_evidence_closes_or_keeps_loops_without_receipt_facts() {
    let f = Fixture::new();
    let pending = "I still owe Ilse the signed harbour lease.";
    let target = remember_existing(&f, "lease", pending, "2026-10-01T09:00:00Z");
    // Manual open: its chronology boundary is now, so closing evidence must be newer.
    f.graph
        .loop_command(
            serde_json::from_value(json!({
                "action":"open","id":target,"command_id":"open-lease","actor":"owner",
                "why":"Lease remains outstanding"
            }))
            .unwrap(),
        )
        .unwrap();
    let loop_state = |f: &Fixture| {
        f.graph.history(&target).unwrap()[0]["loop"]["state"]
            .as_str()
            .map(str::to_owned)
    };
    assert_eq!(loop_state(&f).as_deref(), Some("open"));
    // Partial progress: lifecycle-only reject, no closure, no new fact; loop stays open.
    let partial = "I drafted half of the harbour lease for Ilse; the rest waits on her notary.";
    let work = one_candidate(&f, "partial", partial, "knowledge", false, "2030-01-01T09:00:00Z");
    let before = counts(&f);
    f.complete(
        &work,
        json!({"actions":[action(&work["input"]["candidates"][0], "reject")]}),
    )
    .unwrap();
    assert_eq!(counts(&f), before);
    assert_eq!(loop_state(&f).as_deref(), Some("open"));
    // Completion: reject + closed_targets closes the loop and stores no receipt fact.
    let done = "I sent Ilse the signed harbour lease this morning.";
    let work = one_candidate(&f, "done", done, "knowledge", false, "2030-01-02T09:00:00Z");
    assert!(
        work["input"]["existing_nodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|node| node["id"] == target)
    );
    let mut close = action(&work["input"]["candidates"][0], "reject");
    close["closed_targets"] = json!([target]);
    let committed = f.complete(&work, json!({"actions":[close]})).unwrap();
    assert_eq!(committed["loop_closures"][0]["status"], "closed");
    assert_eq!(loop_state(&f).as_deref(), Some("closed"));
    // Only the completion candidate's own evidence row was added; no fact, version or edge.
    let (nodes, versions, _, edges) = counts(&f);
    assert_eq!((nodes, versions, edges), (before.0, before.1, before.3));
    assert_eq!(
        f.stored::<i64>("SELECT count(*) FROM candidate_decisions WHERE decision<>'reject'"),
        0
    );
}

#[test]
fn specific_retraction_is_a_same_id_correction_keeping_history() {
    let f = Fixture::new();
    let stored = "The synthetic Q3 revenue forecast is £400k.";
    let target = remember_existing(&f, "forecast", stored, "2026-10-01T09:00:00Z");
    let retraction = "Correction: the £400k Q3 forecast is wrong. The replacement figure is unknown.";
    let work = one_candidate(&f, "retract", retraction, "knowledge", false, "2026-10-20T09:00:00Z");
    assert!(
        work["input"]["existing_nodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|node| node["id"] == target),
        "retracted claim must be supplied"
    );
    let before = counts(&f);
    let mut correct = action(&work["input"]["candidates"][0], "supersede");
    correct["target"] = json!(target);
    correct["change_kind"] = json!("correction");
    correct["text"] = json!("The £400k Q3 revenue forecast was reported wrong; the correct figure is unknown.");
    let committed = f.complete(&work, json!({"actions":[correct]})).unwrap();
    let outcome = &committed["results"][work["input"]["candidates"][0]["id"].as_str().unwrap()];
    assert_eq!(outcome["id"], target);
    let history = f.graph.history(&target).unwrap();
    assert_eq!(history.len(), 2, "original version kept as history");
    assert!(history.iter().all(|node| node["id"] == target));
    assert!(history.iter().any(|node| node["text"] == stored));
    assert!(history.iter().any(|node| node["revision"]["kind"] == "correction"));
    let (nodes, versions, _, edges) = counts(&f);
    assert_eq!((nodes, versions, edges), (before.0, before.1 + 1, before.3));
}

/// Extracts `text` as one owner-loop candidate from native user evidence and returns the consolidation work.
fn owner_loop_candidate(f: &Fixture, source: &str, conversation: &str, text: &str, date: &str) -> Value {
    f.capture(conversation, conversation, text, "user", source, json!({}), date);
    let extract = f.claim(source, conversation, Some(vec!["extract".into()]))["work"][0].clone();
    let mut candidate = draft(text, "knowledge", true);
    candidate["responsibility"] = json!("owner");
    f.complete(
        &extract,
        json!({"windows":[{"id":extract["input"]["windows"][0]["id"],"candidates":[candidate]}]}),
    )
    .unwrap();
    f.claim(source, conversation, Some(vec!["consolidate".into()]))["work"][0].clone()
}

#[test]
fn completion_that_opens_a_new_obligation_keeps_the_new_loop_and_closes_the_old_by_repair() {
    let f = Fixture::new();
    let source = "native:v16-combined:claude";
    // Pending automatic owner loop.
    let work = owner_loop_candidate(
        &f,
        source,
        "pending",
        "I still owe Ilse the signed harbour lease.",
        "2026-10-01T09:00:00Z",
    );
    let mut open = action(&work["input"]["candidates"][0], "remember");
    open["open_loop"] = json!(true);
    open["responsibility"] = json!("owner");
    let committed = f.complete(&work, json!({"actions":[open]})).unwrap();
    let old = committed["results"][work["input"]["candidates"][0]["id"].as_str().unwrap()]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let loop_of = |f: &Fixture, id: &str| {
        let history = f.graph.history(id).unwrap();
        history.last().unwrap()["loop"].clone()
    };
    assert_eq!(loop_of(&f, &old)["state"], "open");
    // One later candidate completes the old obligation and opens a new one.
    let text = "I sent Ilse the signed harbour lease; now I owe her the parking permit form.";
    let work = owner_loop_candidate(&f, source, "combined", text, "2026-10-20T09:00:00Z");
    assert!(
        work["input"]["existing_nodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|node| node["id"] == old)
    );
    let candidate = &work["input"]["candidates"][0];
    let mut new_loop = action(candidate, "remember");
    new_loop["text"] = json!("The user owes Ilse the parking permit form.");
    new_loop["open_loop"] = json!(true);
    new_loop["responsibility"] = json!("owner");
    // The guard: closed_targets and open_loop true on one action is refused and writes nothing.
    let before = counts(&f);
    let mut combined = new_loop.clone();
    combined["closed_targets"] = json!([old]);
    assert!(f.complete(&work, json!({"actions":[combined]})).is_err());
    assert_eq!(counts(&f), before);
    assert_eq!(loop_of(&f, &old)["state"], "open");
    // The supported shape: new loop on the action, old loop closed by an evidenced close_loop repair.
    let close = json!({
        "operation":"close_loop",
        "target":old,
        "evidence":new_loop["evidence"].clone(),
        "why":"Synthetic: the later quote completes the same lease obligation"
    });
    let committed = f
        .complete(&work, json!({"actions":[new_loop],"repairs":[close]}))
        .unwrap();
    let new = committed["results"][candidate["id"].as_str().unwrap()]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(new, old);
    assert_eq!(loop_of(&f, &old)["state"], "closed", "{committed}");
    assert_eq!(loop_of(&f, &new)["state"], "open");
    assert_eq!(loop_of(&f, &new)["responsibility"], "owner");
    // The old obligation keeps its text: no receipt fact replaced it.
    assert_eq!(f.graph.history(&old).unwrap().len(), 1);
}
