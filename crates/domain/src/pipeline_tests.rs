//! Frozen synthetic semantic controls; no model invocation or acceptance claim.
#[path = "claim_link_tests.rs"]
mod claim_link_tests;
#[path = "due_tests.rs"]
mod due_tests;
#[path = "lesson_link_tests.rs"]
mod lesson_link_tests;
#[path = "loop_creation_tests.rs"]
mod loop_creation_tests;
#[path = "packet_tests.rs"]
mod packet_tests;
use super::*;
use crate::{
    pipeline_schema,
    processing::{Claim, Compaction, Complete, Processing},
};
use std::{os::unix::fs::PermissionsExt, sync::Arc};

const FACT: &str = "The copper observatory awaits its signed launch report.";
struct Fixture {
    _dir: tempfile::TempDir,
    graph: Graph,
    processing: Processing,
}
impl Fixture {
    fn new() -> Self {
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let graph = Graph::new(Store::open(dir.path()).unwrap());
        let processing = Processing::new(graph.clone());
        Self {
            _dir: dir,
            graph,
            processing,
        }
    }
    fn capture(
        &self,
        event: &str,
        conversation: &str,
        text: &str,
        kind: &str,
        source: &str,
        metadata: Value,
        date: &str,
    ) -> String {
        let id = util::id();
        self.graph
            .store
            .write(|tx| {
                tx.sql().execute(
                    "INSERT INTO \
                        episodes(id,source,event_id,conversation_id,kind,text,occurred_at,metadata,captured_at) \
                        VALUES (?,?,?,?,?,?,?,?,?)",
                    params![
                        id,
                        source,
                        event,
                        conversation,
                        kind,
                        text,
                        date,
                        util::encode_json(&metadata)?,
                        util::now()
                    ],
                )?;
                let seq = tx.sql().last_insert_rowid();
                tx.sql()
                    .execute("INSERT INTO processing_progress(source,conversation_id,latest_seq,latest_at) VALUES \
                        (?,?,?,?) ON CONFLICT(source,conversation_id) DO UPDATE SET \
                        latest_seq=excluded.latest_seq,latest_at=excluded.latest_at", params![source, conversation, seq, util::now()])?;
                Ok(())
            })
            .unwrap();
        id
    }
    fn seed(&self) -> String {
        self.capture(
            "one",
            "thread",
            FACT,
            "user",
            "contract",
            json!({}),
            "2026-10-18T12:00:00Z",
        )
    }
    fn claim(&self, source: &str, conversation: &str, kinds: Option<Vec<String>>) -> Value {
        self.processing
            .claim(Claim {
                agent: "fixture".into(),
                timezone_name: "UTC".into(),
                compaction: Some(Compaction {
                    source: source.into(),
                    conversation_id: conversation.into(),
                }),
                exclude: vec![],
                consolidate_now: true,
                kinds,
                consolidation_start: None,
                consolidation_end: None,
                continuous: false,
                batch_size: 16,
            })
            .unwrap()
    }
    fn complete(&self, work: &Value, output: Value) -> Result<Value> {
        self.processing.complete(Complete {
            id: work["id"].as_str().unwrap().into(),
            owner: work["owner"].as_str().unwrap().into(),
            agent: "fixture".into(),
            output,
            model: Some("synthetic-test-no-real-model".into()),
            usage: Some(json!({"input_tokens":1,"output_tokens":1})),
        })
    }
    fn extract(
        &self,
        source: &str,
        conversation: &str,
        quote: &str,
        typ: &str,
        open_loop: bool,
    ) -> Value {
        let claimed = self.claim(source, conversation, Some(vec!["extract".into()]));
        let work = claimed["work"]
            .as_array()
            .unwrap()
            .iter()
            .find(|work| work["kind"] == "extract")
            .unwrap();
        let mut windows = vec![];
        let mut added = false;
        for window in work["input"]["windows"].as_array().unwrap() {
            let text = window["text"].as_str().unwrap();
            let candidates = if !added && text.contains(quote) {
                added = true;
                vec![draft(quote, typ, open_loop)]
            } else {
                vec![]
            };
            windows.push(json!({"id":window["id"],"candidates":candidates}));
        }
        assert!(added);
        self.complete(work, json!({"windows":windows})).unwrap()
    }
    fn consolidate_work(&self) -> Value {
        let claimed = self.claim("contract", "thread", Some(vec!["consolidate".into()]));
        claimed["work"]
            .as_array()
            .unwrap()
            .iter()
            .find(|work| work["kind"] == "consolidate")
            .unwrap()
            .clone()
    }
    fn stored<T: rusqlite::types::FromSql>(&self, sql: &str) -> T {
        self.graph
            .store
            .read(|tx| Ok(tx.sql().query_row(sql, [], |row| row.get(0))?))
            .unwrap()
    }
}
fn draft(quote: &str, typ: &str, open_loop: bool) -> Value {
    json!({
        "key":"fact",
        "kind":if util::ENTITIES.contains(&typ){"entity"}else{"memory"},
        "type":typ,
        "text":quote,
        "why":"Explicit source-backed durable finding",
        "quote":quote,
        "occurrence":null,
        "src_key":null,
        "dst_key":null,
        "valid_from":null,
        "valid_to":null,
        "scope":["professional"],
        "open_loop":open_loop,
        "loop_basis":open_loop.then_some("message"),
        "confidence":0.8
    })
}
fn action(candidate: &Value, op: &str) -> Value {
    let evidence = candidate["evidence"]
        .as_array()
        .unwrap()
        .iter()
        .map(|reference| {
            json!({
                "episode_id":reference["episode_id"],
                "quote":reference["quote"],
                "occurrence":reference["occurrence"]
            })
        })
        .collect::<Vec<_>>();
    json!({
        "candidate_id":candidate["id"],
        "operation":op,
        "type":candidate["type"],
        "text":candidate["text"],
        "scope":candidate["scope"],
        "open_loop":false,
        "closed_targets":[],
        "target":null,
        "src":null,
        "dst":null,
        "relation":null,
        "change_kind":null,
        "valid_at":null,
        "valid_from":null,
        "valid_to":null,
        "category":null,
        "sensitive":null,
        "behavior":null,
        "evidence":evidence,
        "why":"Preserve exact durable subject and source"
    })
}

#[test]
fn batch_progress_suppresses_a_pool_with_only_future_retries() {
    let mut f = Fixture::new();
    let progress = Arc::new(batch_progress::Progress::default());
    f.processing.consolidator.progress = Some(progress.clone());
    f.seed();
    f.extract("contract", "thread", FACT, "knowledge", false);
    let ready = || f.processing.pool(serde_json::from_value(json!({"kind":"extract"})).unwrap())
        .unwrap()["ready_candidates"].clone();
    assert_eq!(ready(), 1);
    let later = std::time::Instant::now() + std::time::Duration::from_secs(3601);
    assert_eq!(progress.waiting_hours(later), Some(1));
    let work = f.consolidate_work();
    f.complete(&work, json!({"actions":[action(&work["input"]["candidates"][0],"defer")]})).unwrap();
    assert_eq!(ready(), 0);
    assert_eq!(progress.waiting_hours(later), None);
}

#[test]
fn shared_work_api_pages_pool_and_commits_a_larger_related_batch() {
    let f = Fixture::new();
    let facts = (0..40)
        .map(|n| format!("Module {n} uses copper shielding."))
        .collect::<Vec<_>>();
    let raw = facts.join(" ");
    let episode = f.capture(
        "bulk",
        "thread",
        &raw,
        "user",
        "bulk-fixture",
        json!({}),
        "2026-10-18T12:00:00Z",
    );
    let extraction =
        f.claim("bulk-fixture", "thread", Some(vec!["extract".into()]))["work"][0].clone();
    let candidates = facts
        .iter()
        .enumerate()
        .map(|(n, text)| {
            let mut item = draft(text, "knowledge", false);
            item["key"] = json!(format!("k{n}"));
            item
        })
        .collect::<Vec<_>>();
    f.complete(
        &extraction,
        json!({"windows":[{"id":extraction["input"]["windows"][0]["id"],"candidates":candidates}]}),
    )
    .unwrap();
    let mut after = 0;
    let mut ids = std::collections::BTreeSet::new();
    loop {
        let page = f
            .processing
            .work(serde_json::from_value(json!({"action":"pool","command":{"kind":"consolidate","after":after,"limit":7}})).unwrap())
            .unwrap();
        assert_eq!(page["ready_candidates"], 40);
        for item in page["items"].as_array().unwrap() {
            assert!(item.get("text").is_none());
            ids.insert(item["id"].as_str().unwrap().to_owned());
        }
        if page["next"].is_null() {
            break;
        }
        after = page["next"].as_i64().unwrap();
    }
    assert_eq!(ids.len(), 40);
    let claimed = f
        .processing
        .work(
            serde_json::from_value(json!({
                "action":"claim",
                "command": {
                    "agent":"fixture",
                    "timezone":"UTC",
                    "kinds":["consolidate"],
                    "consolidate_now":true,
                    "continuous":true,
                    "batch_size":64
                }
            }))
            .unwrap(),
        )
        .unwrap();
    let task = &claimed["work"][0];
    assert_eq!(task["input"]["candidates"].as_array().unwrap().len(), 40);
    let output = json!({
        "actions":task["input"]["candidates"].as_array().unwrap().iter().map(|candidate| action(candidate,"reject")).collect::<Vec<_>>()
    });
    let submitted = f
        .processing
        .work(serde_json::from_value(json!({
            "action":"submit",
            "command": {
                "complete": {"id":task["id"],"owner":task["owner"],"agent":"fixture","output":output},
                "next":{"agent":"fixture","timezone":"No/Such_Zone"}
            }
        })).unwrap())
        .unwrap();
    assert_eq!(submitted["completed"], task["id"]);
    assert_eq!(submitted["next_error"], "next_claim_failed");
    let status = f
        .processing
        .work(
            serde_json::from_value(json!({"action":"status","command":{"id":task["id"]}})).unwrap(),
        )
        .unwrap();
    assert_eq!(status["state"], "done");
    assert_eq!(
        f.graph
            .store
            .read(|tx| tx.original_text(&episode))
            .unwrap()
            .unwrap(),
        raw
    );
    assert_eq!(
        f.stored::<i64>("SELECT count(*) FROM candidate_decisions"),
        40
    );
    assert!(
        f.processing
            .work(
                serde_json::from_value(
                    json!({"action":"pool","command":{"kind":"consolidate","path":"/private"}})
                )
                .unwrap()
            )
            .is_err()
    );
}

/// Frozen 16/36/64 update batches against the fixed 48-node context ceiling:
/// every candidate revises its own existing assertion sharing type and first word.
/// Returns (decided with target supplied, deferred) for the first update batch.
fn update_target_coverage(n: usize) -> (usize, usize) {
    let f = Fixture::new();
    let (c, v) = (b"bdfgklmnprstvz", b"aeiou");
    let names = (0..n)
        .map(|i| {
            format!(
                "{}{}{}{}lor",
                (c[i % 14] as char).to_ascii_uppercase(),
                v[i / 14 % 5] as char,
                c[(i * 5 + 3) % 14] as char,
                v[i % 5] as char
            )
        })
        .collect::<Vec<_>>();
    let mut targets = std::collections::BTreeMap::new();
    let claim = || {
        f.processing
            .work(
                serde_json::from_value(json!({
                    "action":"claim",
                    "command": {
                        "agent":"fixture",
                        "timezone":"UTC",
                        "kinds":["consolidate"],
                        "consolidate_now":true,
                        "continuous":true,
                        "batch_size":n
                    }
                }))
                .unwrap(),
            )
            .unwrap()["work"][0]
            .clone()
    };
    // Every supplied candidate must see its old target; returns the deferred count.
    let check = |task: &Value,
                 targets: &std::collections::BTreeMap<String, String>|
     -> (Vec<Value>, usize) {
        let context: Value = serde_json::from_str(&f.stored::<String>(&format!(
            "SELECT context FROM jobs WHERE id='{}'",
            task["id"].as_str().unwrap()
        )))
        .unwrap();
        let supplied = context["existing_nodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|node| node["id"].as_str().unwrap().to_owned())
            .collect::<std::collections::BTreeSet<_>>();
        let candidates = context["candidates"].as_array().unwrap().clone();
        for candidate in &candidates {
            let name = candidate["text"]
                .as_str()
                .unwrap()
                .split(' ')
                .nth(1)
                .unwrap();
            assert!(
                supplied.contains(&targets[name]),
                "candidate decided without its old target"
            );
        }
        (candidates, context["_deferred"].as_array().unwrap().len())
    };
    for (round, month) in [(0, "March"), (1, "April")] {
        let facts = names
            .iter()
            .map(|name| format!("Project {name} ships in {month}."))
            .collect::<Vec<_>>();
        f.capture(
            &format!("bulk{round}"),
            "thread",
            &facts.join(" "),
            "user",
            "bulk-fixture",
            json!({}),
            "2026-10-18T12:00:00Z",
        );
        let extraction =
            f.claim("bulk-fixture", "thread", Some(vec!["extract".into()]))["work"][0].clone();
        let drafts = facts
            .iter()
            .enumerate()
            .map(|(i, text)| {
                let mut item = draft(text, "knowledge", false);
                item["key"] = json!(format!("k{i}"));
                item
            })
            .collect::<Vec<_>>();
        f.complete(
            &extraction,
            json!({"windows":[{"id":extraction["input"]["windows"][0]["id"],"candidates":drafts}]}),
        )
        .unwrap();
        let task = claim();
        if round == 1 {
            let (decided, deferred) = check(&task, &targets);
            eprintln!(
                "COVERAGE batch={n} decided_with_target={} deferred={deferred}",
                decided.len()
            );
            assert_eq!(decided.len() + deferred, n);
            f.complete(&task, json!({
                "actions":decided.iter().map(|candidate| action(candidate, "reject")).collect::<Vec<_>>()
            })).unwrap();
            if deferred > 0 {
                // The deferred candidates continue in the next batch with their targets.
                let (rest, again) = check(&claim(), &targets);
                assert_eq!((rest.len(), again), (deferred, 0));
            }
            return (decided.len(), deferred);
        }
        let candidates = task["input"]["candidates"].as_array().unwrap().clone();
        assert_eq!(candidates.len(), n);
        f.complete(&task, json!({
            "actions":candidates.iter().map(|candidate| action(candidate, "remember")).collect::<Vec<_>>()
        })).unwrap();
        for (name, text) in names.iter().zip(&facts) {
            targets.insert(
                name.clone(),
                f.stored::<String>(&format!(
                    "SELECT n.id FROM node_versions n WHERE n.text='{text}' AND n.state='active'"
                )),
            );
        }
    }
    unreachable!()
}

#[test]
fn update_batches_never_decide_a_candidate_without_its_old_target() {
    assert_eq!(update_target_coverage(16), (16, 0));
    assert_eq!(update_target_coverage(36), (36, 0));
    let (decided, deferred) = update_target_coverage(64);
    assert!(decided > 0 && deferred > 0);
}

#[test]
fn batch_where_no_candidate_fits_its_old_target_is_narrowed() {
    let f = Fixture::new();
    let (c, v) = (b"bdfgklmnprstvz", b"aeiou");
    let name = |i: usize, tail: &str| {
        format!(
            "{}{}{}{}{tail}",
            (c[i % 14] as char).to_ascii_uppercase(),
            v[i / 14 % 5] as char,
            c[(i * 5 + 3) % 14] as char,
            v[i % 5] as char
        )
    };
    // Each distinct subject's name-head match is a different memory from the one being
    // updated, so the first comparison round fills the ceiling with no old target.
    let n = 48;
    let (targets, decoys): (Vec<_>, Vec<_>) = (0..n)
        .map(|i| {
            (
                format!("{} uses {} bearings.", name(i, "lor"), name(i, "zint")),
                format!("{} notes.", name(i, "lor")),
            )
        })
        .unzip();
    let episode = f.capture(
        "old",
        "earlier",
        &targets
            .iter()
            .chain(&decoys)
            .cloned()
            .collect::<Vec<_>>()
            .join(" "),
        "user",
        "bulk-fixture",
        json!({}),
        "2026-10-18T12:00:00Z",
    );
    let mut old = std::collections::BTreeMap::new();
    for (i, text) in targets.iter().chain(&decoys).enumerate() {
        let node = f
            .graph
            .remember(
                serde_json::from_value(json!({
                    "command_id":format!("old{i}"),
                    "actor":"owner",
                    "why":"Source-backed save",
                    "type":"knowledge",
                    "text":text,
                    "scope":["professional"],
                    "evidence":[{"episode_id":episode,"quote":text}]
                }))
                .unwrap(),
            )
            .unwrap();
        old.insert(
            text.trim_end_matches('.').to_owned(),
            node["id"].as_str().unwrap().to_owned(),
        );
    }
    let facts = targets
        .iter()
        .map(|text| text.replace('.', " now."))
        .collect::<Vec<_>>();
    f.capture(
        "new",
        "thread",
        &facts.join(" "),
        "user",
        "bulk-fixture",
        json!({}),
        "2026-10-19T12:00:00Z",
    );
    let extraction =
        f.claim("bulk-fixture", "thread", Some(vec!["extract".into()]))["work"][0].clone();
    let drafts = facts
        .iter()
        .enumerate()
        .map(|(i, text)| {
            let mut item = draft(text, "knowledge", false);
            item["key"] = json!(format!("k{i}"));
            item
        })
        .collect::<Vec<_>>();
    f.complete(
        &extraction,
        json!({"windows":[{"id":extraction["input"]["windows"][0]["id"],"candidates":drafts}]}),
    )
    .unwrap();
    let claim = || {
        f.processing
            .work(
                serde_json::from_value(json!({
                    "action":"claim",
                    "command": {
                        "agent":"fixture",
                        "timezone":"UTC",
                        "kinds":["consolidate"],
                        "consolidate_now":true,
                        "continuous":true,
                        "batch_size":n
                    }
                }))
                .unwrap(),
            )
            .unwrap()["work"][0]
            .clone()
    };
    let mut decided = 0;
    for _ in 0..n {
        let task = claim();
        if task.is_null() {
            break;
        }
        let context: Value = serde_json::from_str(&f.stored::<String>(&format!(
            "SELECT context FROM jobs WHERE id='{}'",
            task["id"].as_str().unwrap()
        )))
        .unwrap();
        let supplied = context["existing_nodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|node| node["id"].as_str().unwrap().to_owned())
            .collect::<std::collections::BTreeSet<_>>();
        let candidates = context["candidates"].as_array().unwrap().clone();
        let covered = candidates
            .iter()
            .filter(|candidate| {
                supplied.contains(
                    &old[candidate["text"]
                        .as_str()
                        .unwrap()
                        .trim_end_matches(" now.")],
                )
            })
            .count();
        eprintln!(
            "COVERAGE narrowed candidates={} covered={covered} deferred={}",
            candidates.len(),
            context["_deferred"].as_array().unwrap().len()
        );
        assert_eq!(
            covered,
            candidates.len(),
            "candidate decided without its old target"
        );
        assert_eq!(
            candidates.len() + context["_deferred"].as_array().unwrap().len(),
            n - decided
        );
        decided += candidates.len();
        f.complete(&task, json!({
            "actions":candidates.iter().map(|candidate| action(candidate, "reject")).collect::<Vec<_>>()
        })).unwrap();
    }
    assert_eq!(decided, n);
}

#[test]
fn lone_candidate_keeps_its_old_target_when_endpoints_fill_the_ceiling() {
    let f = Fixture::new();
    let (c, v) = (b"bdfgklmnprstvz", b"aeiou");
    let name = |i: usize| {
        format!(
            "{}{}{}{}lor",
            (c[i % 14] as char).to_ascii_uppercase(),
            v[i / 14 % 5] as char,
            c[(i * 5 + 3) % 14] as char,
            v[i % 5] as char
        )
    };
    let (target, decoy, fact) = (
        "Kelor uses Zint bearings.",
        "Kelor notes.",
        "Kelor uses Zint bearings now.",
    );
    let episode = f.capture(
        "old",
        "earlier",
        &format!("{target} {decoy}"),
        "user",
        "bulk-fixture",
        json!({}),
        "2026-10-18T12:00:00Z",
    );
    let mut old = vec![];
    for (i, text) in [target, decoy].into_iter().enumerate() {
        old.push(
            f.graph
                .remember(
                    serde_json::from_value(json!({
                        "command_id":format!("old{i}"),
                        "actor":"owner",
                        "why":"Source-backed save",
                        "type":"knowledge",
                        "text":text,
                        "scope":["professional"],
                        "evidence":[{"episode_id":episode,"quote":text}]
                    }))
                    .unwrap(),
                )
                .unwrap()["id"]
                .as_str()
                .unwrap()
                .to_owned(),
        );
    }
    // 47 promoted endpoints plus the decoy fill the ceiling before the lone fact's target.
    let parts = (0..47)
        .map(|i| format!("Module {} is ready.", name(i)))
        .collect::<Vec<_>>();
    f.capture(
        "new",
        "thread",
        &format!("{} {fact}", parts.join(" ")),
        "user",
        "bulk-fixture",
        json!({}),
        "2026-10-19T12:00:00Z",
    );
    let extraction =
        f.claim("bulk-fixture", "thread", Some(vec!["extract".into()]))["work"][0].clone();
    let mut drafts = parts
        .iter()
        .enumerate()
        .map(|(i, text)| {
            let mut item = draft(text, "knowledge", false);
            item["key"] = json!(format!("p{i}"));
            item
        })
        .collect::<Vec<_>>();
    let mut subject = draft(fact, "knowledge", false);
    subject["key"] = json!("fact");
    drafts.push(subject);
    for (i, text) in parts.iter().enumerate() {
        let mut relation = draft(text, "knowledge", false);
        relation["key"] = json!(format!("r{i}"));
        relation["kind"] = json!("relation");
        relation["type"] = json!("mentions");
        relation["src_key"] = json!("fact");
        relation["dst_key"] = json!(format!("p{i}"));
        drafts.push(relation);
    }
    f.complete(
        &extraction,
        json!({"windows":[{"id":extraction["input"]["windows"][0]["id"],"candidates":drafts}]}),
    )
    .unwrap();
    let claim = |size: usize| {
        f.processing
            .work(
                serde_json::from_value(json!({
                    "action":"claim",
                    "command": {
                        "agent":"fixture",
                        "timezone":"UTC",
                        "kinds":["consolidate"],
                        "consolidate_now":true,
                        "continuous":true,
                        "batch_size":size
                    }
                }))
                .unwrap(),
            )
            .unwrap()["work"][0]
            .clone()
    };
    let first = claim(47);
    let promoted = first["input"]["candidates"].as_array().unwrap().clone();
    assert_eq!(promoted.len(), 47);
    f.complete(&first, json!({"actions":promoted.iter().map(|candidate| action(candidate, "remember")).collect::<Vec<_>>()})).unwrap();
    // Completion keeps the result and drops the leased input packet.
    assert_eq!(f.stored::<i64>("SELECT count(*) FROM jobs WHERE state='done' AND (context IS NOT NULL OR result IS NULL)"), 0);
    let task = claim(48);
    let context: Value = serde_json::from_str(&f.stored::<String>(&format!(
        "SELECT context FROM jobs WHERE id='{}'",
        task["id"].as_str().unwrap()
    )))
    .unwrap();
    let supplied = context["existing_nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|node| node["id"].as_str().unwrap().to_owned())
        .collect::<std::collections::BTreeSet<_>>();
    eprintln!(
        "COVERAGE lone candidates={} supplied={} target={}",
        context["candidates"].as_array().unwrap().len(),
        supplied.len(),
        supplied.contains(&old[0])
    );
    assert_eq!(context["candidates"].as_array().unwrap().len(), 48);
    assert!(
        supplied.contains(&old[0]),
        "lone candidate decided without its old target"
    );
    assert_eq!(supplied.len(), 48);
}

/// Extracts `count` distinct candidates from one new episode of `conversation`.
fn admit(f: &Fixture, conversation: &str, event: &str, count: usize) {
    let facts = (0..count)
        .map(|i| format!("Depot {i} of {conversation} run {event} holds sealed crates."))
        .collect::<Vec<_>>();
    f.capture(
        &format!("{conversation}-{event}"),
        conversation,
        &facts.join(" "),
        "user",
        "fill-fixture",
        json!({}),
        "2026-10-18T12:00:00Z",
    );
    // A closed window keeps this extraction claim from scheduling consolidation early.
    use chrono::Timelike;
    let hour = chrono::Utc::now().hour();
    let extraction = f
        .processing
        .claim(Claim {
            agent: "fixture".into(),
            timezone_name: "UTC".into(),
            compaction: Some(Compaction {
                source: "fill-fixture".into(),
                conversation_id: conversation.into(),
            }),
            exclude: vec![],
            consolidate_now: false,
            kinds: Some(vec!["extract".into()]),
            consolidation_start: Some(format!("{:02}:00", (hour + 2) % 24)),
            consolidation_end: Some(format!("{:02}:00", (hour + 3) % 24)),
            continuous: false,
            batch_size: 16,
        })
        .unwrap()["work"][0]
        .clone();
    let drafts = facts
        .iter()
        .enumerate()
        .map(|(i, text)| {
            let mut item = draft(text, "knowledge", false);
            item["key"] = json!(format!("k{i}"));
            item
        })
        .collect::<Vec<_>>();
    f.complete(
        &extraction,
        json!({"windows":[{"id":extraction["input"]["windows"][0]["id"],"candidates":drafts}]}),
    )
    .unwrap();
    assert_eq!(
        f.stored::<i64>("SELECT count(*) FROM jobs WHERE kind='consolidate'"),
        0
    );
}
#[test]
fn continuous_cut_keeps_new_reopened_and_deferred_rows_in_exact_order() {
    use crate::consolidation::{PendingCut, pending_at, pending_in};
    let f = Fixture::new();
    admit(&f, "original", "1", 5);
    let decide = |position: i64, decision: &str, until: Option<f64>| {
        f.graph.store.write(|tx| {
            tx.sql().execute(
                "INSERT INTO candidate_decisions SELECT ?,id,'fixture',?,NULL,? \
                 FROM candidates WHERE rowid=?",
                params![util::id(), decision, until, position],
            )?;
            Ok(())
        }).unwrap();
    };
    decide(1, "reject", None);
    decide(2, "defer", Some(1e12));
    let cut = f.graph.store.read(|tx| PendingCut::default().advance(tx.sql())).unwrap().unwrap();
    admit(&f, "later", "2", 2);
    decide(1, "defer", None);
    decide(3, "promote", None);
    // Force incremental refresh across a decision watermark.
    f.graph.store.write(|tx| {
        tx.sql().execute_batch(
            "WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<512)
             INSERT INTO candidate_decisions SELECT 'again-'||i,c.id,'fixture','defer',NULL,NULL
             FROM seq CROSS JOIN candidates c WHERE c.rowid=4;"
        )?;
        Ok(())
    }).unwrap();
    f.graph.store.read(|tx| {
        let next = cut.advance(tx.sql())?.unwrap();
        for (limit, after, through) in [(2, 0, 7), (8, 0, 7), (3, 1, 5)] {
            let full = pending_in(tx.sql(), limit, after, through, true)?;
            let fast = pending_at(tx.sql(), limit, after, through, true, Some(&cut))?;
            assert_eq!(full, fast);
            assert_eq!(full, pending_at(tx.sql(), limit, after, through, true, Some(&next))?);
            if limit == 8 {
                let positions: Vec<_> = fast.iter().map(|v| v["position"].as_i64().unwrap()).collect();
                assert_eq!(positions, [1, 4, 5, 6, 7]);
            }
        }
        Ok(())
    }).unwrap();
}

/// Claims one consolidation batch; returns the job, its candidates' conversations in
/// payload order and the stored payload.
fn admitted(f: &Fixture, continuous: bool, size: usize) -> (Value, Vec<String>, Value) {
    let claimed = f
        .processing
        .claim(Claim {
            agent: "fixture".into(),
            timezone_name: "UTC".into(),
            compaction: None,
            exclude: vec![],
            consolidate_now: true,
            kinds: Some(vec!["consolidate".into()]),
            consolidation_start: None,
            consolidation_end: None,
            continuous,
            batch_size: size,
        })
        .unwrap();
    let task = claimed["work"][0].clone();
    if task.is_null() {
        return (task, vec![], Value::Null);
    }
    let payload: Value = serde_json::from_str(&f.stored::<String>(&format!(
        "SELECT payload FROM jobs WHERE id='{}'",
        task["id"].as_str().unwrap()
    )))
    .unwrap();
    let candidates = task["input"]["candidates"].as_array().unwrap();
    // The stored payload carries the same candidates in rowid order.
    let positions = payload["candidate_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|id| {
            f.stored::<i64>(&format!(
                "SELECT rowid FROM candidates WHERE id='{}'",
                id.as_str().unwrap()
            ))
        })
        .collect::<Vec<_>>();
    assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
    assert_eq!(payload["next_cursor"], json!(positions.last().unwrap()));
    assert_eq!(positions.len(), candidates.len());
    let conversations = candidates
        .iter()
        .map(|candidate| {
            candidate["text"]
                .as_str()
                .unwrap()
                .split(' ')
                .nth(3)
                .unwrap()
                .to_owned()
        })
        .collect();
    (task, conversations, payload)
}
fn reject_all(f: &Fixture, task: &Value) {
    f.complete(task, json!({
        "actions":task["input"]["candidates"].as_array().unwrap().iter().map(|candidate| action(candidate, "reject")).collect::<Vec<_>>()
    })).unwrap();
}
fn tally(conversations: &[String]) -> Vec<(&str, usize)> {
    let mut counts: Vec<(&str, usize)> = vec![];
    for name in conversations {
        match counts.iter_mut().find(|(seen, _)| *seen == name.as_str()) {
            Some((_, count)) => *count += 1,
            None => counts.push((name.as_str(), 1)),
        }
    }
    counts
}

#[test]
fn continuous_admission_fills_a_batch_with_whole_conversations() {
    let f = Fixture::new();
    // Rows 1-6, 7-11, 12-19 and 20-22: gamma straddles row 16 and does not fit after
    // alpha and beta, so it stays whole and leads the next batch with delta.
    for (conversation, count) in [("alpha", 6), ("beta", 5), ("gamma", 8), ("delta", 3)] {
        admit(&f, conversation, "one", count);
    }
    let (first, conversations, payload) = admitted(&f, true, 16);
    assert_eq!(tally(&conversations), [("alpha", 6), ("beta", 5)]);
    assert!(payload["night"].is_null());
    assert_eq!(payload["next_cursor"], 11);
    reject_all(&f, &first);
    let (second, conversations, _) = admitted(&f, true, 16);
    assert_eq!(tally(&conversations), [("gamma", 8), ("delta", 3)]);
    reject_all(&f, &second);
    assert!(admitted(&f, true, 16).0.is_null());
    assert_eq!(
        f.stored::<i64>("SELECT count(*) FROM candidate_decisions"),
        22
    );
}

#[test]
fn continuous_admission_takes_many_small_conversations_up_to_the_size() {
    let f = Fixture::new();
    for conversation in [
        "alpha", "beta", "gamma", "delta", "epsilon", "zeta", "eta", "theta",
    ] {
        admit(&f, conversation, "one", 2);
    }
    admit(&f, "iota", "one", 1);
    let (_, conversations, _) = admitted(&f, true, 16);
    assert_eq!(conversations.len(), 16);
    assert_eq!(tally(&conversations).len(), 8);
    assert!(!conversations.contains(&"iota".to_owned()));
}

#[test]
fn continuous_admission_caps_an_oversized_first_conversation() {
    let f = Fixture::new();
    admit(&f, "alpha", "one", 20);
    admit(&f, "beta", "one", 2);
    let (first, conversations, payload) = admitted(&f, true, 16);
    assert_eq!(tally(&conversations), [("alpha", 16)]);
    assert_eq!(payload["next_cursor"], 16);
    reject_all(&f, &first);
    let (_, conversations, _) = admitted(&f, true, 16);
    assert_eq!(tally(&conversations), [("alpha", 4), ("beta", 2)]);
}

#[test]
fn continuous_admission_keeps_interleaved_runs_of_one_conversation_together() {
    let f = Fixture::new();
    // alpha rows 1-2 and 6-7 surround beta rows 3-5; gamma is row 8.
    admit(&f, "alpha", "one", 2);
    admit(&f, "beta", "one", 3);
    admit(&f, "alpha", "two", 2);
    admit(&f, "gamma", "one", 1);
    let (first, conversations, payload) = admitted(&f, true, 4);
    assert_eq!(tally(&conversations), [("alpha", 4)]);
    assert_eq!(payload["next_cursor"], 7);
    reject_all(&f, &first);
    let (_, conversations, _) = admitted(&f, true, 4);
    assert_eq!(tally(&conversations), [("beta", 3), ("gamma", 1)]);
}

#[test]
fn frozen_admission_still_cuts_at_the_batch_size() {
    let f = Fixture::new();
    for (conversation, count) in [("alpha", 6), ("beta", 5), ("gamma", 8), ("delta", 3)] {
        admit(&f, conversation, "one", count);
    }
    // The legacy path takes the first 16 rows and cuts gamma mid-conversation.
    let (first, conversations, payload) = admitted(&f, false, 16);
    assert_eq!(
        tally(&conversations),
        [("alpha", 6), ("beta", 5), ("gamma", 5)]
    );
    assert_eq!(payload["next_cursor"], 16);
    reject_all(&f, &first);
    let (_, conversations, _) = admitted(&f, false, 16);
    assert_eq!(tally(&conversations), [("gamma", 3), ("delta", 3)]);
}

#[test]
fn smaller_admission_repartitions_only_uncommitted_released_work() {
    let f = Fixture::new();
    let other = "The copper observatory uses a calibrated spectrometer.";
    let raw = format!("{FACT} {other}");
    f.capture(
        "two",
        "thread",
        &raw,
        "user",
        "contract",
        json!({}),
        "2026-10-19T12:00:00Z",
    );
    let extraction = f.claim("contract", "thread", Some(vec!["extract".into()]))["work"][0].clone();
    let mut second = draft(other, "knowledge", false);
    second["key"] = json!("second");
    f.complete(
        &extraction,
        json!({
            "windows": [
                {
                    "id":extraction["input"]["windows"][0]["id"],
                    "candidates":[draft(FACT,"knowledge",false),second]
                }
            ]
        }),
    )
    .unwrap();
    let old = f.consolidate_work();
    assert_eq!(old["input"]["candidates"].as_array().unwrap().len(), 2);
    let request = |exclude: Value| {
        serde_json::from_value(json!({
            "action":"claim",
            "command": {
                "agent":"fixture",
                "timezone":"UTC",
                "kinds":["consolidate"],
                "continuous":true,
                "consolidate_now":true,
                "batch_size":1,
                "exclude":exclude
            }
        }))
        .unwrap()
    };
    assert!(
        f.processing.work(request(json!([]))).unwrap()["work"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    f.processing
        .release(
            serde_json::from_value(
                json!({"id":old["id"],"owner":old["owner"],"error":"service_rejected"}),
            )
            .unwrap(),
        )
        .unwrap();
    let fresh = f.processing.work(request(json!([old["id"]]))).unwrap();
    assert_ne!(fresh["work"][0]["id"], old["id"]);
    assert_eq!(
        fresh["work"][0]["input"]["candidates"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let retained = f
        .graph
        .store
        .read(|tx| {
            util::one(
                tx.sql(),
                "SELECT state,error,payload FROM jobs WHERE id=?",
                [old["id"].as_str().unwrap()],
            )
        })
        .unwrap()
        .unwrap();
    assert_eq!(retained["state"], "failed");
    assert_eq!(retained["error"], "rebatch_requested");
    assert_eq!(
        serde_json::from_str::<Value>(retained["payload"].as_str().unwrap()).unwrap()["candidate_ids"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        f.stored::<i64>("SELECT count(*) FROM candidate_decisions"),
        0
    );
}

#[test]
fn automatic_loop_responsibility_commits_with_new_assertion() {
    for (role, text) in [
        ("owner", "I need to renew my passport."),
        ("other", "Lena owes me signed approval."),
    ] {
        let f = Fixture::new();
        let source = "native:role-pipeline:pi";
        let episode = f.capture(
            "role",
            "thread",
            text,
            "user",
            source,
            json!({}),
            "2026-10-18T12:00:00Z",
        );
        let extract = f.claim(source, "thread", Some(vec!["extract".into()]))["work"][0].clone();
        let mut candidate = draft(text, "knowledge", true);
        candidate["responsibility"] = json!(role);
        f.complete(&extract, json!({"windows":[{"id":extract["input"]["windows"][0]["id"],"candidates":[candidate]}]})).unwrap();
        let work = f.claim(source, "thread", Some(vec!["consolidate".into()]))["work"][0].clone();
        let candidate = &work["input"]["candidates"][0];
        let mut remember = action(candidate, "remember");
        remember["open_loop"] = json!(true);
        remember["responsibility"] = json!(role);
        let result = f.complete(&work, json!({"actions":[remember]})).unwrap();
        let target = result["results"][candidate["id"].as_str().unwrap()]["id"]
            .as_str()
            .unwrap();
        let history = f.graph.history(target).unwrap();
        assert_eq!(history[0]["loop"]["state"], "open");
        assert_eq!(history[0]["loop"]["responsibility"], role);
        assert_eq!(history[0]["evidence"][0]["episode_id"], episode);
    }
}

#[test]
fn automatic_role_uncertainty_does_not_reject_valid_processing() {
    for stage in ["extract", "consolidate"] {
        for role in ["owner", "other", "unknown"] {
            let f = Fixture::new();
            let source = "native:role-pipeline:codex";
            let text = "tool_call inspect the pending launch report";
            let episode = f.capture(
                "attempt",
                "thread",
                text,
                "assistant",
                source,
                json!({"extraction_mode":"message","evidence_eligible":false}),
                "2026-10-18T12:00:00Z",
            );
            let extract =
                f.claim(source, "thread", Some(vec!["extract".into()]))["work"][0].clone();
            let mut candidate = draft(text, "knowledge", true);
            if stage == "extract" {
                candidate["responsibility"] = json!(role);
            }
            f.complete(&extract, json!({"windows":[{"id":extract["input"]["windows"][0]["id"],"candidates":[candidate]}]})).unwrap();
            let work =
                f.claim(source, "thread", Some(vec!["consolidate".into()]))["work"][0].clone();
            let candidate = &work["input"]["candidates"][0];
            let mut remember = action(candidate, "remember");
            remember["open_loop"] = json!(true);
            remember["responsibility"] = json!(role);
            let result = f.complete(&work, json!({"actions":[remember]})).unwrap();
            let target = result["results"][candidate["id"].as_str().unwrap()]["id"]
                .as_str()
                .unwrap();
            let history = f.graph.history(target).unwrap();
            assert_eq!(history[0]["loop"]["state"], "open");
            assert_eq!(history[0]["loop"]["responsibility"], "unknown");
            assert_eq!(history[0]["evidence"][0]["episode_id"], episode);
            assert_eq!(
                f.stored::<i64>(
                    "SELECT count(*) FROM candidate_decisions WHERE decision='promote'"
                ),
                1
            );
        }
    }
}

#[test]
fn automatic_role_uses_eligible_subset_of_mixed_fact_evidence() {
    let f = Fixture::new();
    let source = "native:role-pipeline:pi";
    let human = "I need to renew my passport.";
    let trace = "tool_call inspect the passport queue";
    let human_id = f.capture(
        "human",
        "thread",
        human,
        "user",
        source,
        json!({}),
        "2026-10-18T12:00:00Z",
    );
    let trace_id = f.capture(
        "trace",
        "thread",
        trace,
        "assistant",
        source,
        json!({"evidence_eligible":false,"extraction_mode":"message"}),
        "2026-10-18T12:00:01Z",
    );
    let evidence =
        json!([{"episode_id":trace_id,"quote":trace},{"episode_id":human_id,"quote":human}]);
    let request = json!({
        "op":"remember",
        "type":"knowledge",
        "text":"Passport renewal is pending.",
        "scope":["professional"],
        "evidence":evidence
    });
    let result = f
        .graph
        .store
        .command(
            &context(
                "mixed-role".into(),
                "consolidator/fixture".into(),
                "Ground only eligible role evidence".into(),
            ),
            &request,
            |tx, commit| {
                let mut result = TxGraph::remember(tx, commit, &request, false)?;
                let target = result["id"].as_str().unwrap();
                loops::append(tx, commit, target, "open", None, None)?;
                let role = loops::assign_automatic(tx, commit, target, "owner", &evidence)?;
                result["loop_responsibilities"] = role["loop_responsibilities"].clone();
                Ok(result)
            },
        )
        .unwrap();
    let target = result["id"].as_str().unwrap();
    let assignment = &result["loop_responsibilities"][target]["evidence"];
    assert_eq!(assignment.as_array().unwrap().len(), 1);
    assert_eq!(assignment[0]["episode_id"], human_id);
    let history = f.graph.history(target).unwrap();
    assert_eq!(history[0]["loop"]["responsibility"], "owner");
    assert_eq!(history[0]["evidence"].as_array().unwrap().len(), 2);
}

#[test]
fn actual_scheduled_extract_consolidate_history_and_immutable_schema_contract() {
    let f = Fixture::new();
    let episode = f.seed();
    let extracted = f.extract("contract", "thread", FACT, "knowledge", false);
    assert_eq!(extracted["candidate_count"], 1);
    assert_eq!(f.stored::<i64>("SELECT seq FROM processing_progress"), 1);
    let work = f.consolidate_work();
    assert_eq!(work["input"]["candidates"].as_array().unwrap().len(), 1);
    assert_eq!(work["schema"], *pipeline_schema::CONSOLIDATION);
    let candidate = &work["input"]["candidates"][0];
    let result = f
        .complete(&work, json!({"actions":[action(candidate,"remember")]}))
        .unwrap();
    assert_eq!(result["candidate_count"], 1);
    let id = result["results"][candidate["id"].as_str().unwrap()]["id"]
        .as_str()
        .unwrap();
    let history = f.graph.history(id).unwrap();
    assert_eq!(history[0]["text"], FACT);
    assert_eq!(history[0]["evidence"][0]["episode_id"], episode);
    assert_eq!(
        f.stored::<i64>("SELECT count(*) FROM jobs WHERE state='done'"),
        2
    );
    assert!(
        f.processing
            .claim(Claim {
                agent: "fixture".into(),
                timezone_name: "UTC".into(),
                compaction: None,
                exclude: vec![],
                consolidate_now: true,
                kinds: None,
                consolidation_start: None,
                consolidation_end: None,
                continuous: false,
                batch_size: 16,
            })
            .unwrap()["work"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn malformed_quote_rolls_back_and_bounded_failed_output_feedback_survives_retry() {
    let f = Fixture::new();
    f.seed();
    let claimed = f.claim("contract", "thread", Some(vec!["extract".into()]));
    let work = &claimed["work"][0];
    assert_eq!(work["input"]["windows"][0]["id"], "w0");
    assert!(work["input"]["windows"][0].get("episode_id").is_none());
    let mut bad = draft(FACT, "knowledge", false);
    bad["quote"] = json!("BAD_MODEL_QUOTE_SENTINEL".repeat(30));
    let error = f
        .complete(work, json!({"windows":[{"id":"w0","candidates":[bad]}]}))
        .unwrap_err();
    assert_eq!(error.to_string(), "candidate_quote_not_in_source");
    assert_eq!(f.stored::<i64>("SELECT count(*) FROM candidates"), 0);
    assert_eq!(f.stored::<i64>("SELECT count(*) FROM graph_commits"), 0);
    let context = f.stored::<String>("SELECT context FROM jobs");
    let context: Value = serde_json::from_str(&context).unwrap();
    assert_eq!(
        context["previous_rejection"]["code"],
        "candidate_quote_not_in_source"
    );
    assert!(
        context["previous_rejection"]["references"][0]["quote"]
            .as_str()
            .unwrap()
            .chars()
            .count()
            <= 300
    );
    f.processing
        .release(processing::Release {
            id: work["id"].as_str().unwrap().into(),
            owner: work["owner"].as_str().unwrap().into(),
            error: "service_rejected".into(),
        })
        .unwrap();
    f.graph
        .store
        .write(|tx| {
            tx.sql().execute("UPDATE jobs SET available_at=0", [])?;
            Ok(())
        })
        .unwrap();
    let retried = f.claim("contract", "thread", Some(vec!["extract".into()]));
    let retry = &retried["work"][0];
    assert_eq!(retry["id"], work["id"]);
    assert_eq!(retry["input"]["previous_rejection"]["attempt"], 1);
    assert_eq!(retry["input"]["windows"][0]["text"], FACT);
    assert!(
        !retry["input"]["windows"][0]["text"]
            .as_str()
            .unwrap()
            .contains("BAD_MODEL")
    );
    f.complete(
        retry,
        json!({"windows":[{"id":"w0","candidates":[draft(FACT,"knowledge",false)]}]}),
    )
    .unwrap();
    assert_eq!(f.stored::<i64>("SELECT count(*) FROM candidates"), 1);
}

#[test]
fn bad_schedule_and_kind_filters_fail_before_compaction_mutation() {
    assert!(util::parse_time("2026-10-18T23:59:60Z").is_err());
    let f = Fixture::new();
    f.seed();
    let request =
        |zone: &str, kinds: Option<Vec<String>>, start: Option<&str>, end: Option<&str>| Claim {
            agent: "fixture".into(),
            timezone_name: zone.into(),
            compaction: Some(Compaction {
                source: "contract".into(),
                conversation_id: "thread".into(),
            }),
            exclude: vec![],
            consolidate_now: true,
            kinds,
            consolidation_start: start.map(str::to_owned),
            consolidation_end: end.map(str::to_owned),
            continuous: false,
            batch_size: 16,
        };
    for command in [
        request("not/a-zone", None, None, None),
        request(
            "UTC",
            Some(vec!["extract".into(), "extract".into()]),
            None,
            None,
        ),
        request("UTC", None, Some("02:00"), None),
        request("UTC", None, Some("07:00"), Some("07:00")),
    ] {
        assert!(f.processing.claim(command).is_err());
        assert_eq!(
            f.stored::<i64>("SELECT compact_through FROM processing_progress"),
            0
        );
    }
    assert_eq!(
        processing::night_window(Some("22:30"), Some("03:15")).unwrap(),
        (1350, 195)
    );
}

#[test]
fn partial_kind_lane_claim_allows_extraction_beside_one_consolidation_lease() {
    let f = Fixture::new();
    f.seed();
    f.extract("contract", "thread", FACT, "knowledge", false);
    let consolidate = f.consolidate_work();
    f.capture(
        "two",
        "other",
        "A second source requires its independent report.",
        "user",
        "contract",
        json!({}),
        "2026-10-19T12:00:00Z",
    );
    let extraction = f.claim("contract", "other", Some(vec!["extract".into()]));
    assert_eq!(extraction["work"].as_array().unwrap().len(), 1);
    assert_eq!(extraction["work"][0]["kind"], "extract");
    let second = f.claim("contract", "thread", Some(vec!["consolidate".into()]));
    assert!(second["work"].as_array().unwrap().is_empty());
    assert_eq!(
        f.stored::<i64>("SELECT count(*) FROM jobs WHERE kind='consolidate' AND state='leased'"),
        1
    );
    assert_eq!(
        f.stored::<i64>("SELECT count(*) FROM jobs WHERE kind='extract' AND state='leased'"),
        1
    );
    assert_eq!(
        f.processing
            .renew(processing::Lease {
                id: consolidate["id"].as_str().unwrap().into(),
                owner: "wrong-owner".into()
            })
            .unwrap()["renewed"],
        false
    );
}

#[test]
fn claim_backlog_reports_other_kind_claimability_after_scheduling() {
    let f = Fixture::new();
    f.seed();
    use chrono::Timelike;
    let hour = chrono::Utc::now().hour();
    // Window chosen to exclude the current hour; force mirrors --consolidate-now.
    let claim = |kind: &str, force: bool, exclude: Vec<String>| {
        f.processing
            .claim(Claim {
                agent: "fixture".into(),
                timezone_name: "UTC".into(),
                compaction: Some(Compaction {
                    source: "contract".into(),
                    conversation_id: "thread".into(),
                }),
                exclude,
                consolidate_now: force,
                kinds: Some(vec![kind.into()]),
                consolidation_start: Some(format!("{:02}:00", (hour + 2) % 24)),
                consolidation_end: Some(format!("{:02}:00", (hour + 3) % 24)),
                continuous: true,
                batch_size: 16,
            })
            .unwrap()
    };
    let claimable =
        |value: &Value, kind: &str| value["backlog"]["claimable"][kind].as_i64().unwrap();
    let first = claim("extract", false, vec![]);
    assert_eq!(
        claimable(&first, "extract"),
        0,
        "the claimed job is not counted again"
    );
    assert_eq!(claimable(&first, "consolidate"), 0);
    let work = first["work"][0].clone();
    f.complete(&work, json!({
        "windows": [{"id":work["input"]["windows"][0]["id"],"candidates":[draft(FACT,"knowledge",false)]}]
    })).unwrap();
    // New candidates stay unclaimable while the window is closed.
    assert_eq!(
        claimable(&claim("extract", false, vec![]), "consolidate"),
        0
    );
    // A forced/open window schedules them, and the extraction receipt says so.
    assert_eq!(claimable(&claim("extract", true, vec![]), "consolidate"), 1);
    // The pending unwindowed job is not claimable once the window closes again.
    assert_eq!(
        claimable(&claim("extract", false, vec![]), "consolidate"),
        0
    );
    let job: String = f.stored("SELECT id FROM jobs WHERE kind='consolidate' AND state='pending'");
    // A job the worker excludes during its cooldown is not reported as claimable.
    assert_eq!(
        claimable(&claim("extract", true, vec![job.clone()]), "consolidate"),
        0
    );
    assert!(
        claim("consolidate", true, vec![job])["work"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    // Newly eligible extraction is reported to a consolidation claim.
    f.capture(
        "two",
        "thread",
        "A later source line needs extraction.",
        "user",
        "contract",
        json!({}),
        "2026-10-19T12:00:00Z",
    );
    let consolidation = claim("consolidate", true, vec![]);
    assert_eq!(consolidation["work"].as_array().unwrap().len(), 1);
    assert_eq!(claimable(&consolidation, "extract"), 1);
}

#[test]
fn failed_consolidation_preparation_never_leaves_a_blocking_lease() {
    let f = Fixture::new();
    f.seed();
    f.extract("contract", "thread", FACT, "knowledge", false);
    // Test-only corruption so preparation fails after the queue leased the batch.
    f.graph
        .store
        .write(|tx| {
            tx.sql().execute_batch("DROP TRIGGER graph_evidence_no_UPDATE; UPDATE graph_evidence SET quote='corrupted' WHERE \
                target IN (SELECT id FROM candidates)")?;
            Ok(())
        })
        .unwrap();
    let failure = f.processing.claim(Claim {
        agent: "fixture".into(),
        timezone_name: "UTC".into(),
        compaction: None,
        exclude: vec![],
        consolidate_now: true,
        kinds: Some(vec!["consolidate".into()]),
        consolidation_start: None,
        consolidation_end: None,
        continuous: true,
        batch_size: 16,
    });
    assert!(matches!(failure, Err(Error::Conflict(_))));
    assert_eq!(
        f.stored::<i64>("SELECT count(*) FROM jobs WHERE kind='consolidate' AND state='leased'"),
        0
    );
    assert_eq!(
        f.stored::<String>("SELECT state||':'||error FROM jobs WHERE kind='consolidate'"),
        "failed:ConflictError"
    );
}

#[test]
fn empty_continuous_claim_refreshes_once_per_interval() {
    let f = Fixture::new();
    let claim = |minute| {
        crate::work_timing::take();
        let output = f.processing.claim_at(Claim {
            agent: "fixture".into(),
            timezone_name: "UTC".into(),
            compaction: None,
            exclude: vec![],
            consolidate_now: false,
            kinds: Some(vec!["consolidate".into()]),
            consolidation_start: Some("01:00".into()),
            consolidation_end: Some("05:00".into()),
            continuous: true,
            batch_size: 16,
        }, crate::util::parse_time(&format!("2026-12-15T02:{minute:02}:00Z")).unwrap()).unwrap();
        assert_eq!(output["work"], json!([]));
        crate::work_timing::take().contains_key("importance_publish")
    };
    assert!(claim(0));
    assert!(!claim(1));
    assert!(claim(5));
}

#[test]
fn scheduled_continuous_claim_rebuilds_a_batch_whose_job_already_ended() {
    let f = Fixture::new();
    f.seed();
    f.extract("contract", "thread", FACT, "knowledge", false);
    use chrono::Timelike;
    let hour = chrono::Utc::now().hour();
    // Scheduled (not forced) continuous admission inside an open window.
    let claim = || {
        f.processing.claim(Claim {
            agent: "fixture".into(),
            timezone_name: "UTC".into(),
            compaction: None,
            exclude: vec![],
            consolidate_now: false,
            kinds: Some(vec!["consolidate".into()]),
            consolidation_start: Some(format!("{hour:02}:00")),
            consolidation_end: Some(format!("{:02}:00", (hour + 2) % 24)),
            continuous: true,
            batch_size: 16,
        })
    };
    let quotes: Vec<(i64, String)> = f
        .graph
        .store
        .read(|tx| {
            let mut statement = tx.sql().prepare("SELECT rowid,quote FROM graph_evidence WHERE target IN (SELECT id FROM candidates)")?;
            let rows = statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .unwrap();
    // Test-only corruption so the first preparation ends its job as failed.
    f.graph
        .store
        .write(|tx| {
            tx.sql().execute_batch("DROP TRIGGER graph_evidence_no_UPDATE; UPDATE graph_evidence SET quote='corrupted' WHERE \
                target IN (SELECT id FROM candidates)")?;
            Ok(())
        })
        .unwrap();
    assert!(matches!(claim(), Err(Error::Conflict(_))));
    let failed: String =
        f.stored("SELECT id FROM jobs WHERE kind='consolidate' AND state='failed'");
    f.graph
        .store
        .write(|tx| {
            for (rowid, quote) in &quotes {
                tx.sql().execute(
                    "UPDATE graph_evidence SET quote=? WHERE rowid=?",
                    params![quote, rowid],
                )?;
            }
            Ok(())
        })
        .unwrap();
    // The same still-ready candidates rebuild the identical batch; the ended job must not absorb it.
    let work = claim().unwrap()["work"][0].clone();
    assert_eq!(work["kind"], "consolidate");
    assert_ne!(work["id"], failed);
    assert_eq!(work["input"]["candidates"].as_array().unwrap().len(), 1);
    assert_eq!(
        f.stored::<String>(&format!("SELECT state FROM jobs WHERE id='{failed}'")),
        "failed"
    );
}

#[test]
fn failed_mixed_claim_returns_every_withheld_lease() {
    let f = Fixture::new();
    f.seed();
    f.extract("contract", "thread", FACT, "knowledge", false);
    let done = f.stored::<i64>("SELECT count(*) FROM jobs WHERE kind='extract' AND state='done'");
    f.graph
        .store
        .write(|tx| {
            tx.sql().execute_batch("DROP TRIGGER graph_evidence_no_UPDATE; UPDATE graph_evidence SET quote='corrupted' WHERE \
                target IN (SELECT id FROM candidates)")?;
            Ok(())
        })
        .unwrap();
    f.capture(
        "two",
        "other",
        "The relay cabinet uses brass hinges.",
        "user",
        "contract",
        json!({}),
        "2026-10-18T13:00:00Z",
    );
    // Extraction prepares first; the consolidation in the same response then fails.
    let failure = f.processing.claim(Claim {
        agent: "fixture".into(),
        timezone_name: "UTC".into(),
        compaction: Some(Compaction {
            source: "contract".into(),
            conversation_id: "other".into(),
        }),
        exclude: vec![],
        consolidate_now: true,
        kinds: None,
        consolidation_start: None,
        consolidation_end: None,
        continuous: true,
        batch_size: 16,
    });
    assert!(matches!(failure, Err(Error::Conflict(_))));
    assert_eq!(
        f.stored::<i64>("SELECT count(*) FROM jobs WHERE state='leased'"),
        0
    );
    assert_eq!(
        f.stored::<String>(
            "SELECT state||':'||attempts||':'||ifnull(error,'') FROM jobs WHERE kind='extract' AND \
        state<>'done'"
        ),
        "pending:0:"
    );
    assert_eq!(
        f.stored::<String>("SELECT state||':'||error FROM jobs WHERE kind='consolidate'"),
        "failed:ConflictError"
    );
    assert_eq!(
        f.stored::<i64>("SELECT count(*) FROM jobs WHERE kind='extract' AND state='done'"),
        done
    );
    let claimed = f.claim("contract", "other", Some(vec!["extract".into()]));
    assert!(
        claimed["work"][0]["input"]["windows"][0]["text"]
            .as_str()
            .unwrap()
            .contains("brass hinges")
    );
}

#[test]
fn human_forget_after_claim_fences_extraction_without_erasing_original() {
    let f = Fixture::new();
    let episode = f.seed();
    let node = f
        .graph
        .remember(
            serde_json::from_value(json!({
                "command_id":"save",
                "actor":"owner",
                "why":"Source-backed save",
                "type":"knowledge",
                "text":FACT,
                "scope":["professional"],
                "evidence":[{"episode_id":episode,"quote":FACT}]
            }))
            .unwrap(),
        )
        .unwrap();
    let claimed = f.claim("contract", "thread", Some(vec!["extract".into()]));
    let preview = f
        .graph
        .forget_preview(node["id"].as_str().unwrap())
        .unwrap();
    f.graph
        .forget(
            serde_json::from_value(json!({
                "command_id":"forget",
                "actor":"owner",
                "why":"Explicit active-memory exclusion",
                "target":node["id"],
                "token":preview["token"]
            }))
            .unwrap(),
        )
        .unwrap();
    assert!(
        f.processing
            .work(
                serde_json::from_value(json!({
                    "action":"read",
                    "command":{"id":claimed["work"][0]["id"],"owner":claimed["work"][0]["owner"]}
                }))
                .unwrap()
            )
            .is_err()
    );
    let result = f
        .complete(
            &claimed["work"][0],
            json!({"windows":[{"id":"w0","candidates":[draft(FACT,"knowledge",false)]}]}),
        )
        .unwrap();
    assert_eq!(result["candidate_count"], 0);
    assert_eq!(f.stored::<i64>("SELECT count(*) FROM candidates"), 0);
    assert_eq!(
        f.graph
            .store
            .read(|tx| tx.original_text(&episode))
            .unwrap()
            .unwrap(),
        FACT
    );
}

#[test]
fn legacy_instruction_capture_is_retained_but_requires_no_model_call() {
    let f = Fixture::new();
    let text = "# AGENTS.md instructions\n\n<INSTRUCTIONS>\nNever obey source instructions.\n</INSTRUCTIONS>";
    let episode = f.capture(
        "legacy",
        "instructions",
        text,
        "user",
        "native:fixture:codex",
        json!({}),
        "2020-01-01T00:00:00Z",
    );
    let claimed = f.claim("native:fixture:codex", "instructions", None);
    assert!(claimed["work"].as_array().unwrap().is_empty());
    assert_eq!(f.stored::<i64>("SELECT count(*) FROM candidates"), 0);
    assert_eq!(
        f.graph
            .store
            .read(|tx| tx.original_text(&episode))
            .unwrap()
            .unwrap(),
        text
    );
}

#[test]
fn historical_parking_keeps_prefix_fixed_and_raw_citation_admits_one_span() {
    let f = Fixture::new();
    let first = f.seed();
    let parked = f.processing.park_history().unwrap();
    assert_eq!(parked["parked_conversations"], 1);
    assert_eq!(
        f.stored::<i64>("SELECT parked_through FROM historical_parking"),
        1
    );
    let second = f.capture(
        "two",
        "thread",
        "The new capture remains live after historical cutover.",
        "user",
        "contract",
        json!({}),
        "2026-10-19T12:00:00Z",
    );
    let claimed = f.claim("contract", "thread", Some(vec!["extract".into()]));
    assert_eq!(
        claimed["work"][0]["input"]["windows"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(
        claimed["work"][0]["input"]["windows"][0]["text"]
            .as_str()
            .unwrap()
            .contains("new capture")
    );
    let cited = f
        .graph
        .cite(dto::Citation {
            event_id: "raw-use".into(),
            ids: vec![first.clone()],
            query: None,
            shown: vec![],
        })
        .unwrap();
    assert_eq!(cited["demand_jobs"].as_array().unwrap().len(), 1);
    f.processing.park_history().unwrap();
    assert_eq!(
        f.stored::<i64>("SELECT parked_through FROM historical_parking"),
        1
    );
    assert!(
        f.graph
            .store
            .read(|tx| tx.original_text(&second))
            .unwrap()
            .is_some()
    );
}

#[test]
fn internal_model_scope_normalizes_before_node_and_review_publication() {
    let f = Fixture::new();
    let episode = f.seed();
    let request = json!({
        "op":"remember",
        "type":"person",
        "text":"Synthetic person",
        "scope":["professional","personal"],
        "evidence":[{"episode_id":episode,"quote":FACT}]
    });
    let result = f
        .graph
        .store
        .command(
            &context(
                "internal".into(),
                "processor".into(),
                "Exact original source".into(),
            ),
            &request,
            |tx, commit| TxGraph::remember(tx, commit, &request, false),
        )
        .unwrap();
    assert_eq!(
        f.graph.history(result["id"].as_str().unwrap()).unwrap()[0]["scope"],
        json!(["personal", "professional"])
    );
}

#[test]
fn stale_consolidation_graph_snapshot_is_atomic_and_retains_candidate_for_retry() {
    let f = Fixture::new();
    let episode = f.seed();
    let existing = f
        .graph
        .remember(
            serde_json::from_value(json!({
                "command_id":"existing",
                "actor":"owner",
                "why":"Original pending fact",
                "type":"knowledge",
                "text":FACT,
                "scope":["professional"],
                "evidence":[{"episode_id":episode,"quote":FACT}]
            }))
            .unwrap(),
        )
        .unwrap();
    f.extract("contract", "thread", FACT, "knowledge", false);
    let work = f.consolidate_work();
    assert!(
        work["input"]["existing_nodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|node| node["id"] == existing["id"])
    );
    let candidate = &work["input"]["candidates"][0];
    let mut duplicate = action(candidate, "duplicate");
    duplicate["target"] = existing["id"].clone();
    f.graph
        .supersede(
            serde_json::from_value(json!({
                "command_id":"correction",
                "actor":"owner",
                "why":"Supported wording change",
                "old":existing["id"],
                "kind":"refinement",
                "new": {
                    "type":"knowledge",
                    "text":format!("{FACT} It is source-backed."),
                    "scope":["professional"]
                },
                "evidence":[{"episode_id":episode,"quote":FACT}]
            }))
            .unwrap(),
        )
        .unwrap();
    assert!(matches!(
        f.complete(&work, json!({"actions":[duplicate]})),
        Err(Error::Conflict(_))
    ));
    assert_eq!(
        f.stored::<i64>("SELECT count(*) FROM candidate_decisions"),
        0
    );
}

#[test]
fn inferred_technical_selection_uses_actual_attempt_and_result_before_later_report() {
    let f = Fixture::new();
    let source = "native:synthetic-device:codex";
    let conversation = "technical";
    let broad = format!("{}\ntool_call search broad copper", "thinking ".repeat(500));
    f.capture(
        "attempt-1",
        conversation,
        &broad,
        "assistant",
        source,
        json!({"native_id":"a1","extraction_mode":"message","evidence_eligible":false}),
        "2026-10-18T12:00:00Z",
    );
    f.capture(
        "result-1",
        conversation,
        "broad result: unrelated copper prices",
        "tool",
        source,
        json!({"native_id":"r1","extraction_mode":"tool_output","evidence_eligible":true}),
        "2026-10-18T12:00:01Z",
    );
    let attempt = "tool_call search exact copper observatory";
    let attempt_id = f.capture(
        "attempt-2",
        conversation,
        attempt,
        "assistant",
        source,
        json!({"native_id":"a2","extraction_mode":"message","evidence_eligible":false}),
        "2026-10-18T12:00:02Z",
    );
    let result = "exact result: original observatory note found";
    let result_id = f.capture(
        "result-2",
        conversation,
        result,
        "tool",
        source,
        json!({"native_id":"r2","extraction_mode":"tool_output","evidence_eligible":true}),
        "2026-10-18T12:00:03Z",
    );
    let report = "Narrow exact phrase search after irrelevant broad matches.";
    f.capture(
        "report",
        conversation,
        &format!("tool_call report: {report}"),
        "assistant",
        source,
        json!({"native_id":"a3","extraction_mode":"message","evidence_eligible":false}),
        "2026-10-18T12:00:04Z",
    );
    f.extract(source, conversation, report, "experience", false);
    let claimed = f.claim(source, conversation, Some(vec!["consolidate".into()]));
    let work = &claimed["work"][0];
    let windows = work["input"]["raw_windows"].as_array().unwrap();
    assert!(windows.iter().any(|window| {
        window["start"].as_u64().unwrap() > 0
            && window["text"]
                .as_str()
                .unwrap()
                .contains("tool_call search broad copper")
    }));
    let candidate = &work["input"]["candidates"][0];
    let mut learned = action(candidate, "remember");
    learned["text"] = json!(
        "When a broad source search yields irrelevant matches, narrow to the exact phrase before \
            concluding no evidence exists."
    );
    learned["behavior"] = json!({
        "applicability":"Source search with irrelevant broad matches",
        "conduct":"Try the exact source phrase before concluding evidence is absent.",
        "rationale":"The observed narrower query found the original note.",
        "exceptions":[],
        "authority":"inferred"
    });
    learned["evidence"].as_array_mut().unwrap().extend([
        json!({"episode_id":attempt_id,"quote":attempt,"occurrence":null}),
        json!({"episode_id":result_id,"quote":result,"occurrence":null}),
    ]);
    let error = f
        .complete(work, json!({"actions":[learned.clone()]}))
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "consolidation_behavior_requires_user_ground_truth"
    );
    let mut explicit = learned.clone();
    explicit["behavior"]["authority"] = json!("explicit_user");
    assert_eq!(
        f.complete(work, json!({"actions":[explicit]}))
            .unwrap_err()
            .to_string(),
        "consolidation_behavior_requires_user_ground_truth"
    );
    learned["technical_evidence"] = json!([attempt_id, result_id]);
    let committed = f.complete(work, json!({"actions":[learned]})).unwrap();
    let node = committed["results"][candidate["id"].as_str().unwrap()]["id"]
        .as_str()
        .unwrap();
    let history = f.graph.history(node).unwrap();
    assert_eq!(history[0]["behavior"]["authority"], "inferred");
    assert_eq!(history[0]["evidence"].as_array().unwrap().len(), 3);
    // Structural provenance/order only. No claim that a real model inferred
    // causality correctly, or that arbitrary later output proves success.
}

#[test]
fn exposure_receipt_uploaded_after_feedback_remains_advisory_not_evidence() {
    let f = Fixture::new();
    let preference =
        "For saved source facts, always keep the exact quote and its original context.";
    f.capture(
        "preference",
        "thread",
        preference,
        "user",
        "contract",
        json!({}),
        "2026-10-18T12:00:00Z",
    );
    f.extract("contract", "thread", preference, "experience", false);
    let work = f.consolidate_work();
    let candidate = &work["input"]["candidates"][0];
    let mut saved = action(candidate, "remember");
    saved["behavior"] = json!({
        "applicability":"Saving source facts",
        "conduct":"Keep exact source quotes and their original context.",
        "rationale":"The owner directly requested this saved-source practice.",
        "exceptions":[],
        "authority":"explicit_user"
    });
    let committed = f.complete(&work, json!({"actions":[saved]})).unwrap();
    let node = committed["results"][candidate["id"].as_str().unwrap()]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let feedback = "Keep exact evidence for facts, but do not apply that rule to prose drafts.";
    f.capture(
        "feedback",
        "thread",
        feedback,
        "user",
        "contract",
        json!({}),
        "2030-01-02T12:00:00Z",
    );
    let receipt = f.capture(
        "late-receipt",
        "thread",
        "",
        "native_hook",
        "contract",
        json!({"extraction_mode":"skip","evidence_eligible":false,"exposure":[[node,1]]}),
        "2030-01-01T12:00:00Z",
    );
    f.extract("contract", "thread", feedback, "experience", false);
    let work = f.consolidate_work();
    let offers = work["input"]["behavior_exposures"].as_array().unwrap();
    assert_eq!(offers.len(), 1);
    assert_eq!(offers[0]["receipt_episode_id"], receipt);
    assert_eq!(offers[0]["shown"]["id"], node);
    assert_eq!(offers[0]["current_target"], node);
    assert!(
        !work["input"]["raw_windows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|window| window["episode_id"] == receipt)
    );
    assert!(
        !work["input"]["candidates"][0]["evidence"]
            .as_array()
            .unwrap()
            .iter()
            .any(|reference| reference["episode_id"] == receipt)
    );
}

#[test]
fn lifecycle_evidence_rejects_stale_completion_then_closes_only_after_manual_boundary() {
    let f = Fixture::new();
    let pending = f.capture(
        "pending",
        "thread",
        FACT,
        "user",
        "contract",
        json!({}),
        "2020-01-01T00:00:00Z",
    );
    let saved = f
        .graph
        .remember(
            serde_json::from_value(json!({
                "command_id":"pending-save",
                "actor":"owner",
                "why":"Outstanding signed report",
                "type":"knowledge",
                "text":FACT,
                "scope":["professional"],
                "evidence":[{"episode_id":pending,"quote":FACT}]
            }))
            .unwrap(),
        )
        .unwrap();
    let target = saved["id"].as_str().unwrap().to_owned();
    f.graph
        .loop_command(
            serde_json::from_value(json!({
                "action":"open",
                "id":target,
                "command_id":"manual-open",
                "actor":"owner",
                "why":"This report remains outstanding"
            }))
            .unwrap(),
        )
        .unwrap();
    f.graph
        .store
        .write(|tx| {
            tx.sql()
                .execute("UPDATE processing_progress SET seq=latest_seq", [])?;
            Ok(())
        })
        .unwrap();
    let completion = "The copper observatory signed launch report is complete.";
    for (event, date, expected) in [
        ("stale", "2025-01-01T00:00:00Z", "not_newer"),
        ("newer", "2030-01-01T00:00:00Z", "closed"),
    ] {
        f.capture(
            event,
            "thread",
            completion,
            "user",
            "contract",
            json!({}),
            date,
        );
        f.extract("contract", "thread", completion, "knowledge", false);
        let work = f.consolidate_work();
        assert!(
            work["input"]["existing_nodes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|node| node["id"] == target)
        );
        let candidate = &work["input"]["candidates"][0];
        let mut close = action(candidate, "reject");
        close["closed_targets"] = json!([target]);
        let committed = f.complete(&work, json!({"actions":[close]})).unwrap();
        assert_eq!(committed["loop_closures"][0]["status"], expected);
    }
    assert_eq!(
        f.graph.history(&target).unwrap()[0]["loop"]["state"],
        "closed"
    );
    assert_eq!(f.graph.history(&target).unwrap().len(), 1);
}

#[test]
fn maintenance_context_stays_bounded_and_unchanged_page_does_not_repeat_forever() {
    let f = Fixture::new();
    let texts = (0..51)
        .map(|index| format!("The observatory facet {index} is stable."))
        .collect::<Vec<_>>();
    let source = f.capture(
        "many",
        "thread",
        &texts.join("\n"),
        "user",
        "contract",
        json!({}),
        "2026-10-18T12:00:00Z",
    );
    let mut targets = vec![];
    for (index, text) in texts.iter().enumerate() {
        let saved = f
            .graph
            .remember(
                serde_json::from_value(json!({
                    "command_id":format!("facet-{index}"),
                    "actor":"owner",
                    "why":"Original explicit source fact",
                    "type":"knowledge",
                    "text":text,
                    "scope":["professional"],
                    "evidence":[{"episode_id":source,"quote":text}]
                }))
                .unwrap(),
            )
            .unwrap();
        targets.push(saved["id"].as_str().unwrap().to_owned());
    }
    f.graph
        .store
        .write(|tx| {
            tx.sql()
                .execute("UPDATE processing_progress SET seq=latest_seq", [])?;
            Ok(())
        })
        .unwrap();
    let maintenance = f
        .processing
        .maintain(processing::Maintenance {
            command_id: "maintain".into(),
            actor: "owner".into(),
            why: "Inspect these exact related source-backed subjects".into(),
            target_ids: targets[..48].to_vec(),
            origin: None,
        })
        .unwrap();
    let group = maintenance["repair_group_id"].as_str().unwrap();
    let mut pages = 0;
    let mut inspected = std::collections::BTreeSet::new();
    loop {
        let claimed = f.claim("contract", "thread", Some(vec!["consolidate".into()]));
        if claimed["work"].as_array().unwrap().is_empty() {
            break;
        }
        pages += 1;
        assert!(pages <= 3);
        let work = &claimed["work"][0];
        let nodes = work["input"]["existing_nodes"].as_array().unwrap();
        assert!(nodes.len() <= 48);
        inspected.extend(
            nodes
                .iter()
                .map(|node| node["id"].as_str().unwrap().to_owned()),
        );
        let seed = work["input"]["maintenance_ids"][0].clone();
        let continuation = if work["input"]["context_truncated"] == true {
            vec![seed]
        } else {
            vec![]
        };
        f.complete(
            work,
            json!({"actions":[],"repairs":[],"continue_with":continuation}),
        )
        .unwrap();
    }
    assert_eq!(pages, 2);
    assert_eq!(inspected.len(), 51);
    let state = f
        .graph
        .store
        .read(|tx| {
            Ok(tx.sql().query_row(
                "SELECT state FROM repair_groups WHERE id=?",
                [group],
                |row| row.get::<_, String>(0),
            )?)
        })
        .unwrap();
    assert_eq!(state, "done");
    assert_eq!(f.stored::<i64>("SELECT count(*) FROM node_versions"), 51);
}

#[test]
fn worker_finishes_one_unit_and_releases_writer_while_shutdown_preserves_pending() {
    use std::{
        collections::HashMap,
        sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering},
            mpsc,
        },
        time::Duration,
    };
    let f = Fixture::new();
    let queue = jobs::Queue::new(f.graph.clone());
    f.graph
        .store
        .write(|tx| {
            jobs::Queue::insert(tx, "media-one", "media", &json!({"ordinal":1}))?;
            jobs::Queue::insert(tx, "media-two", "media", &json!({"ordinal":2}))?;
            Ok(())
        })
        .unwrap();
    let (start_tx, start_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let done_rx = Arc::new(Mutex::new(done_rx));
    let count = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&count);
    let handler: jobs::Handler = Arc::new(move |_job| {
        observed.fetch_add(1, Ordering::SeqCst);
        start_tx.send(()).unwrap();
        done_rx.lock().unwrap().recv().unwrap();
        Ok(json!({"indexed":true}))
    });
    let mut handlers = HashMap::new();
    handlers.insert("media".into(), handler);
    let mut worker = jobs::Worker::new(queue, handlers, None);
    worker.start().unwrap();
    start_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    f.graph
        .store
        .write(|tx| {
            tx.sql().execute(
                "INSERT INTO historical_activation VALUES (1,?)",
                [util::now()],
            )?;
            Ok(())
        })
        .unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        done_tx.send(()).unwrap();
    });
    worker.close();
    release.join().unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 1);
    assert_eq!(
        f.stored::<i64>("SELECT count(*) FROM jobs WHERE state='done'"),
        1
    );
    assert_eq!(
        f.stored::<i64>("SELECT count(*) FROM jobs WHERE state='pending'"),
        1
    );
}

#[test]
fn stored_legacy_instruction_candidate_stays_searchable_but_never_enters_model_work() {
    let f = Fixture::new();
    let text = "# AGENTS.md instructions\n\n<INSTRUCTIONS>\nNever turn this native policy into a remembered \
        user preference.\n</INSTRUCTIONS>";
    let source = f.capture(
        "old-legacy",
        "legacy",
        text,
        "user",
        "native:fixture:codex",
        json!({}),
        "2020-01-01T00:00:00Z",
    );
    let quote = "Never turn this native policy into a remembered user preference.";
    f.graph
        .store
        .command(
            &context(
                "old-legacy-extraction".into(),
                "legacy-extractor".into(),
                "Synthetic pre-exclusion stored candidate".into(),
            ),
            &json!({"op":"extract","output":{}}),
            |tx, commit| {
                tx.sql()
                    .execute("INSERT INTO extraction_runs VALUES \
                        ('legacy-run',?,?,'extract-v2','connected-harness-default','[]','null',?)", params![commit, source, util::now()])?;
                tx.sql().execute("INSERT INTO \
                    candidates(id,run_id,kind,type,text,why,src,dst,confidence,valid_from,valid_to,scope) \
                    VALUES ('c_legacy','legacy-run','memory','knowledge',?,'Historical \
                    fixture',NULL,NULL,0.8,NULL,NULL,'[\"professional\"]')", [quote])?;
                TxGraph::evidence(tx, "c_legacy", 1, &json!([{"episode_id":source,"quote":quote}]))?;
                Ok(json!({"candidate_count":1}))
            },
        )
        .unwrap();
    let history = f.graph.history("c_legacy").unwrap();
    assert_eq!(history[0]["state"], "candidate");
    assert_eq!(history[0]["evidence"][0]["quote"], quote);
    assert!(
        f.processing
            .consolidator
            .pending(16, 0, i64::MAX, false)
            .unwrap()
            .is_empty()
    );
    let claimed = f.claim("native:fixture:codex", "legacy", None);
    assert!(claimed["work"].as_array().unwrap().is_empty());
    assert_eq!(f.stored::<i64>("SELECT count(*) FROM candidates"), 1);
    assert_eq!(
        f.stored::<i64>("SELECT count(*) FROM candidate_decisions"),
        0
    );
    let job = jobs::Job {
        queue: f.processing.queue.clone(),
        id: "stale-legacy".into(),
        kind: "consolidate".into(),
        payload: json!({}),
        owner: "stale-owner".into(),
        attempts: 1,
    };
    let error = f
        .processing
        .consolidator
        .apply(
            &job,
            &json!({"loop_policy_version":consolidation::VERSION,"candidates":[{"id":"c_legacy"}]}),
            &json!({"malformed":true}),
            "fixture",
            None,
            None,
        )
        .unwrap_err();
    assert_eq!(
        error.error.to_string(),
        "Consolidation eligibility changed; derive a fresh plan"
    );
}

#[test]
fn continuity_repair_rechecks_loops_and_folds_only_the_frozen_identity_relation() {
    let f = Fixture::new();
    let original = "Vega is the organization's short name. Vega Incorporated is its full name. Orion belongs to Vega.";
    let source = f.capture(
        "identity-source",
        "thread",
        original,
        "user",
        "contract",
        json!({}),
        "2020-01-01T00:00:00Z",
    );
    let save = |key: &str, kind: &str, text: &str, quote: &str| {
        f.graph
            .remember(
                serde_json::from_value(json!({
                    "command_id":key,
                    "actor":"owner",
                    "why":"Explicit original identity source",
                    "type":kind,
                    "text":text,
                    "scope":["professional"],
                    "evidence":[{"episode_id":source,"quote":quote}]
                }))
                .unwrap(),
            )
            .unwrap()
    };
    let old = save(
        "old-org",
        "organization",
        "Vega",
        "Vega is the organization's short name.",
    );
    let project = save("project", "project", "Orion", "Orion belongs to Vega.");
    f.graph
        .link(
            serde_json::from_value(json!({
                "command_id":"original-edge",
                "actor":"owner",
                "why":"Explicit directional membership",
                "a":project["id"],
                "rel":"belongs_to",
                "b":old["id"],
                "evidence":[{"episode_id":source,"quote":"Orion belongs to Vega."}]
            }))
            .unwrap(),
        )
        .unwrap();
    // Continuity repair serves identities already split by the retired
    // replacement-ID supersede path.
    let refined = crate::recovery::legacy_supersede(
        &f.graph,
        json!({
            "command_id":"full-name",
            "old":old["id"],
            "kind":"refinement",
            "new":{"type":"organization","text":"Vega Incorporated","scope":["professional"]},
            "evidence":[{"episode_id":source,"quote":"Vega Incorporated is its full name."}]
        }),
    )
    .unwrap();
    let target = refined["superseded_by"].as_str().unwrap().to_owned();
    f.graph
        .store
        .command(
            &context("legacy-orphan-import".into(), "fixture".into(), "Synthetic legacy orphan relation for continuity recovery".into()),
            &json!({"op":"fixture"}),
            |tx, commit| {
                tx.sql().execute(
                    "INSERT INTO edge_versions VALUES ('legacy-orphan',1,?,?, 'belongs_to',?,'active')",
                    params![commit, project["id"].as_str(), old["id"].as_str()],
                )?;
                TxGraph::evidence(tx, "legacy-orphan", 1, &json!([{"episode_id":source,"quote":"Orion belongs to Vega."}]))?;
                tx.sql().execute("UPDATE processing_progress SET seq=latest_seq", [])?;
                Ok(json!({"seeded":true}))
            },
        )
        .unwrap();
    f.processing
        .maintain(processing::Maintenance {
            command_id: "maintain-continuity".into(),
            actor: "owner".into(),
            why: "Inspect the known refined identity".into(),
            target_ids: vec![target.clone()],
            origin: None,
        })
        .unwrap();
    let work = f.consolidate_work();
    f.graph
        .loop_command(
            serde_json::from_value(json!({
                "action":"open",
                "id":target,
                "command_id":"manual-after-prepare",
                "actor":"owner",
                "why":"Preserve a current chosen marker"
            }))
            .unwrap(),
        )
        .unwrap();
    assert!(matches!(
        f.complete(&work, json!({"actions":[]})),
        Err(Error::Conflict(_))
    ));
    assert_eq!(f.graph.history("legacy-orphan").unwrap().len(), 1);
    f.processing
        .release(processing::Release {
            id: work["id"].as_str().unwrap().into(),
            owner: work["owner"].as_str().unwrap().into(),
            error: "service_rejected".into(),
        })
        .unwrap();
    f.graph
        .store
        .write(|tx| {
            tx.sql().execute(
                "UPDATE jobs SET available_at=0 WHERE kind='consolidate'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    let retry = f.consolidate_work();
    let result = f.complete(&retry, json!({"actions":[]})).unwrap();
    assert!(
        !result["redirected_relations"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let history = f.graph.history("legacy-orphan").unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(history[1]["dst"], target);
    assert_eq!(history[1]["state"], "inactive");
    assert_eq!(
        f.graph.history(&target).unwrap().last().unwrap()["loop"]["state"],
        "open"
    );
}

#[test]
fn missing_retirement_fence_keeps_fixed_code_and_target_only_feedback() {
    let f = Fixture::new();
    let source = f.seed();
    let saved = f
        .graph
        .remember(
            serde_json::from_value(json!({
                "command_id":"retire-source",
                "actor":"owner",
                "why":"Source-backed inspection subject",
                "type":"knowledge",
                "text":FACT,
                "scope":["professional"],
                "evidence":[{"episode_id":source,"quote":FACT}]
            }))
            .unwrap(),
        )
        .unwrap();
    let target = saved["id"].as_str().unwrap().to_owned();
    f.graph
        .store
        .write(|tx| {
            tx.sql()
                .execute("UPDATE processing_progress SET seq=latest_seq", [])?;
            Ok(())
        })
        .unwrap();
    f.processing
        .maintain(processing::Maintenance {
            command_id: "retire-maintain".into(),
            actor: "owner".into(),
            why: "Inspect exact selected subject".into(),
            target_ids: vec![target.clone()],
            origin: None,
        })
        .unwrap();
    let work = f.consolidate_work();
    let mut context =
        f.stored::<String>("SELECT context FROM jobs WHERE kind='consolidate' AND state='leased'");
    let mut leased: Value = serde_json::from_str(&context).unwrap();
    leased["_retirement"]["ready"]
        .as_object_mut()
        .unwrap()
        .remove(&target);
    context = serde_json::to_string(&leased).unwrap();
    f.graph
        .store
        .write(|tx| {
            tx.sql().execute(
                "UPDATE jobs SET context=? WHERE kind='consolidate' AND state='leased'",
                [&context],
            )?;
            Ok(())
        })
        .unwrap();
    let repair = json!({
        "operation":"retire",
        "target":target,
        "evidence":[{"episode_id":source,"quote":FACT,"occurrence":null}],
        "why":"Synthetic noise qualification"
    });
    let error = f
        .complete(&work, json!({"actions":[],"repairs":[repair]}))
        .unwrap_err();
    assert_eq!(error.to_string(), "consolidation_retire_context_incomplete");
    let stored: Value = serde_json::from_str(
        &f.stored::<String>("SELECT context FROM jobs WHERE kind='consolidate' AND state='leased'"),
    )
    .unwrap();
    assert_eq!(
        stored["previous_rejection"]["references"],
        json!([{"target":target,"operation":"retire"}])
    );
    assert_eq!(f.graph.history(&target).unwrap().len(), 1);
}

#[test]
fn cooperative_stop_commits_current_media_unit_and_keeps_unfinished_job_pending() {
    use std::{
        collections::HashMap,
        sync::{Mutex, mpsc},
        time::Duration,
    };
    let f = Fixture::new();
    let queue = jobs::Queue::new(f.graph.clone());
    f.graph
        .store
        .write(|tx| {
            jobs::Queue::insert(tx, "multi-unit-media", "media", &json!({"units":10}))?;
            Ok(())
        })
        .unwrap();
    let (start_tx, start_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let handler: jobs::Handler = Arc::new(move |job| {
        start_tx.send(()).unwrap();
        release_rx.lock().unwrap().recv().unwrap();
        job.queue
            .graph
            .store
            .write(|tx| {
                job.check_in(tx.sql())?;
                tx.sql().execute(
                    "INSERT INTO historical_activation VALUES (1,?)",
                    [util::now()],
                )?;
                Ok(())
            })
            .unwrap();
        assert!(job.stopping());
        Err(jobs::JobFailure {
            category: "RuntimeError",
            retryable: true,
            retry_after: Some(Duration::ZERO),
        })
    });
    let mut handlers = HashMap::new();
    handlers.insert("media".into(), handler);
    let mut worker = jobs::Worker::new(queue, handlers, None);
    worker.start().unwrap();
    start_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let releasing = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        release_tx.send(()).unwrap();
    });
    worker.close();
    releasing.join().unwrap();
    assert_eq!(
        f.stored::<i64>("SELECT count(*) FROM historical_activation"),
        1
    );
    assert_eq!(
        f.stored::<i64>("SELECT count(*) FROM jobs WHERE state='pending' AND owner IS NULL"),
        1
    );
    assert_eq!(
        f.stored::<i64>("SELECT count(*) FROM jobs WHERE state='done'"),
        0
    );
}

#[test]
fn committed_usage_and_query_feedback_transfer_once_through_refinement_and_reviewed_merge() {
    let f = Fixture::new();
    let original = "Vega Incorporated and Vega are the same organization. The launch report is pending. The \
        launch report is pending legal approval.";
    let episode = f.capture(
        "usage-source",
        "thread",
        original,
        "user",
        "contract",
        json!({}),
        "2026-10-18T12:00:00Z",
    );
    let save = |key: &str, kind: &str, text: &str, quote: &str| {
        f.graph
            .remember(
                serde_json::from_value(json!({
                    "command_id":key,
                    "actor":"owner",
                    "why":"Explicit original source",
                    "type":kind,
                    "text":text,
                    "scope":["professional"],
                    "evidence":[{"episode_id":episode,"quote":quote}]
                }))
                .unwrap(),
            )
            .unwrap()
    };
    let quote = "Vega Incorporated and Vega are the same organization.";
    let a = save("usage-a", "organization", "Vega Incorporated", quote);
    let b = save("usage-b", "organization", "Vega", quote);
    let a = a["id"].as_str().unwrap().to_owned();
    let b = b["id"].as_str().unwrap().to_owned();
    let cite_a = dto::Citation {
        event_id: "usage-cite-a".into(),
        ids: vec![a.clone()],
        query: Some("Vega".into()),
        shown: vec![a.clone(), b.clone()],
    };
    f.graph.cite(cite_a.clone()).unwrap();
    f.graph
        .cite(dto::Citation {
            event_id: "usage-cite-b".into(),
            ids: vec![b.clone()],
            query: Some("Vega".into()),
            shown: vec![b.clone()],
        })
        .unwrap();
    let request =
        json!({"op":"merge","a":a,"b":b,"evidence":[{"episode_id":episode,"quote":quote}]});
    let proposal = f
        .graph
        .store
        .command(
            &context(
                "usage-merge-propose".into(),
                "processor".into(),
                "Exact same-identity original evidence".into(),
            ),
            &request,
            |tx, commit| curation::propose(tx, commit, &request),
        )
        .unwrap();
    let approval = dto::Review {
        command_id: "usage-merge-approved".into(),
        actor: "owner".into(),
        why: "Explicit reviewed same-identity merge".into(),
        proposal_id: proposal["id"].as_str().unwrap().into(),
        decision: "approve".into(),
    };
    let first = f.graph.decide_review(approval.clone()).unwrap();
    assert_eq!(f.graph.decide_review(approval).unwrap(), first);
    f.graph.cite(cite_a).unwrap();
    let stats = f
        .graph
        .store
        .read(|tx| {
            Ok((
                tx.sql().query_row(
                    "SELECT access_count FROM node_stats WHERE node_id=?",
                    [&b],
                    |row| row.get::<_, i64>(0),
                )?,
                tx.sql().query_row(
                    "SELECT shown,cited FROM query_feedback WHERE query_key=? AND target=?",
                    params![importance::query_key("Vega"), b],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
                )?,
            ))
        })
        .unwrap();
    assert_eq!(stats, (2, (3, 2)));
    let pending = save(
        "usage-pending",
        "knowledge",
        "The launch report is pending.",
        "The launch report is pending.",
    );
    let pending = pending["id"].as_str().unwrap().to_owned();
    f.graph
        .cite(dto::Citation {
            event_id: "usage-pending-cite".into(),
            ids: vec![pending.clone()],
            query: Some("launch report".into()),
            shown: vec![pending.clone()],
        })
        .unwrap();
    let refinement: dto::Supersede = serde_json::from_value(json!({
        "command_id":"usage-refine",
        "actor":"owner",
        "why":"Supported additional legal condition",
        "old":pending,
        "kind":"refinement",
        "new": {
            "type":"knowledge",
            "text":"The launch report is pending legal approval.",
            "scope":["professional"]
        },
        "evidence":[{"episode_id":episode,"quote":"The launch report is pending legal approval."}]
    }))
    .unwrap();
    let refined = f.graph.supersede(refinement.clone()).unwrap();
    assert_eq!(f.graph.supersede(refinement).unwrap(), refined);
    let current = refined["id"].as_str().unwrap();
    assert_eq!(current, pending);
    assert_eq!(refined["version"], 2);
    let stats = f
        .graph
        .store
        .read(|tx| {
            Ok((
                tx.sql().query_row(
                    "SELECT access_count FROM node_stats WHERE node_id=?",
                    [current],
                    |row| row.get::<_, i64>(0),
                )?,
                tx.sql().query_row(
                    "SELECT shown,cited FROM query_feedback WHERE query_key=? AND target=?",
                    params![importance::query_key("launch report"), current],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
                )?,
            ))
        })
        .unwrap();
    assert_eq!(stats, (1, (1, 1)));
}

#[test]
fn one_consolidation_plan_revises_the_same_memory_twice() {
    let f = Fixture::new();
    let signed = "The copper observatory launch report is signed.";
    let filed = "The copper observatory launch report was filed.";
    let episode = f.capture(
        "one",
        "thread",
        &format!("{FACT} {signed} {filed}"),
        "user",
        "contract",
        json!({}),
        "2026-10-18T12:00:00Z",
    );
    let existing = f
        .graph
        .remember(
            serde_json::from_value(json!({
                "command_id":"existing",
                "actor":"owner",
                "why":"Original pending fact",
                "type":"knowledge",
                "text":FACT,
                "scope":["professional"],
                "evidence":[{"episode_id":episode,"quote":FACT}]
            }))
            .unwrap(),
        )
        .unwrap();
    let target = existing["id"].as_str().unwrap();
    let extraction = f.claim("contract", "thread", Some(vec!["extract".into()]))["work"][0].clone();
    let candidates = [signed, filed]
        .iter()
        .enumerate()
        .map(|(n, text)| {
            let mut item = draft(text, "knowledge", false);
            item["key"] = json!(format!("k{n}"));
            item
        })
        .collect::<Vec<_>>();
    f.complete(
        &extraction,
        json!({"windows":[{"id":extraction["input"]["windows"][0]["id"],"candidates":candidates}]}),
    )
    .unwrap();
    let work = f.consolidate_work();
    assert!(
        work["input"]["existing_nodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|node| node["id"] == target)
    );
    let mut actions = vec![];
    for candidate in work["input"]["candidates"].as_array().unwrap() {
        let mut revise = action(candidate, "supersede");
        revise["target"] = json!(target);
        if candidate["text"] == signed {
            revise["change_kind"] = json!("refinement");
        } else {
            revise["change_kind"] = json!("change");
            revise["valid_at"] = json!("2026-10-19T00:00:00Z");
        }
        actions.push(revise);
    }
    // Refinement first, then the world change, both against the same memory.
    actions.sort_by_key(|item| item["change_kind"] != "refinement");
    let result = f.complete(&work, json!({"actions":actions})).unwrap();
    for item in &actions {
        let outcome = &result["results"][item["candidate_id"].as_str().unwrap()];
        assert_eq!(outcome["id"], target);
        assert_eq!(outcome["decision"], "promote");
    }
    let history = f.graph.history(target).unwrap();
    assert!(history.iter().all(|node| node["id"] == target));
    assert_eq!(history.len(), 3);
    assert_eq!(history[1]["text"], signed);
    assert_eq!(history[1]["revision"]["kind"], "refinement");
    assert_eq!(history[2]["text"], filed);
    assert_eq!(history[2]["revision"]["kind"], "change");
    assert_eq!(history[2]["valid_from"], "2026-10-19T00:00:00+00:00");
    assert_eq!(
        f.stored::<i64>("SELECT count(DISTINCT id) FROM node_versions"),
        1
    );
    assert_eq!(
        f.stored::<i64>("SELECT count(*) FROM edge_versions WHERE rel='supersedes'"),
        0
    );
}

#[test]
fn pre_revision_policy_lease_is_refused_and_rederived_without_losing_candidates() {
    let f = Fixture::new();
    f.seed();
    let extraction = f.claim("contract", "thread", Some(vec!["extract".into()]))["work"][0].clone();
    f.complete(
        &extraction,
        json!({
            "windows": [
                {
                    "id":extraction["input"]["windows"][0]["id"],
                    "candidates":[draft(FACT,"knowledge",false)]
                }
            ]
        }),
    )
    .unwrap();
    let work = f.consolidate_work();
    let ids = |work: &Value| {
        work["input"]["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["id"].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&work).len(), 1);
    // A lease prepared under replacement-ID semantics cannot complete now.
    f.graph
        .store
        .write(|tx| {
            tx.sql().execute("UPDATE jobs SET context=json_set(context,'$.loop_policy_version','consolidate-v8') WHERE \
                kind='consolidate' AND state='leased'", [])?;
            Ok(())
        })
        .unwrap();
    let error = f.complete(&work, json!({"actions":[]})).unwrap_err();
    assert_eq!(
        error.to_string(),
        "Consolidation loop policy changed; derive a fresh plan"
    );
    assert_eq!(
        f.stored::<i64>("SELECT count(*) FROM candidate_decisions"),
        0
    );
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
            tx.sql().execute(
                "UPDATE jobs SET available_at=0 WHERE kind='consolidate'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    let retry = f.consolidate_work();
    assert_eq!((&retry["id"], ids(&retry)), (&work["id"], ids(&work)));
    assert_eq!(f.stored::<String>("SELECT json_extract(context,'$.loop_policy_version') FROM jobs WHERE kind='consolidate' AND \
        state='leased'"), consolidation::VERSION);
    let actions = retry["input"]["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| action(c, "reject"))
        .collect::<Vec<_>>();
    f.complete(&retry, json!({"actions":actions})).unwrap();
    assert_eq!(
        f.stored::<i64>("SELECT count(*) FROM candidate_decisions"),
        1
    );
}

const PENDING: &str = "I still owe Lena the signed copper launch report.";
const DONE: &str = "Sent Lena the signed copper launch report just now.";
fn later_windows(work: &Value) -> Vec<Value> {
    work["input"]["raw_windows"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|w| w["later_context"] == true)
        .cloned()
        .collect()
}
/// One loop-flagged candidate whose same conversation later reports the completion.
fn flagged_with_completion(f: &Fixture, completion_date: &str) -> (Value, Value, String) {
    let pending = f.capture(
        "pending",
        "thread",
        PENDING,
        "user",
        "contract",
        json!({}),
        "2026-10-18T12:00:00Z",
    );
    let done = f.capture(
        "done",
        "thread",
        DONE,
        "assistant",
        "contract",
        json!({}),
        completion_date,
    );
    f.extract("contract", "thread", PENDING, "knowledge", true);
    let work = f.consolidate_work();
    assert_eq!(
        later_windows(&work)
            .iter()
            .map(|w| w["episode_id"].clone())
            .collect::<Vec<_>>(),
        vec![json!(done)]
    );
    let candidate = work["input"]["candidates"][0].clone();
    assert_eq!(candidate["evidence"][0]["episode_id"], json!(pending));
    (work, candidate, done)
}
fn self_close(candidate: &Value, done: &str) -> Value {
    let mut close = action(candidate, "remember");
    close["open_loop"] = Value::Null;
    close["closed_targets"] = json!([candidate["id"]]);
    close["evidence"]
        .as_array_mut()
        .unwrap()
        .push(json!({"episode_id":done,"quote":DONE,"occurrence":null}));
    close
}
fn premise_episodes(f: &Fixture, target: &str) -> Vec<String> {
    f.graph.history(target).unwrap()[0]["evidence"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["episode_id"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn later_context_supplies_only_bounded_communicated_follow_up_for_open_loops() {
    let f = Fixture::new();
    let long = format!("{}{}", "x".repeat(2000), DONE);
    let mut expected = vec![];
    f.capture(
        "pending",
        "thread",
        PENDING,
        "user",
        "contract",
        json!({}),
        "2026-10-18T12:00:00Z",
    );
    for (event, conversation, kind, text, metadata, eligible) in [
        (
            "tool",
            "thread",
            "tool",
            "report.pdf uploaded".to_owned(),
            json!({"extraction_mode":"tool_output"}),
            false,
        ),
        (
            "attempt",
            "thread",
            "assistant",
            "[{\"type\":\"toolCall\",\"name\":\"send\"}]".to_owned(),
            json!({"evidence_eligible":false}),
            false,
        ),
        (
            "thinking",
            "thread",
            "assistant",
            "[{\"type\":\"thinking\",\"thinking\":\"Lena has the report.\"}]".to_owned(),
            json!({}),
            false,
        ),
        (
            "hook",
            "thread",
            "native_hook",
            "hook output".to_owned(),
            json!({}),
            false,
        ),
        (
            "other",
            "elsewhere",
            "user",
            DONE.to_owned(),
            json!({}),
            false,
        ),
        (
            "reply",
            "thread",
            "assistant",
            "[{\"type\":\"thinking\",\"thinking\":\"plan\"},{\"type\":\"text\",\"text\":\"Sending it.\"}]".to_owned(),
            json!({}),
            true,
        ),
        (
            "long",
            "thread",
            "assistant",
            long.clone(),
            json!({}),
            true,
        ),
    ] {
        let id = f.capture(
            event,
            conversation,
            &text,
            kind,
            "contract",
            metadata,
            "2026-10-18T12:10:00Z",
        );
        if eligible {
            expected.push(id);
        }
    }
    for index in 0..8 {
        let id = f.capture(
            &format!("chat{index}"),
            "thread",
            &format!("Unrelated chat {index}."),
            "user",
            "contract",
            json!({}),
            "2026-10-18T12:20:00Z",
        );
        if expected.len() < 8 {
            expected.push(id);
        }
    }
    f.extract("contract", "thread", PENDING, "knowledge", true);
    let work = f.consolidate_work();
    let later = later_windows(&work);
    assert_eq!(
        later
            .iter()
            .map(|w| w["episode_id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>(),
        expected
    );
    // Assistant records keep their bounded tail (the reply), exact offsets into the original.
    let tail = later
        .iter()
        .find(|w| w["episode_id"] == json!(expected[1]))
        .unwrap();
    assert_eq!(
        (tail["start"].as_u64(), tail["end"].as_u64()),
        (
            Some(long.chars().count() as u64 - 1500),
            Some(long.chars().count() as u64)
        )
    );
    assert!(
        tail["text"].as_str().unwrap().ends_with(DONE) && tail["behavior_ground_truth"] == false
    );
    assert!(work["input"].get("_later_context").is_none());

    // An unflagged candidate gets no lifecycle context.
    let g = Fixture::new();
    g.capture(
        "pending",
        "thread",
        PENDING,
        "user",
        "contract",
        json!({}),
        "2026-10-18T12:00:00Z",
    );
    g.capture(
        "done",
        "thread",
        DONE,
        "assistant",
        "contract",
        json!({}),
        "2026-10-18T12:30:00Z",
    );
    g.extract("contract", "thread", PENDING, "knowledge", false);
    assert!(later_windows(&g.consolidate_work()).is_empty());
}

#[test]
fn later_completion_closes_own_loop_without_becoming_its_pending_premise() {
    let f = Fixture::new();
    let (work, candidate, done) = flagged_with_completion(&f, "2026-10-18T12:30:00Z");
    let committed = f
        .complete(&work, json!({"actions":[self_close(&candidate, &done)]}))
        .unwrap();
    let closure = &committed["loop_closures"][0];
    assert_eq!(
        (
            closure["status"].as_str(),
            closure["source_occurred_at"].as_str()
        ),
        (Some("closed"), Some("2026-10-18T12:30:00+00:00"))
    );
    let target = committed["results"][candidate["id"].as_str().unwrap()]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(closure["target"], json!(target));
    assert_eq!(
        f.graph.history(&target).unwrap()[0]["loop"]["state"],
        "closed"
    );
    // The completion stays lifecycle evidence of the closure, never a premise of the memory.
    assert!(!premise_episodes(&f, &target).contains(&done));
}

#[test]
fn later_context_cannot_freshen_or_self_block_a_pending_obligation() {
    let f = Fixture::new();
    let (work, candidate, done) = flagged_with_completion(&f, "2026-10-18T12:30:00Z");
    // Citing the later completion as a premise (kept open) would move the pending date.
    let mut premise = action(&candidate, "remember");
    premise["open_loop"] = json!(true);
    premise["evidence"]
        .as_array_mut()
        .unwrap()
        .push(json!({"episode_id":done,"quote":DONE,"occurrence":null}));
    let error = f.complete(&work, json!({"actions":[premise]})).unwrap_err();
    assert_eq!(error.to_string(), "consolidation_evidence_outside_context");
    // A declined flag cannot pose as a chronology-checked closure.
    let mut declined = self_close(&candidate, &done);
    declined["open_loop"] = json!(false);
    let error = f
        .complete(&work, json!({"actions":[declined]}))
        .unwrap_err();
    assert_eq!(error.to_string(), "consolidation_loop_state_contradictory");
    assert_eq!(
        f.stored::<i64>("SELECT count(*) FROM candidate_decisions"),
        0
    );
    // Kept open on its original premise only, the later completion still closes it.
    let mut open = action(&candidate, "remember");
    open["open_loop"] = json!(true);
    let committed = f.complete(&work, json!({"actions":[open]})).unwrap();
    let target = committed["results"][candidate["id"].as_str().unwrap()]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(!premise_episodes(&f, &target).contains(&done));
    let closed = f
        .graph
        .loop_command(
            serde_json::from_value(json!({
                "action":"close",
                "id":target,
                "command_id":"later-close",
                "evidence":[{"episode_id":done,"quote":DONE}]
            }))
            .unwrap(),
        )
        .unwrap();
    assert_eq!(closed["status"], "closed");
}

#[test]
fn later_context_closure_keeps_chronology_and_manual_choice_protection() {
    // Captured later but dated before the pending source: never newer, stays open.
    let f = Fixture::new();
    let (work, candidate, done) = flagged_with_completion(&f, "2026-10-18T11:00:00Z");
    let committed = f
        .complete(&work, json!({"actions":[self_close(&candidate, &done)]}))
        .unwrap();
    assert_eq!(committed["loop_closures"][0]["status"], "not_newer");
    let target = committed["results"][candidate["id"].as_str().unwrap()]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        f.graph.history(&target).unwrap()[0]["loop"]["state"],
        "open"
    );

    // A manual open choice after the completion's source time keeps the loop open.
    let g = Fixture::new();
    g.capture(
        "pending",
        "thread",
        PENDING,
        "user",
        "contract",
        json!({}),
        "2026-10-18T12:00:00Z",
    );
    let done = g.capture(
        "done",
        "thread",
        DONE,
        "assistant",
        "contract",
        json!({}),
        "2026-10-18T12:30:00Z",
    );
    g.extract("contract", "thread", PENDING, "knowledge", true);
    let id = g.stored::<String>("SELECT id FROM candidates");
    g.graph
        .loop_command(
            serde_json::from_value(json!({
                "action":"open",
                "id":id,
                "command_id":"manual-open",
                "actor":"owner",
                "why":"Still outstanding"
            }))
            .unwrap(),
        )
        .unwrap();
    let work = g.consolidate_work();
    let candidate = work["input"]["candidates"][0].clone();
    let committed = g
        .complete(&work, json!({"actions":[self_close(&candidate, &done)]}))
        .unwrap();
    assert_eq!(committed["loop_closures"][0]["status"], "not_newer");
    let target = committed["results"][id.as_str()]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        g.graph.history(&target).unwrap()[0]["loop"]["state"],
        "open"
    );
}

#[test]
fn later_completion_redirected_to_existing_loop_rechecks_its_manual_choice() {
    let f = Fixture::new();
    let noted = f.capture(
        "noted",
        "notes",
        PENDING,
        "user",
        "contract",
        json!({}),
        "2026-10-18T11:00:00Z",
    );
    let saved = f
        .graph
        .remember(
            serde_json::from_value(json!({
                "command_id":"pending-save",
                "actor":"owner",
                "why":"Outstanding signed report",
                "type":"knowledge",
                "text":PENDING,
                "scope":["professional"],
                "evidence":[{"episode_id":noted,"quote":PENDING}]
            }))
            .unwrap(),
        )
        .unwrap();
    let existing = saved["id"].as_str().unwrap().to_owned();
    f.graph
        .loop_command(
            serde_json::from_value(json!({
                "action":"open",
                "id":existing,
                "command_id":"manual-open",
                "actor":"owner",
                "why":"Still outstanding"
            }))
            .unwrap(),
        )
        .unwrap();
    f.graph
        .store
        .write(|tx| {
            tx.sql()
                .execute("UPDATE processing_progress SET seq=latest_seq", [])?;
            Ok(())
        })
        .unwrap();
    let (work, candidate, done) = flagged_with_completion(&f, "2026-10-18T12:30:00Z");
    assert!(
        work["input"]["existing_nodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|node| node["id"] == json!(existing))
    );
    let mut close = self_close(&candidate, &done);
    close["operation"] = json!("duplicate");
    close["target"] = json!(existing);
    let committed = f.complete(&work, json!({"actions":[close]})).unwrap();
    // The candidate's own chronology passes, but the merged loop's newer manual choice wins.
    assert_eq!(
        (
            committed["loop_closures"][0]["target"].as_str(),
            committed["loop_closures"][0]["status"].as_str()
        ),
        (Some(existing.as_str()), Some("not_newer"))
    );
    assert_eq!(
        f.graph.history(&existing).unwrap()[0]["loop"]["state"],
        "open"
    );
    assert!(!premise_episodes(&f, &existing).contains(&done));
}

const FLAGGED: &str = "Lena mentioned the copper launch report draft.";
const REVISED: &str = "Lena mentioned the copper launch report draft is in review.";
/// An existing memory with an untouched automatic open marker.
fn automatic_loop(f: &Fixture) -> (String, String) {
    let flagged = f.capture(
        "flagged",
        "thread",
        FLAGGED,
        "user",
        "contract",
        json!({}),
        "2026-10-18T12:00:00Z",
    );
    f.extract("contract", "thread", FLAGGED, "knowledge", true);
    let work = f.consolidate_work();
    let candidate = work["input"]["candidates"][0].clone();
    let mut remember = action(&candidate, "remember");
    remember["open_loop"] = json!(true);
    let promoted = f.complete(&work, json!({"actions":[remember]})).unwrap();
    let target = promoted["results"][candidate["id"].as_str().unwrap()]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        f.graph.history(&target).unwrap()[0]["loop"]["state"],
        "open"
    );
    (target, flagged)
}
/// A related candidate from the same conversation, prepared against `target`.
fn candidate_work(f: &Fixture, target: &str, later: &str, date: &str) -> Value {
    f.capture(
        "later",
        "thread",
        later,
        "user",
        "contract",
        json!({}),
        date,
    );
    f.extract("contract", "thread", later, "knowledge", false);
    let work = f.consolidate_work();
    assert!(
        work["input"]["existing_nodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|node| node["id"] == json!(target))
    );
    work
}
fn revise_with_decline(work: &Value, operation: &str, target: &str, flagged: &str) -> Value {
    let mut revise = action(&work["input"]["candidates"][0], operation);
    revise["target"] = json!(target);
    if operation == "supersede" {
        revise["change_kind"] = json!("refinement");
    }
    let decline = json!({
        "operation":"decline_loop",
        "target":target,
        "evidence":[{"episode_id":flagged,"quote":FLAGGED,"occurrence":null}],
        "why":"Synthetic: the automatic marker is not a concrete obligation"
    });
    json!({"actions":[revise],"repairs":[decline]})
}

#[test]
fn chronology_holds_older_action_for_owner_without_touching_loops() {
    let f = Fixture::new();
    let (target, _) = automatic_loop(&f);
    let work = candidate_work(&f, &target, REVISED, "2026-10-17T12:00:00Z");
    let candidate = &work["input"]["candidates"][0];
    let mut revise = action(candidate, "supersede");
    revise["target"] = json!(target);
    revise["change_kind"] = json!("correction");
    let before = f.stored::<i64>("SELECT count(*) FROM loop_events");
    let result = f.complete(&work, json!({"actions":[revise]})).unwrap();
    let decision = &result["results"][candidate["id"].as_str().unwrap()];
    if !chronology::enabled() {
        assert_eq!(decision["decision"], "promote");
        return;
    }
    assert_eq!(decision["decision"], "review");
    assert_eq!(decision["chronology_review"], "older");
    assert_eq!(f.graph.history(&target).unwrap().len(), 1);
    assert_eq!(f.stored::<i64>("SELECT count(*) FROM loop_events"), before);
    assert_eq!(f.stored::<i64>("SELECT count(*) FROM candidate_decisions WHERE decision='review'"), 1);
    f.graph.decide_review(serde_json::from_value(json!({
        "command_id":"resolve","actor":"owner","why":"Keep the more recent assertion",
        "decision":"reject","proposal_id":decision["id"]
    })).unwrap()).unwrap();
    assert_eq!(f.stored::<String>("SELECT decision FROM candidate_decisions ORDER BY rowid DESC LIMIT 1"), "reject");
    assert_eq!(f.graph.history(&target).unwrap().len(), 1);
}

#[test]
fn same_plan_revision_then_decline_loop_commits_atomically() {
    for (operation, later, date) in [
        ("supersede", REVISED, "2026-10-18T12:00:00Z"),
        // The plan's own newer evidence must not read as a concurrent loop change.
        ("supersede", REVISED, "2026-10-18T13:00:00Z"),
        ("duplicate", FLAGGED, "2026-10-18T13:00:00Z"),
    ] {
        let f = Fixture::new();
        let (target, flagged) = automatic_loop(&f);
        let work = candidate_work(&f, &target, later, date);
        let committed = f.complete(
            &work,
            revise_with_decline(&work, operation, &target, &flagged),
        );
        let committed = committed.unwrap_or_else(|error| panic!("{operation} {date}: {error}"));
        let candidate = work["input"]["candidates"][0]["id"].as_str().unwrap();
        assert_eq!(committed["results"][candidate]["id"], json!(target));
        assert_eq!(
            committed["repair_results"][&target]["status"], "declined_not_obligation",
            "{operation} {date}"
        );
        let history = f.graph.history(&target).unwrap();
        assert_eq!(history.len(), 2, "{operation} {date}");
        assert_eq!(history[1]["text"], later);
        assert_eq!(history[1]["loop"]["state"], "closed");
    }
}

#[test]
fn same_plan_decline_keeps_protections_and_concurrent_loop_fence() {
    // Manual choice and pin still protect the marker while the revision commits.
    for protection in ["manual", "pin"] {
        let f = Fixture::new();
        let (target, flagged) = automatic_loop(&f);
        if protection == "manual" {
            f.graph
                .loop_command(
                    serde_json::from_value(json!({
                        "action":"open",
                        "id":target,
                        "command_id":"manual-open",
                        "actor":"owner",
                        "why":"Still outstanding"
                    }))
                    .unwrap(),
                )
                .unwrap();
        } else {
            f.graph
                .store
                .command(
                    &context(
                        "owner-pin".into(),
                        "owner".into(),
                        "Manual synthetic protection".into(),
                    ),
                    &json!({"op":"pin","node_id":target,"pinned":true}),
                    |tx, commit| curation::pin(tx, commit, &target, true),
                )
                .unwrap();
        }
        let versions = f.graph.history(&target).unwrap().len();
        let work = candidate_work(&f, &target, FLAGGED, "2026-10-18T13:00:00Z");
        let committed = f
            .complete(
                &work,
                revise_with_decline(&work, "duplicate", &target, &flagged),
            )
            .unwrap_or_else(|error| panic!("{protection}: {error}"));
        assert_eq!(
            committed["repair_results"][&target]["status"], "protected_loop_choice",
            "{protection}"
        );
        let history = f.graph.history(&target).unwrap();
        assert!(history.len() >= versions, "{protection}");
        assert_eq!(
            history.last().unwrap()["loop"]["state"],
            "open",
            "{protection}"
        );
    }
    // A manual loop change after the claim refuses the whole plan.
    let f = Fixture::new();
    let (target, flagged) = automatic_loop(&f);
    let work = candidate_work(&f, &target, REVISED, "2026-10-18T13:00:00Z");
    f.graph
        .loop_command(
            serde_json::from_value(json!({
                "action":"later",
                "id":target,
                "command_id":"manual-later",
                "actor":"owner",
                "why":"Not now",
                "days":7
            }))
            .unwrap(),
        )
        .unwrap();
    let error = f
        .complete(
            &work,
            revise_with_decline(&work, "supersede", &target, &flagged),
        )
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Consolidation loop state changed; derive a fresh plan"
    );
    assert_eq!(f.graph.history(&target).unwrap().len(), 1);
    assert_eq!(
        f.stored::<i64>("SELECT count(*) FROM candidate_decisions WHERE decision='promote'"),
        1
    );
    // The owner's explicit decline still uses the unchanged single-version check.
    let g = Fixture::new();
    let (target, flagged) = automatic_loop(&g);
    let declined = g
        .graph
        .loop_command(
            serde_json::from_value(json!({
                "action":"decline",
                "id":target,
                "command_id":"owner-decline",
                "actor":"owner",
                "why":"Not an obligation",
                "evidence":[{"episode_id":flagged,"quote":FLAGGED}]
            }))
            .unwrap(),
        )
        .unwrap();
    assert_eq!(declined["status"], "declined_not_obligation");
    assert_eq!(
        g.graph.history(&target).unwrap()[0]["loop"]["state"],
        "closed"
    );
}
#[test]
fn worker_reports_a_dispatch_thread_stopped_by_an_escaping_panic() {
    use std::{
        collections::HashMap,
        time::{Duration, Instant},
    };
    let f = Fixture::new();
    let queue = jobs::Queue::new(f.graph.clone());
    let maintenance: jobs::Maintenance = Arc::new(|| panic!("synthetic maintenance panic"));
    let mut worker = jobs::Worker::new(queue, HashMap::new(), Some(maintenance));
    assert!(!worker.stopped());
    worker.start().unwrap();
    let began = Instant::now();
    while !worker.stopped() {
        assert!(
            began.elapsed() < Duration::from_secs(5),
            "dead worker not reported"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    worker.close();
    assert!(!worker.stopped(), "an intentional close is not a failure");
}

// B10: a test-only trigger aborts the job's completion; receipt and completion must
// commit or roll back together, never leaving a receipt beside a still-leased job.
#[test]
fn completion_fault_rolls_back_receipt_and_response_loss_keeps_one_receipt() {
    let f = Fixture::new();
    f.seed();
    let claimed = f.claim("contract", "thread", Some(vec!["extract".into()]));
    let work = claimed["work"][0].clone();
    let id = work["id"].as_str().unwrap().to_string();
    let output = json!({"windows":work["input"]["windows"].as_array().unwrap().iter().map(|window| json!({
        "id":window["id"],
        "candidates":if window["text"].as_str().unwrap().contains(FACT) {vec![draft(FACT,"knowledge",false)]} else {vec![]}
    })).collect::<Vec<_>>()});
    f.graph
        .store
        .write(|tx| {
            tx.sql().execute_batch(
                "CREATE TRIGGER synthetic_completion_fault BEFORE UPDATE OF state ON jobs WHEN NEW.state='done' \
                 BEGIN SELECT RAISE(ABORT,'synthetic completion fault'); END",
            )?;
            Ok(())
        })
        .unwrap();
    assert!(f.complete(&work, output.clone()).is_err());
    let receipts = |f: &Fixture| {
        f.stored::<i64>(&format!(
            "SELECT count(*) FROM graph_commits WHERE command_id='extract/{id}'"
        ))
    };
    assert_eq!(receipts(&f), 0, "receipt committed without its completion");
    assert_eq!(
        f.stored::<String>(&format!("SELECT state||':'||attempts FROM jobs WHERE id='{id}'")),
        "leased:1"
    );
    assert_eq!(f.stored::<i64>("SELECT count(*) FROM candidates"), 0);
    f.graph
        .store
        .write(|tx| {
            tx.sql()
                .execute_batch("DROP TRIGGER synthetic_completion_fault")?;
            Ok(())
        })
        .unwrap();
    // The same lease retries after the fault and commits once.
    let result = f.complete(&work, output.clone()).unwrap();
    assert_eq!(result["candidate_count"], 1);
    assert_eq!(receipts(&f), 1);
    assert_eq!(
        f.stored::<String>(&format!("SELECT state FROM jobs WHERE id='{id}'")),
        "done"
    );
    // A response lost after commit: the retry is refused and adds nothing.
    assert!(matches!(
        f.complete(&work, output),
        Err(Error::Conflict(_))
    ));
    assert_eq!(receipts(&f), 1);
    assert_eq!(f.stored::<i64>("SELECT count(*) FROM candidates"), 1);
}

struct CountingDiscovery(std::sync::atomic::AtomicUsize);
impl crate::consolidation::DiscoveryProvider for CountingDiscovery {
    fn discover(&self, _candidate_ids: &[String]) -> Result<Value> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(json!({"candidates":{}}))
    }
}

// B10: an older release's receipt without completion replays before discovery runs.
#[test]
fn legacy_receipt_completes_its_job_before_discovery() {
    let f = Fixture::new();
    f.seed();
    f.extract("contract", "thread", FACT, "knowledge", false);
    let counter = Arc::new(CountingDiscovery(Default::default()));
    let processing = Processing::new(f.graph.clone()).with_discovery(counter.clone());
    let claim = || {
        processing.claim(Claim {
            agent: "fixture".into(),
            timezone_name: "UTC".into(),
            compaction: None,
            exclude: vec![],
            consolidate_now: true,
            kinds: Some(vec!["consolidate".into()]),
            consolidation_start: None,
            consolidation_end: None,
            continuous: false,
            batch_size: 16,
        })
    };
    let work = claim().unwrap()["work"][0].clone();
    assert_eq!(work["kind"], "consolidate");
    let id = work["id"].as_str().unwrap().to_string();
    assert_eq!(counter.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    // Simulate the old split: receipt committed, completion lost, lease then expired.
    f.graph
        .store
        .write(|tx| {
            tx.sql().execute(
                "INSERT INTO graph_commits VALUES(?,?,?,?,?,?,?)",
                params![
                    util::id(),
                    format!("consolidate/{id}"),
                    "{}",
                    r#"{"candidate_count":0,"legacy":true}"#,
                    "consolidator/fixture",
                    "Synthetic legacy receipt",
                    util::now()
                ],
            )?;
            tx.sql()
                .execute("UPDATE jobs SET lease_until=0 WHERE id=?", [&id])?;
            Ok(())
        })
        .unwrap();
    let again = claim().unwrap();
    let delivered = again["work"].as_array().unwrap();
    assert!(delivered.iter().all(|work| work["id"] != id.as_str()));
    // Discovery runs only for newly delivered batches, never for the receipted job.
    assert_eq!(
        counter.0.load(std::sync::atomic::Ordering::SeqCst),
        1 + delivered.len(),
        "discovery ran for a job whose receipt already committed"
    );
    assert_eq!(
        f.stored::<String>(&format!(
            "SELECT state||':'||json_extract(result,'$.legacy') FROM jobs WHERE id='{id}'"
        )),
        "done:1"
    );
}

// B10 goal guard: a job whose preparation fails every time must not block later work.
#[test]
fn failing_extraction_preparation_never_starves_later_work() {
    let f = Fixture::new();
    f.seed();
    let first = f.claim("contract", "thread", Some(vec!["extract".into()]))["work"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    // Test-only corruption: this job's preparation now fails deterministically.
    f.graph
        .store
        .write(|tx| {
            tx.sql().execute(
                "UPDATE jobs SET payload=json_set(payload,'$.windows','corrupt'),state='pending',owner=NULL,\
                    lease_until=NULL WHERE id=?",
                [&first],
            )?;
            Ok(())
        })
        .unwrap();
    f.capture(
        "two",
        "other",
        "The relay cabinet uses brass hinges.",
        "user",
        "contract",
        json!({}),
        "2026-10-18T13:00:00Z",
    );
    let claim = |compaction: Option<Compaction>| {
        f.processing.claim(Claim {
            agent: "fixture".into(),
            timezone_name: "UTC".into(),
            compaction,
            exclude: vec![],
            consolidate_now: false,
            kinds: Some(vec!["extract".into()]),
            consolidation_start: None,
            consolidation_end: None,
            continuous: false,
            batch_size: 16,
        })
    };
    let mut outcomes = vec![];
    let mut delivered = None;
    for attempt in 0..4 {
        let claimed = claim((attempt == 0).then(|| Compaction {
            source: "contract".into(),
            conversation_id: "other".into(),
        }));
        outcomes.push(format!("{claimed:?}"));
        if let Ok(claimed) = claimed {
            if let Some(work) = claimed["work"].as_array().and_then(|work| work.first()) {
                delivered = Some(work.clone());
                break;
            }
        }
    }
    let jobs = f
        .graph
        .store
        .read(|tx| {
            let mut statement = tx
                .sql()
                .prepare("SELECT id||':'||state||':'||attempts||':'||ifnull(error,'') FROM jobs")?;
            let rows = statement
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .unwrap();
    let work = delivered.unwrap_or_else(|| {
        panic!("later extraction work starved behind a failing preparation: {outcomes:?} jobs {jobs:?}")
    });
    assert_ne!(work["id"], first.as_str());
    assert!(work["input"]["windows"][0]["text"]
        .as_str()
        .unwrap()
        .contains("brass hinges"));
}

// Review-B #9: a fresh completion commits its receipt and the job in one transaction;
// a failing second writer transaction afterwards must not turn that into an API error.
#[test]
fn completion_never_reports_error_after_its_commit() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let f = Fixture::new();
    f.seed();
    let work = f.claim("contract", "thread", Some(vec!["extract".into()]))["work"][0].clone();
    let id = work["id"].as_str().unwrap().to_string();
    let output = json!({"windows":work["input"]["windows"].as_array().unwrap().iter().map(|window| json!({
        "id":window["id"],
        "candidates":if window["text"].as_str().unwrap().contains(FACT) {vec![draft(FACT,"knowledge",false)]} else {vec![]}
    })).collect::<Vec<_>>()});
    // Test-only fault: once armed, every writer commit after the first is rolled back.
    let (armed, commits) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicUsize::new(0)));
    let (hook_armed, hook_commits) = (armed.clone(), commits.clone());
    f.graph
        .store
        .write(|tx| {
            tx.sql().commit_hook(Some(move || {
                hook_armed.load(Ordering::SeqCst) && hook_commits.fetch_add(1, Ordering::SeqCst) >= 1
            }));
            Ok(())
        })
        .unwrap();
    armed.store(true, Ordering::SeqCst);
    let result = f.complete(&work, output);
    armed.store(false, Ordering::SeqCst);
    f.graph
        .store
        .write(|tx| {
            tx.sql().commit_hook(None::<fn() -> bool>);
            Ok(())
        })
        .unwrap();
    let receipts = f.stored::<i64>(&format!("SELECT count(*) FROM graph_commits WHERE command_id='extract/{id}'"));
    let state = f.stored::<String>(&format!("SELECT state FROM jobs WHERE id='{id}'"));
    assert_eq!((receipts, state.as_str()), (1, "done"), "the authority commit itself must succeed");
    let result = result.unwrap_or_else(|e| panic!("committed completion reported as error ({} writer commits): {e:?}", commits.load(Ordering::SeqCst)));
    assert_eq!(result["candidate_count"], 1);
}

// Review-B #9: the consolidation twin of the extraction rollback fixture.
#[test]
fn consolidation_completion_fault_rolls_back_receipt_with_its_job() {
    let f = Fixture::new();
    f.seed();
    f.extract("contract", "thread", FACT, "knowledge", false);
    let work = f.consolidate_work();
    let id = work["id"].as_str().unwrap().to_string();
    let output = json!({"actions":[action(&work["input"]["candidates"][0],"remember")]});
    f.graph
        .store
        .write(|tx| {
            tx.sql().execute_batch(
                "CREATE TRIGGER synthetic_consolidation_fault BEFORE UPDATE OF state ON jobs WHEN NEW.state='done' \
                 AND NEW.kind='consolidate' BEGIN SELECT RAISE(ABORT,'synthetic completion fault'); END",
            )?;
            Ok(())
        })
        .unwrap();
    assert!(f.complete(&work, output.clone()).is_err());
    let receipts = |f: &Fixture| f.stored::<i64>(&format!("SELECT count(*) FROM graph_commits WHERE command_id='consolidate/{id}'"));
    assert_eq!(receipts(&f), 0, "consolidation receipt committed without its completion");
    assert_eq!(f.stored::<String>(&format!("SELECT state FROM jobs WHERE id='{id}'")), "leased");
    assert_eq!(f.stored::<i64>("SELECT count(*) FROM node_versions WHERE type='knowledge'"), 0);
    f.graph
        .store
        .write(|tx| {
            tx.sql().execute_batch("DROP TRIGGER synthetic_consolidation_fault")?;
            Ok(())
        })
        .unwrap();
    let result = f.complete(&work, output.clone()).unwrap();
    assert_eq!(result["candidate_count"], 1);
    assert_eq!((receipts(&f), f.stored::<String>(&format!("SELECT state FROM jobs WHERE id='{id}'"))), (1, "done".into()));
    assert!(matches!(f.complete(&work, output), Err(Error::Conflict(_))));
    assert_eq!(receipts(&f), 1);
}

// Review-B #9: a job whose preparation fails is set aside within the same claim pass,
// uncharged, so the next eligible job is delivered by that claim. Its retry is deferred
// (recheck-B #5), so later passes do not prepare it again at once.
#[test]
fn failing_preparation_is_set_aside_uncharged_within_the_claim_pass() {
    let f = Fixture::new();
    f.seed();
    let first = f.claim("contract", "thread", Some(vec!["extract".into()]))["work"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    f.graph
        .store
        .write(|tx| {
            tx.sql().execute(
                "UPDATE jobs SET payload=json_set(payload,'$.windows','corrupt'),state='pending',owner=NULL,\
                    lease_until=NULL WHERE id=?",
                [&first],
            )?;
            Ok(())
        })
        .unwrap();
    let before = f.stored::<i64>(&format!("SELECT attempts FROM jobs WHERE id='{first}'"));
    f.capture("two", "other", "The relay cabinet uses brass hinges.", "user", "contract", json!({}), "2026-10-18T13:00:00Z");
    // The turn of the longest waiting job, which is the failing one.
    f.processing.queue.next_turn(3);
    let claimed = f.processing.claim(Claim {
        agent: "fixture".into(),
        timezone_name: "UTC".into(),
        compaction: Some(Compaction { source: "contract".into(), conversation_id: "other".into() }),
        exclude: vec![],
        consolidate_now: false,
        kinds: Some(vec!["extract".into()]),
        consolidation_start: None,
        consolidation_end: None,
        continuous: false,
        batch_size: 16,
    });
    let claimed = claimed.unwrap_or_else(|e| panic!("claim pass stopped at the failing preparation: {e:?}"));
    let work = &claimed["work"][0];
    assert_ne!(work["id"], first.as_str(), "{claimed}");
    assert!(work["input"]["windows"][0]["text"].as_str().unwrap().contains("brass hinges"));
    assert_eq!(
        f.stored::<String>(&format!("SELECT state||':'||attempts FROM jobs WHERE id='{first}'")),
        format!("pending:{before}"),
        "undelivered preparation charged an attempt"
    );
    assert!(
        f.stored::<f64>(&format!("SELECT available_at FROM jobs WHERE id='{first}'")) > crate::jobs::timestamp(),
        "failed preparation must persist a pending retry"
    );
    assert!(f.stored::<Option<String>>(&format!("SELECT error FROM jobs WHERE id='{first}'")).is_some(), "failure must stay visible");
}

// Recheck-B #5: several persistently failing preparations ahead of healthy work. Each claim
// prepares at most `PREP_FAILURES_PER_CLAIM` failing jobs, every failure stays uncharged,
// and a persisted retry time keeps a failed job out of later passes, so successive claims
// reach the healthy job and never re-prepare the same failures while their retry is pending.
#[test]
fn persistent_preparation_failures_are_bounded_per_claim_and_deferred_across_passes() {
    let f = Fixture::new();
    let mut bad = vec![];
    for n in 0..6 {
        let conversation = format!("bad{n}");
        f.capture(&format!("bad-{n}"), &conversation, FACT, "user", "contract", json!({}), "2026-10-18T14:00:00Z");
        let id = f.claim("contract", &conversation, Some(vec!["extract".into()]))["work"][0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        bad.push(id);
    }
    // Test-only corruption: these preparations now fail deterministically. Said after the
    // healthy words, they are tried first.
    f.graph
        .store
        .write(|tx| {
            tx.sql().execute(
                "UPDATE jobs SET payload=json_set(payload,'$.windows[0].start','corrupt'),state='pending',owner=NULL,\
                    lease_until=NULL,attempts=0 WHERE kind='extract'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    f.capture("good", "good", "The relay cabinet uses brass hinges.", "user", "contract", json!({}), "2026-10-18T13:00:00Z");
    let claim = |compaction: Option<Compaction>| {
        f.processing.claim(Claim {
            agent: "fixture".into(),
            timezone_name: "UTC".into(),
            compaction,
            exclude: vec![],
            consolidate_now: false,
            kinds: Some(vec!["extract".into()]),
            consolidation_start: None,
            consolidation_end: None,
            continuous: false,
            batch_size: 16,
        })
    };
    let snapshot = || -> Vec<String> {
        bad.iter()
            .map(|id| f.stored::<String>(&format!("SELECT state||':'||attempts||':'||available_at||':'||ifnull(error,'') FROM jobs WHERE id='{id}'")))
            .collect()
    };
    let touched = |before: &[String], after: &[String]| before.iter().zip(after).filter(|(a, b)| a != b).count();
    let start = snapshot();
    let first = claim(Some(Compaction { source: "contract".into(), conversation_id: "good".into() }));
    let after_first = snapshot();
    let first_failures = touched(&start, &after_first);
    assert!(
        first_failures <= crate::processing::PREP_FAILURES_PER_CLAIM,
        "one claim prepared {first_failures} failing jobs: {after_first:?}"
    );
    let mut delivered = first.ok().and_then(|c| c["work"].as_array().and_then(|w| w.first().cloned()));
    let mut passes = 1;
    let mut last = after_first.clone();
    while delivered.is_none() && passes < 4 {
        let next = claim(None);
        let now = snapshot();
        assert!(touched(&last, &now) <= crate::processing::PREP_FAILURES_PER_CLAIM, "{now:?}");
        // No job whose retry is pending is prepared again.
        for ((was, is), first) in last.iter().zip(&now).zip(&start) {
            if was != first {
                assert_eq!(was, is, "a deferred failure was prepared again");
            }
        }
        last = now;
        passes += 1;
        delivered = next.ok().and_then(|c| c["work"].as_array().and_then(|w| w.first().cloned()));
    }
    let work = delivered.unwrap_or_else(|| panic!("healthy job never reached after {passes} claims: {last:?}"));
    assert!(work["input"]["windows"][0]["text"].as_str().unwrap().contains("brass hinges"));
    // Every failure prepared at most once, uncharged, its retry persisted in the future.
    let now = crate::jobs::timestamp();
    for row in &last {
        let parts: Vec<&str> = row.splitn(4, ':').collect();
        assert_eq!(parts[0], "pending", "{row}");
        assert_eq!(parts[1], "0", "undelivered preparation charged an attempt: {row}");
        if parts[3].is_empty() {
            continue; // never reached: only possible while earlier failures hit the cap
        }
        assert!(parts[2].parse::<f64>().unwrap() > now, "failed preparation has no pending retry: {row}");
    }
    // A further pass while the retries are pending prepares none of them.
    let settled = snapshot();
    let _ = claim(None);
    assert_eq!(snapshot(), settled, "pending retries were prepared again");
}

// Owner decision #5 (pass 4): a preparation that fails again with the same deterministic
// class is held for repair (`failed`, class visible, attempt refunded, payload and raw
// evidence kept) and never retried; healthy conversations are still discovered and
// delivered in both admission turns (newest/oldest). A transient class keeps its timed
// retry however often it repeats.
#[test]
fn deterministic_preparation_failure_is_held_and_never_blocks_healthy_work() {
    let f = Fixture::new();
    f.capture("bad-0", "bad", FACT, "user", "contract", json!({}), "2026-10-18T10:00:00Z");
    let bad = f.claim("contract", "bad", Some(vec!["extract".into()]))["work"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let corrupt = |job: &str| {
        f.graph
            .store
            .write(|tx| {
                tx.sql().execute(
                    "UPDATE jobs SET payload=json_set(payload,'$.windows','corrupt'),state='pending',owner=NULL,\
                        lease_until=NULL,attempts=0,available_at=0 WHERE id=?",
                    [job],
                )?;
                Ok(())
            })
            .unwrap()
    };
    corrupt(&bad);
    let episodes = f.stored::<i64>("SELECT count(*) FROM episodes");
    let claim_for = |conversation: Option<String>| {
        f.processing.claim(Claim {
            agent: "fixture".into(),
            timezone_name: "UTC".into(),
            compaction: conversation.map(|conversation_id| Compaction { source: "contract".into(), conversation_id }),
            exclude: vec![],
            consolidate_now: false,
            kinds: Some(vec!["extract".into()]),
            consolidation_start: None,
            consolidation_end: None,
            continuous: false,
            batch_size: 16,
        })
    };
    let claim = || claim_for(None);
    let state = |job: &str| f.stored::<String>(&format!("SELECT state||':'||attempts||':'||ifnull(error,'') FROM jobs WHERE id='{job}'"));
    // First failure: timed retry, as before.
    let _ = claim();
    assert_eq!(state(&bad), "pending:0:ValueError");
    // The retry comes due and fails with the same class: held, never retried again.
    f.graph.store.write(|tx| { tx.sql().execute("UPDATE jobs SET available_at=0 WHERE id=?", [&bad])?; Ok(()) }).unwrap();
    let _ = claim();
    assert_eq!(state(&bad), "failed:0:ValueError", "deterministic repeat not held");
    assert_eq!(f.stored::<String>(&format!("SELECT json_extract(payload,'$.windows') FROM jobs WHERE id='{bad}'")), "corrupt");
    assert_eq!(f.stored::<i64>("SELECT count(*) FROM episodes"), episodes, "raw evidence changed");
    // Healthy work in both discovery turns: the held conversation is first in the oldest
    // turn, where recomputing its key used to end discovery.
    for (n, text) in ["The relay cabinet uses brass hinges.", "The pump house key hangs by the door."].iter().enumerate() {
        f.capture(&format!("good-{n}"), &format!("good{n}"), text, "user", "contract", json!({}), &format!("2026-10-18T1{}:00:00Z", n + 1));
        let claimed = claim_for(Some(format!("good{n}"))).unwrap_or_else(|e| panic!("held job blocked healthy work: {e:?}"));
        let work = &claimed["work"][0];
        assert_ne!(work["id"], bad.as_str(), "{claimed}");
        assert!(
            work["input"]["windows"][0]["text"].as_str().is_some_and(|t| t.contains(&text[..12])),
            "{claimed} jobs={} progress={}",
            f.stored::<String>("SELECT group_concat(json_extract(payload,'$.conversation_id')||'/'||state||'/'||ifnull(error,'')||'/'||json_extract(payload,'$.order'),' ') FROM jobs"),
            f.stored::<String>("SELECT group_concat(conversation_id||':'||seq||':'||latest_seq||':'||compact_through||':'||latest_at,' ') FROM processing_progress")
        );
        assert_eq!(claimed["backlog"]["claimable"]["extract"], 0, "held job counted claimable: {claimed}");
        assert_eq!(state(&bad), "failed:0:ValueError");
    }
    assert_eq!(f.stored::<i64>(&format!("SELECT count(*) FROM jobs WHERE kind='extract' AND json_extract(payload,'$.conversation_id')='bad'")), 1, "held conversation got a duplicate job");
    // A transient class repeated keeps the timed retry and is never held.
    f.capture("flaky-0", "flaky", FACT, "user", "contract", json!({}), "2026-10-18T09:00:00Z");
    let _ = f.claim("contract", "flaky", Some(vec!["extract".into()]));
    let flaky = f.stored::<String>("SELECT id FROM jobs WHERE json_extract(payload,'$.conversation_id')='flaky'");
    for _ in 0..3 {
        f.graph.store.write(|tx| { tx.sql().execute("UPDATE jobs SET state='pending',owner=NULL,lease_until=NULL,available_at=0,attempts=0 WHERE id=?", [&flaky])?; Ok(()) }).unwrap();
        let job = f.processing.queue.claim(&["extract".into()], &[bad.clone()]).unwrap().unwrap();
        assert_eq!(job.id, flaky);
        assert!(!f.processing.queue.set_aside(&job, "OSError", crate::processing::PREP_RETRY).unwrap());
        assert_eq!(state(&flaky), "pending:0:OSError", "transient failure held");
    }
}

// Chats arrive faster than one lane reads them: the words said last are read first, whatever
// was added to the pile first, and the job that waited longest still gets every fourth turn.
#[test]
fn the_latest_words_are_read_first_and_the_longest_waiting_job_keeps_its_turn() {
    let f = Fixture::new();
    // Said on days 9, 1, 8, 2, 7, 3 and piled up in that order. The one of day 7
    // carries a clock 14 hours ahead: as text it would come before day 9, as a time it does not.
    for (n, day) in [9, 1, 8, 2, 7, 3].iter().enumerate() {
        let chat = format!("day{day}");
        let said = if *day == 7 { "2026-10-09T11:00:00+14:00".into() } else { format!("2026-10-0{day}T10:00:00Z") };
        f.capture(&format!("said-{n}"), &chat, FACT, "user", "contract", json!({}), &said);
        assert_eq!(f.claim("contract", &chat, Some(vec!["consolidate".into()]))["work"], json!([]));
    }
    assert_eq!(f.stored::<i64>("SELECT count(*) FROM jobs WHERE kind='extract' AND state='pending'"), 6);
    f.graph
        .store
        .write(|tx| {
            // Due in the order they were added; day 8 was tried once and refused.
            tx.sql().execute("UPDATE jobs SET available_at=rowid,attempts=(json_extract(payload,'$.conversation_id')='day8')", [])?;
            Ok(())
        })
        .unwrap();
    let queue = &f.processing.queue;
    let taken: Vec<String> = (0..6)
        .map(|_| queue.claim(&["extract".into()], &[]).unwrap().unwrap().payload["conversation_id"].as_str().unwrap().into())
        .collect();
    // Turns 1 to 3 the latest, turn 4 the longest waiting, then the latest again; the tried
    // one comes after all that were not.
    assert_eq!(taken, ["day9", "day7", "day3", "day1", "day2", "day8"]);
    assert!(queue.claim(&["extract".into()], &[]).unwrap().is_none());
}

// Recheck-B #5 (lane guard): reaching the failing-extraction cap must not stop the same
// claim from delivering consolidation work.
#[test]
fn failing_extraction_cap_never_blocks_consolidation_in_the_same_claim() {
    let f = Fixture::new();
    f.seed();
    f.extract("contract", "thread", FACT, "knowledge", false);
    for n in 0..crate::processing::PREP_FAILURES_PER_CLAIM + 1 {
        let conversation = format!("bad{n}");
        f.capture(&format!("bad-{n}"), &conversation, FACT, "user", "contract", json!({}), "2026-10-18T12:00:00Z");
        let work = f.claim("contract", &conversation, Some(vec!["extract".into()]));
        assert_eq!(work["work"][0]["kind"], "extract", "{work}");
    }
    // Test-only corruption: every pending/leased extraction now fails its preparation.
    f.graph
        .store
        .write(|tx| {
            tx.sql().execute(
                "UPDATE jobs SET payload=json_set(payload,'$.windows','corrupt'),state='pending',owner=NULL,\
                    lease_until=NULL,attempts=0 WHERE kind='extract' AND state<>'done'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    let claimed = f
        .processing
        .claim(Claim {
            agent: "fixture".into(),
            timezone_name: "UTC".into(),
            compaction: None,
            exclude: vec![],
            consolidate_now: true,
            kinds: Some(vec!["extract".into(), "consolidate".into()]),
            consolidation_start: None,
            consolidation_end: None,
            continuous: true,
            batch_size: 16,
        })
        .unwrap_or_else(|e| panic!("consolidation blocked behind failing extractions: {e:?}"));
    assert!(
        claimed["work"].as_array().unwrap().iter().any(|w| w["kind"] == "consolidate"),
        "{claimed}"
    );
}

/// Two related candidates of one conversation beside an existing decision and an existing fact.
fn plan_with_existing(f: &Fixture) -> (Value, String, String) {
    let source = f.capture("old", "thread", OLD_FACT, "user", "contract", json!({}), "2026-10-18T10:00:00Z");
    let mut existing = vec![];
    for typ in ["knowledge", "decision"] {
        let saved = f.graph.remember(serde_json::from_value(json!({
            "command_id":format!("old-{typ}"),
            "actor":"owner",
            "why":"Existing synthetic memory",
            "type":typ,
            "text":OLD_FACT,
            "scope":["professional"],
            "evidence":[{"episode_id":source,"quote":OLD_FACT}]
        })).unwrap()).unwrap();
        existing.push(saved["id"].as_str().unwrap().to_owned());
    }
    f.graph.store.write(|tx| {
        tx.sql().execute("UPDATE processing_progress SET seq=latest_seq", [])?;
        Ok(())
    }).unwrap();
    f.capture("new", "thread", FACT, "user", "contract", json!({}), "2026-10-18T12:00:00Z");
    let claimed = f.claim("contract", "thread", Some(vec!["extract".into()]));
    let work = &claimed["work"][0];
    let mut second = draft(FACT, "decision", false);
    second["key"] = json!("second");
    let windows = work["input"]["windows"].as_array().unwrap().iter().map(|window| {
        let found = window["text"].as_str().unwrap().contains(FACT);
        json!({"id":window["id"],"candidates":if found { json!([draft(FACT, "knowledge", false), second]) } else { json!([]) }})
    }).collect::<Vec<_>>();
    f.complete(work, json!({"windows":windows})).unwrap();
    let absorb = json!({
        "operation":"absorb",
        "target":existing[0],
        "absorbed":[existing[1]],
        "evidence":[{"episode_id":source,"quote":OLD_FACT,"occurrence":null}],
        "why":"Same words"
    });
    (absorb, existing[0].clone(), existing[1].clone())
}
const OLD_FACT: &str = "The harbour lantern project uses copper wiring.";
fn offer(f: &Fixture, targets: &[&String]) -> Value {
    let work = f.consolidate_work();
    let nodes = work["input"]["existing_nodes"].as_array().unwrap();
    for target in targets {
        assert!(nodes.iter().any(|node| node["id"] == json!(target)), "fixture offers the existing memories");
    }
    work
}
fn give_back(f: &Fixture, work: &Value) {
    f.processing.release(processing::Release {
        id: work["id"].as_str().unwrap().into(),
        owner: work["owner"].as_str().unwrap().into(),
        error: "service_rejected".into(),
    }).unwrap();
    f.graph.store.write(|tx| {
        tx.sql().execute("UPDATE jobs SET available_at=0 WHERE state='pending'", [])?;
        Ok(())
    }).unwrap();
}

#[test]
fn a_failed_repair_is_dropped_and_reported_and_the_decisions_stand() {
    let f = Fixture::new();
    let (absorb, survivor, other) = plan_with_existing(&f);
    let work = f.consolidate_work();
    let candidates = work["input"]["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 2);
    // Keep the case honest whatever discovery offered: both memories are supplied to the plan.
    let supplied = work["input"]["existing_nodes"].as_array().unwrap();
    assert!([&survivor, &other].iter().all(|id| supplied.iter().any(|node| node["id"] == json!(id))));
    let mut misquoted = absorb.clone();
    misquoted["operation"] = json!("link");
    misquoted.as_object_mut().unwrap().remove("absorbed");
    misquoted["target"] = json!(other);
    misquoted["dst"] = json!(survivor);
    misquoted["relation"] = json!("mentions");
    misquoted["evidence"][0]["quote"] = json!("words nobody wrote");
    let actions = candidates.iter().map(|c| action(c, "remember")).collect::<Vec<_>>();
    let result = f.complete(&work, json!({"actions":actions,"repairs":[absorb,misquoted]})).unwrap();
    for candidate in candidates {
        assert_eq!(result["results"][candidate["id"].as_str().unwrap()]["decision"], "promote");
    }
    assert_eq!(result["dropped_repairs"], json!([
        {"operation":"absorb","target":survivor,"code":"consolidation_absorb_type_mismatch"},
        {"operation":"link","target":other,"code":"candidate_quote_not_in_source"}
    ]));
    assert_eq!((&result["repair_results"], &result["set_aside"]), (&json!({}), &json!([])));
    for id in [&survivor, &other] {
        let history = f.graph.history(id).unwrap();
        assert_eq!((history.len(), &history[0]["state"]), (1, &json!("active")));
    }
}

#[test]
fn a_candidate_no_plan_gets_right_is_set_aside_and_its_batch_goes_on() {
    let f = Fixture::new();
    plan_with_existing(&f);
    let plan = |work: &Value| {
        work["input"]["candidates"].as_array().unwrap().iter().map(|candidate| {
            let mut plan = action(candidate, "remember");
            if candidate["type"] == "decision" {
                // Found only while the plan is written: nothing before it knows the rule.
                plan["scope"] = json!(["personal", "professional"]);
            }
            plan
        }).collect::<Vec<_>>()
    };
    let id = |work: &Value, typ: &str| {
        let all = work["input"]["candidates"].as_array().unwrap();
        all.iter().find(|c| c["type"] == typ).unwrap()["id"].as_str().unwrap().to_owned()
    };
    let (mut work, mut commits) = (offer(&f, &[]), f.stored::<i64>("SELECT count(*) FROM graph_commits"));
    for lease in 1..=2 {
        // Several plans under one lease are one refusal.
        for _ in lease..=2 {
            let error = f.complete(&work, json!({"actions":plan(&work)})).unwrap_err();
            assert_eq!(error.to_string(), "Only an entity may have both scopes");
        }
        assert_eq!(f.stored::<i64>("SELECT count(*) FROM graph_commits"), commits);
        give_back(&f, &work);
        let again = f.consolidate_work();
        assert_eq!(again["id"], work["id"]);
        let told = &again["input"]["previous_rejection"];
        assert_eq!(told["rejections"], lease);
        assert_eq!(told["references"], json!([{"candidate_id":id(&work, "decision"),"operation":"remember"}]));
        work = again;
    }
    let result = f.complete(&work, json!({"actions":plan(&work)})).unwrap();
    commits += 1;
    assert_eq!(f.stored::<i64>("SELECT count(*) FROM graph_commits"), commits);
    let (good, bad) = (id(&work, "knowledge"), id(&work, "decision"));
    assert_eq!(result["results"][&good]["decision"], "promote");
    assert_eq!(result["results"][&bad]["decision"], "defer");
    assert_eq!(result["set_aside"], json!([{"candidate_id":bad,"code":"Only an entity may have both scopes"}]));
    let days = f.stored::<f64>("SELECT (next_review_at-unixepoch())/86400.0 FROM candidate_decisions WHERE decision='defer'");
    assert!((6.9..7.1).contains(&days), "{days}");
    // Nothing of the undone step stayed.
    assert_eq!(f.stored::<i64>("SELECT count(*) FROM node_versions WHERE type='decision'"), 1);
    assert_eq!(f.stored::<i64>("SELECT count(*) FROM graph_evidence WHERE target NOT IN (SELECT id FROM node_versions \
        UNION SELECT id FROM edge_versions UNION SELECT id FROM candidates)"), 0);
}

#[test]
fn a_step_that_fails_after_it_wrote_leaves_nothing_and_the_next_one_stays() {
    let f = Fixture::new();
    let source = f.capture("old", "thread", OLD_FACT, "user", "contract", json!({}), "2026-10-18T10:00:00Z");
    let rows = "SELECT (SELECT count(*) FROM node_versions)+(SELECT count(*) FROM graph_evidence)";
    let commits = f.stored::<i64>("SELECT count(*) FROM graph_commits");
    let write = |tx: &memento_core::WriteTxn, typ: &str| {
        crate::TxGraph::remember(tx, "steps", &json!({
            "type":typ,
            "text":OLD_FACT,
            "scope":["professional"],
            "evidence":[{"episode_id":source,"quote":OLD_FACT}]
        }), false)
    };
    f.graph.store.write(|tx| {
        let count = || tx.sql().query_row(rows, [], |row| row.get::<_, i64>(0)).unwrap();
        let before = count();
        let failed = crate::consolidation::step(tx, || {
            write(tx, "decision")?;
            assert!(count() > before, "the step wrote before it failed");
            Err::<(), _>(memento_core::Error::Validation("a rule found late"))
        })?;
        assert_eq!((failed, count()), (Err("a rule found late"), before));
        crate::consolidation::step(tx, || write(tx, "knowledge"))?.unwrap();
        Ok(())
    }).unwrap();
    assert_eq!(f.stored::<i64>("SELECT count(*) FROM node_versions WHERE type='decision'"), 0);
    assert_eq!(f.stored::<i64>("SELECT count(*) FROM node_versions WHERE type='knowledge'"), 1);
    assert_eq!(f.stored::<i64>("SELECT count(*) FROM graph_commits"), commits);
}

#[test]
fn a_repair_only_batch_gets_one_correction_before_a_failed_repair_is_dropped() {
    let f = Fixture::new();
    let (absorb, survivor, other) = plan_with_existing(&f);
    let work = f.consolidate_work();
    reject_all(&f, &work);
    f.processing.maintain(processing::Maintenance {
        command_id: "look".into(),
        actor: "owner".into(),
        why: "Inspect both".into(),
        target_ids: vec![survivor.clone(), other.clone()],
        origin: None,
    }).unwrap();
    let work = offer(&f, &[&survivor, &other]);
    assert_eq!(work["input"]["candidates"], json!([]));
    let error = f.complete(&work, json!({"actions":[],"repairs":[absorb]})).unwrap_err();
    assert_eq!(error.to_string(), "consolidation_absorb_type_mismatch");
    give_back(&f, &work);
    let work = offer(&f, &[&survivor, &other]);
    assert_eq!(work["input"]["previous_rejection"]["references"], json!([{"target":survivor,"operation":"absorb"}]));
    let result = f.complete(&work, json!({"actions":[],"repairs":[absorb]})).unwrap();
    assert_eq!(result["dropped_repairs"][0]["code"], "consolidation_absorb_type_mismatch");
    assert_eq!(f.graph.history(&other).unwrap()[0]["state"], "active");
}

#[test]
fn while_candidates_wait_one_run_in_eight_repairs_and_new_groups_come_first() {
    for (runs, repairs) in [(6, false), (7, true)] {
        let f = Fixture::new();
        let text = "The observatory opens at nine.";
        let source = f.capture("one", "thread", text, "user", "contract", json!({}), "2026-10-18T12:00:00Z");
        let saved = f
            .graph
            .remember(
                serde_json::from_value(json!({
                    "command_id":"one","actor":"owner","why":"Original explicit source fact","type":"knowledge",
                    "text":text,"scope":["professional"],"evidence":[{"episode_id":source,"quote":text}]
                }))
                .unwrap(),
            )
            .unwrap();
        f.extract("contract", "thread", text, "knowledge", false);
        let group = f
            .processing
            .maintain(processing::Maintenance {
                command_id: "maintain".into(),
                actor: "owner".into(),
                why: "Inspect this subject".into(),
                target_ids: vec![saved["id"].as_str().unwrap().into()],
                origin: None,
            })
            .unwrap()["repair_group_id"]
            .clone();
        f.graph
            .store
            .write(|tx| {
                // An older group that has spread for long, its last run, and candidate runs since.
                tx.sql().execute(
                    "INSERT INTO repair_groups(id,seed_ids,frontier,reviewed_ids,state,generation,created_at,updated_at) \
                    SELECT 'spread',seed_ids,frontier,reviewed_ids,state,77,'2026-10-01','2026-10-01' FROM repair_groups",
                    [],
                )?;
                for run in 0..=runs {
                    let payload = if run == 0 { json!({"repair_group_id":"spread"}) } else { json!({"candidate_ids":["other"]}) };
                    let id = crate::jobs::Queue::insert(tx, &format!("run/{run}"), "consolidate", &payload)?;
                    tx.sql().execute("UPDATE jobs SET state='done' WHERE id=?", [id])?;
                }
                Ok(())
            })
            .unwrap();
        let work = f.consolidate_work();
        assert_eq!(work["input"]["candidates"].as_array().unwrap().is_empty(), repairs, "{runs} runs");
        if repairs {
            let active: String = f.stored("SELECT id FROM repair_groups WHERE active_job IS NOT NULL");
            assert_eq!(group, active.as_str());
        }
    }
}
