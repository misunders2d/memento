//! Compare the cited messages, never the order in which workers processed them.
use crate::{TxGraph, util::*};
use memento_core::{Result, WriteTxn};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::cmp::Ordering;

pub fn enabled() -> bool {
    std::env::var("MEMENTO_CONSOLIDATION_CHRONOLOGY").as_deref() == Ok("1")
}

fn compare(a: &Value, b: &Value) -> Option<Ordering> {
    let date = |v: &Value| parse_time(v["occurred_at"].as_str()?).ok();
    match date(a).zip(date(b)).map(|(a, b)| a.cmp(&b)) {
        None | Some(Ordering::Equal)
            if a["source"] == b["source"] && a["conversation_id"] == b["conversation_id"] =>
        {
            Some(a["seq"].as_i64()?.cmp(&b["seq"].as_i64()?))
        }
        order => order,
    }
}

// One cited message must be later than every current source. In particular,
// the sequence number cannot break ties across conversations.
fn reason(cited: &[Value], current: &[Value]) -> Option<&'static str> {
    if current.is_empty() || cited.is_empty() {
        return Some("undated");
    }
    let mut reason = "older";
    for message in cited {
        let mut newer = true;
        for prior in current {
            match compare(message, prior) {
                Some(Ordering::Greater) => continue,
                None => reason = "undated",
                Some(Ordering::Equal) if reason != "undated" => reason = "same_time",
                _ => (),
            }
            newer = false;
        }
        if newer {
            return None;
        }
    }
    Some(reason)
}

pub(crate) fn automatic(
    tx: &WriteTxn,
    commit: &str,
    mut request: Value,
    candidate: Option<&str>,
    guard: bool,
) -> Result<Value> {
    if !guard {
        return TxGraph::supersede(tx, commit, &request, false);
    }
    let target = get_str(&request, "old")?;
    let current = rows(
        tx.sql(),
        "SELECT DISTINCT e.id,e.source,e.conversation_id,e.seq,e.occurred_at
        FROM graph_evidence g JOIN episodes e ON e.id=g.episode_id
        WHERE g.target=?1 AND g.version=(SELECT max(version) FROM node_versions WHERE id=?1)",
        [target],
    )?;
    // Only candidate sources actually cited by the action count. Repairs
    // must cite inherited evidence, so only compare their additional messages.
    let mut cited = rows(
        tx.sql(),
        "SELECT DISTINCT e.id,e.source,e.conversation_id,e.seq,e.occurred_at
        FROM json_each(?1) j JOIN episodes e ON e.id=json_extract(j.value,'$.episode_id')
        WHERE ?2 IS NULL OR EXISTS (SELECT 1 FROM graph_evidence g
        WHERE g.target=?2 AND g.version=1 AND g.episode_id=e.id)",
        params![encode_json(&request["evidence"])?, candidate],
    )?;
    let has_citations = !cited.is_empty();
    cited.retain(|e| !current.iter().any(|old| old["id"] == e["id"]));
    if has_citations && cited.is_empty() {
        let mut result = TxGraph::supersede(tx, commit, &request, false)?;
        if result["status"] == "pending_review" {
            return Ok(result);
        }
        result["chronology_reread"] = json!(if candidate.is_some() {
            "same_message"
        } else {
            "repair_reread"
        });
        return Ok(result);
    }
    let hold = reason(&cited, &current);
    if let Some(reason) = hold {
        request["chronology_review"] = json!(reason);
    }
    let mut result = TxGraph::supersede(tx, commit, &request, false)?;
    if let Some(reason) = hold {
        result["chronology_review"] = json!(reason);
    }
    Ok(result)
}

pub fn pending(db: &Connection) -> Result<Value> {
    let mut counts = json!({"older":0,"same_time":0,"undated":0});
    for row in rows(db,"SELECT json_extract(p.command,'$.chronology_review') AS reason,count(*) AS n
        FROM review_proposals p WHERE NOT EXISTS (SELECT 1 FROM review_decisions d WHERE d.proposal_id=p.id)
        AND json_extract(p.command,'$.chronology_review') IS NOT NULL GROUP BY reason", [])? {
        counts[get_str(&row,"reason")?] = row["n"].clone();
    }
    Ok(counts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::Fixture;

    #[test]
    fn ties_and_missing_dates_only_use_local_sequence() {
        let mut earlier = json!({"source":"s","conversation_id":"a","seq":1,"occurred_at":"2026-03-01T00:00:00Z"});
        let mut later = earlier.clone();
        later["seq"] = json!(2);
        later["occurred_at"] = json!("2026-03-01T01:00:00+01:00");
        let check = |a, b| reason(&[a], &[b]);
        assert_eq!(check(later.clone(), earlier.clone()), None);
        assert_eq!(check(earlier.clone(), later.clone()), Some("older"));
        later["source"] = json!("other");
        assert_eq!(check(later.clone(), earlier.clone()), Some("same_time"));
        earlier["occurred_at"] = Value::Null;
        assert_eq!(check(later.clone(), earlier.clone()), Some("undated"));
        assert_eq!(check(earlier.clone(), later.clone()), Some("undated"));
        later["source"] = json!("s");
        assert_eq!(check(later, earlier), None);
    }

    #[test]
    fn guard_uses_only_cited_own_messages_and_proposals_can_be_released() {
        for (guard, candidate, sources, held) in [
            (true, Some("candidate"), vec!["early", "extra"], true),
            (true, Some("candidate"), vec!["early", "late"], false),
            (false, Some("candidate"), vec!["early"], false),
            (true, Some("candidate"), vec!["fixture-episode"], false),
            (
                true,
                Some("candidate"),
                vec!["fixture-episode", "early"],
                true,
            ),
            (true, None, vec!["fixture-episode", "early"], true),
            (true, None, vec!["fixture-episode", "late"], false),
            (true, None, vec!["fixture-episode"], false),
        ] {
            let f = Fixture::new();
            let target = f.remember("base", "First assertion", "old")["id"].clone();
            let evidence: Vec<_> = sources
                .iter()
                .map(|id| json!({"episode_id":id,"quote":"new"}))
                .collect();
            let command = json!({"op":"supersede","old":target,"kind":"correction",
                "new":{"type":"knowledge","scope":["professional"],"text":"Second assertion"},
                "evidence":evidence,"retire_relations":[]});
            let ctx = crate::context("revise".into(), "test".into(), "Check chronology".into());
            let result = f.graph.store.command(&ctx,&command,|tx,commit| {
                for (id,day) in [("early","17"),("late","19"),("extra","20")] {
                    tx.sql().execute("INSERT INTO episodes(id,source,event_id,conversation_id,kind,text,occurred_at,metadata,captured_at)
                        VALUES (?1,'contract',?1,'thread','user','new',?2,'{}',?2)",params![id,format!("2026-10-{day}T12:00:00Z")])?;
                    if id != "extra" {
                        tx.sql().execute("INSERT INTO graph_evidence VALUES ('candidate',1,?,0,3,'new')",[id])?;
                    }
                }
                tx.sql().execute("INSERT INTO graph_evidence VALUES ('candidate',1,'fixture-episode',0,3,'new')",[])?;
                automatic(tx,commit,command.clone(),candidate,guard)
            }).unwrap();
            let status = || {
                f.graph
                    .store
                    .read(|tx| {
                        Ok((
                            node(tx.sql(), target.as_str().unwrap())?["version"].clone(),
                            pending(tx.sql())?["older"].clone(),
                        ))
                    })
                    .unwrap()
            };
            if held {
                assert_eq!(result["status"], "pending_review");
                assert_eq!(status(), (json!(1), json!(1)));
                f.graph
                    .decide_review(
                        serde_json::from_value(
                            json!({"command_id":"approve","actor":"owner","why":"Verify release",
                    "decision":"approve","proposal_id":result["id"]}),
                        )
                        .unwrap(),
                    )
                    .unwrap();
            }
            assert_eq!(status(), (json!(2), json!(0)));
            if sources == ["fixture-episode"] {
                assert_eq!(
                    result["chronology_reread"],
                    if candidate.is_some() {
                        "same_message"
                    } else {
                        "repair_reread"
                    }
                );
            } else {
                assert!(result["chronology_reread"].is_null());
            }
        }
    }
}
