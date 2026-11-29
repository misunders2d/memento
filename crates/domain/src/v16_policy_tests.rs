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
        "Durable findings: keep a supported claim whose content stays true and useful after this work ends:",
        "a defect or limitation and its scope, until corrected, with its reported uncertainty;",
        "how a named system, document, plan or version is designed or implemented to behave;",
        "Reject as transient operational noise: momentary observed state",
        "a single run, test, CI or probe outcome with no established cause and no recorded decision;",
        "deploy, restart, push, merge or cutover receipts; progress or status reports;",
        "an agent-only promise; a correction whose corrected content is absent;",
        "Use such noise only as lifecycle evidence for a supplied loop.",
        "A completion, cancellation or progress report about a supplied obligation is lifecycle evidence only: close \
         or keep that loop and reject the candidate; never store it as a new fact.",
        "Obligations follow the loop rules: a genuine outstanding one stays its fact with open_loop true.",
        "A cause, finding or limitation that only an assistant or review reports is still kept, but its text keeps that \
         source and uncertainty (\"the assistant reported…\", \"a review found…\"); drop them only when supplied \
         evidence confirms the claim.",
        "Judge content, not framing: attribution (\"a review reported…\"), hedges or a question mark neither make \
         noise durable nor make a finding noise.",
        "Test: would this supported claim change a later decision once the work is over?",
        "Question and lookup echoes: reject a question or lookup whose premise supplied memory already entails, \
         never duplicate, attach or supersede with it; a lookup is not corroboration and adds no version.",
        "A premise with new specific content (a name, date or attribute) is kept, citing the question quote as \
         evidence and keeping the asked part uncertain",
        "A question asking only whether an identity or relation holds asserts nothing.",
        // Retained loop criterion and retrieval-copy rule.
        "Standing approval requirements, policies or conditional workflow steps are not by themselves pending \
         obligations: an open loop needs evidence of a concrete instance that is currently outstanding.",
        "Retrieved memory copies are not independent corroboration.",
        // Unchanged retirement criterion.
        "Use retire only for supplied memory-category assertions whose original evidence establishes non-durable \
         retrieval bookkeeping or temporary task scaffolding without lasting usefulness.",
    ] {
        assert!(policy.contains(rule), "missing: {rule}");
    }
    // Replaced overlap is gone, not duplicated.
    assert!(!policy.contains("Do not store retrieved-memory score/hit lists"));
    assert!(!policy.contains("Reject a candidate that only narrates"));
    assert_eq!(policy.matches("Standing approval requirements").count(), 1);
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
