//! Committed usage and ranking-only recency; no age-based eligibility changes.
use crate::util::*;
use crate::{Graph, context, dto};
use chrono::Utc;
use memento_core::{Error, Result, WriteTxn};
use rusqlite::{Connection, params};
use serde_json::{Value, json};

pub fn query_key(query: &str) -> String {
    let folded = crate::unicode::casefold(query);
    let mut words = std::collections::BTreeSet::new();
    let mut word = String::new();
    for letter in folded.chars().chain(std::iter::once(' ')) {
        if crate::unicode::is_word(letter) {
            word.push(letter);
        } else if !word.is_empty() {
            words.insert(std::mem::take(&mut word));
        }
    }
    memento_core::raw::sha256(words.into_iter().collect::<Vec<_>>().join(" ").as_bytes())
}
pub fn transfer_usage(tx: &WriteTxn, source: &str, target: &str) -> Result<()> {
    if source == target {
        return Ok(());
    }
    tx.sql().execute("INSERT INTO node_stats(node_id,importance,decay,archived,access_count,last_cited_at) SELECT \
        ?,importance,decay,archived,access_count,last_cited_at FROM node_stats WHERE node_id=? ON \
        CONFLICT(node_id) DO UPDATE SET \
        importance=max(node_stats.importance,excluded.importance),decay=max(node_stats.decay,excluded.decay),archived=min(node_stats.archived,excluded.archived),access_count=node_stats.access_count+excluded.access_count,last_cited_at=CASE \
        WHEN node_stats.last_cited_at IS NULL OR \
        julianday(excluded.last_cited_at)>julianday(node_stats.last_cited_at) THEN \
        excluded.last_cited_at ELSE node_stats.last_cited_at END", params![target, source])?;
    tx.sql().execute(
        "INSERT INTO query_feedback(query_key,target,shown,cited) SELECT query_key,?,shown,cited \
        FROM query_feedback WHERE target=? ON CONFLICT(query_key,target) DO UPDATE SET \
        shown=query_feedback.shown+excluded.shown,cited=query_feedback.cited+excluded.cited",
        params![target, source],
    )?;
    Ok(())
}
pub fn cite(graph: &Graph, command: dto::Citation) -> Result<Value> {
    required(&command.event_id, 512, "Invalid citation event identifier")?;
    if command
        .query
        .as_deref()
        .is_some_and(|value| value.chars().count() > 4096)
    {
        return Err(Error::Validation("Citation query too long"));
    }
    let mut ids = command.ids;
    ids.sort();
    ids.dedup();
    let mut shown = command.shown;
    shown.sort();
    shown.dedup();
    let request = json!({"op":"cite","ids":ids,"query":command.query,"shown":shown});
    let context = context(
        format!("cite/{}", command.event_id),
        "harness/citation".into(),
        "Memory citations in committed assistant output".into(),
    );
    graph.store.command(&context, &request, |tx, _commit| {
        let mut accepted = vec![];
        let mut demand_jobs = vec![];
        let mut demand_skipped = vec![];
        let now = now();
        for target in &ids {
            let n = one(tx.sql(), "SELECT state FROM node_versions WHERE id=? ORDER BY version DESC LIMIT 1", [target])?;
            let candidate = one(tx.sql(), &format!("SELECT c.id,c.src,c.dst FROM candidates c WHERE c.id=? AND {ACTIVE_CANDIDATE}"), [target])?;
            let chunk = one(tx.sql(), "SELECT episode_id,start,end FROM episode_chunks WHERE id=?", [target])?;
            let episode_id = chunk
                .as_ref()
                .and_then(|value| value["episode_id"].as_str())
                .unwrap_or(target);
            let episode = one(tx.sql(), "SELECT e.* FROM episodes e WHERE e.id=? AND NOT EXISTS (SELECT 1 FROM forgotten_sources f \
                WHERE f.source=e.source AND f.event_id=e.event_id)", [episode_id])?;
            if n.as_ref().is_none_or(|value| value["state"] != "active")
                && candidate.is_none()
                && episode.is_none()
            {
                continue;
            }
            tx.sql().execute("INSERT INTO node_stats(node_id,access_count,last_cited_at) VALUES (?,1,?) ON \
                CONFLICT(node_id) DO UPDATE SET \
                access_count=access_count+1,last_cited_at=excluded.last_cited_at,archived=0,decay=1,importance=min(1,importance+0.05)", params![target, now])?;
            accepted.push(target.clone());
            if let Some(candidate) = candidate {
                for name in ["id", "src", "dst"] {
                    if let Some(id) = candidate[name].as_str() {
                        tx.sql().execute("UPDATE historical_parked_candidates SET released_at=? WHERE released_at IS NULL AND candidate_id=?", params![now, id])?;
                        tx.touch_target(id)?;
                    }
                }
            }
            if let Some(episode) = episode {
                // The processing module installs this already-existing demand
                // admission callback. Refuse to acknowledge raw citation without
                // it rather than silently dropping demand activation semantics.
                let (job, skipped) = crate::demand_extract(
                    tx,
                    &episode,
                    chunk.as_ref().and_then(|value| value["start"].as_i64()),
                    chunk.as_ref().and_then(|value| value["end"].as_i64()),
                )?;
                if skipped {
                    demand_skipped.push(target.clone());
                } else if let Some(job) = job {
                    if !demand_jobs.contains(&job) {
                        demand_jobs.push(job);
                    }
                }
            }
        }
        if let Some(query) = command.query.as_deref().filter(|value| !value.is_empty()) {
            let key = query_key(query);
            let mut targets = shown.clone();
            targets.extend(accepted.iter().cloned());
            targets.sort();
            targets.dedup();
            for target in targets {
                tx.sql().execute(
                    "INSERT INTO query_feedback(query_key,target,shown,cited) VALUES (?,?,?,?) ON \
                        CONFLICT(query_key,target) DO UPDATE SET \
                        shown=shown+excluded.shown,cited=cited+excluded.cited",
                    params![
                        key,
                        target,
                        i64::from(shown.contains(&target)),
                        i64::from(accepted.contains(&target))
                    ],
                )?;
            }
        }
        let unknown = ids
            .iter()
            .filter(|target| !accepted.contains(target))
            .cloned()
            .collect::<Vec<_>>();
        Ok(json!({
            "cited":accepted,
            "unknown_or_inactive":unknown,
            "demand_jobs":demand_jobs,
            "demand_skipped":demand_skipped
        }))
    })
}

pub fn query_recency(
    db: &Connection,
    record: &Value,
    authority: Option<&str>,
    source_override: Option<Option<&str>>,
) -> Result<Value> {
    query_recency_at(db, record, authority, source_override, Utc::now())
}
pub fn query_recency_at(
    db: &Connection,
    record: &Value,
    authority: Option<&str>,
    source_override: Option<Option<&str>>,
    ranked_at: chrono::DateTime<Utc>,
) -> Result<Value> {
    let target = get_str(record, "id")?;
    let source = if let Some(value) = source_override {
        value.map(str::to_owned)
    } else if record["tier"] == "raw" {
        one(
            db,
            "SELECT occurred_at FROM episodes WHERE id=?",
            [record["episode_id"].as_str().unwrap_or(target)],
        )?
        .and_then(|value| value["occurred_at"].as_str().map(str::to_owned))
    } else {
        one(
            db,
            "SELECT e.occurred_at FROM graph_evidence g JOIN episodes e ON e.id=g.episode_id WHERE \
            g.target=? AND g.version=? AND e.occurred_at IS NOT NULL AND NOT EXISTS (SELECT 1 FROM \
            forgotten_sources f WHERE f.source=e.source AND f.event_id=e.event_id) ORDER BY \
            julianday(e.occurred_at) DESC,e.id LIMIT 1",
            params![target, record["version"].as_i64()],
        )?
        .and_then(|value| value["occurred_at"].as_str().map(str::to_owned))
    };
    let cited = if let Some(existing) = record
        .get("last_cited_at")
        .or_else(|| record.get("_last_cited_at"))
    {
        existing.as_str().map(str::to_owned)
    } else {
        one(
            db,
            "SELECT last_cited_at FROM node_stats WHERE node_id=?",
            [target],
        )?
        .and_then(|value| value["last_cited_at"].as_str().map(str::to_owned))
    };
    let source_at = source.as_deref().and_then(|value| parse_time(value).ok());
    let cited_at = cited.as_deref().and_then(|value| parse_time(value).ok());
    let anchor = source_at.into_iter().chain(cited_at).max();
    let age = anchor
        .map(|at| (ranked_at - at).num_microseconds().unwrap_or(0) as f64 / 86400.0 / 1000000.0)
        .unwrap_or(0.0)
        .max(0.0);
    let decay = if record["pinned"].as_i64().unwrap_or(0) != 0
        || record["pinned"] == true
        || authority == Some("explicit_user")
    {
        1.0
    } else {
        (-age / 90.0).exp2()
    };
    Ok(json!({
        "source_occurred_at":source_at.map(format_time),
        "ranking_anchor":anchor.map(format_time),
        "decay":decay
    }))
}

// Only continuous, empty passes can repeat indefinitely. Frozen nights still
// publish atomically with finished_at, and explicit refreshes bypass this gate.
#[derive(Default)]
pub(crate) struct ContinuousRefresh {
    last: std::sync::Mutex<Option<(i64, chrono::DateTime<Utc>)>>,
}

fn watermark(db: &Connection) -> Result<i64> {
    // Graph commands, including citations, append a commit in the same transaction.
    Ok(db.query_row("SELECT coalesce(max(rowid),0) FROM graph_commits", [], |r| r.get(0))?)
}

impl ContinuousRefresh {
    pub(crate) fn run(&self, graph: &Graph, instant: chrono::DateTime<Utc>) -> Result<()> {
        let Ok(mut last) = self.last.try_lock() else {
            return Ok(());
        };
        let mut lap = std::time::Instant::now();
        let pending = graph.store.read(|tx| {
            let cut = watermark(tx.sql())?;
            if last.is_some_and(|(prev, at)| {
                prev == cut && at <= instant && instant - at < chrono::Duration::minutes(5)
            }) {
                return Ok(None);
            }
            Ok(Some((cut, calculate(tx.sql(), instant)?)))
        })?;
        let Some((cut, scores)) = pending else {
            return Ok(());
        };
        crate::work_timing::lap("importance_read", &mut lap);
        let applied = graph.store.write(|tx| publish_current(tx, cut, &scores))?;
        crate::work_timing::lap("importance_publish", &mut lap);
        if applied {
            *last = Some((cut, instant));
        } else {
            crate::work_timing::count("importance_stale", 1);
        }
        Ok(())
    }
}

struct Score {
    rowid: i64,
    id: String,
    importance: f64,
    decay: f64,
}

fn publish_current(tx: &WriteTxn, cut: i64, scores: &[Score]) -> Result<bool> {
    // Media ingestion only inserts fresh nodes with default stats and no
    // edges. Its writes commute with publishing this snapshot: the result
    // is exactly refresh-then-ingest. Keep the old cut so the next pass
    // includes those nodes. All other commands (including cites) fence us.
    let changed: bool = tx.sql().query_row(
        "SELECT EXISTS(SELECT 1 FROM graph_commits WHERE rowid>? AND \
         (command_id NOT GLOB 'job/*' OR json_extract(request,'$.command.op') IS NOT 'media_ingest'))",
        [cut],
        |row| row.get(0),
    )?;
    if changed {
        return Ok(false);
    }
    publish(tx, scores)?;
    Ok(true)
}

fn publish(tx: &WriteTxn, scores: &[Score]) -> Result<()> {
    let mut stmt = tx.sql().prepare_cached(
        "UPDATE node_stats SET importance=?,decay=?,archived=0 WHERE rowid=? AND node_id=?",
    )?;
    for score in scores {
        stmt.execute(params![score.importance, score.decay, score.rowid, score.id])?;
    }
    Ok(())
}

pub fn refresh(tx: &WriteTxn, instant: Option<chrono::DateTime<Utc>>) -> Result<usize> {
    let scores = calculate(tx.sql(), instant.unwrap_or_else(Utc::now))?;
    publish(tx, &scores)?;
    Ok(scores.len())
}

fn calculate(db: &Connection, instant: chrono::DateTime<Utc>) -> Result<Vec<Score>> {
    let mut stmt = db.prepare_cached(
        "WITH current_nodes AS (SELECT n.id,n.version,n.type,n.pinned FROM node_versions n WHERE n.state='active' AND \
        n.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=n.id)),current_edges AS \
        (SELECT e.src,e.dst FROM edge_versions e WHERE e.state='active' AND e.version=(SELECT \
        max(x.version) FROM edge_versions x WHERE x.id=e.id)),neighbors AS (SELECT src AS id,dst AS \
        neighbor FROM current_edges UNION SELECT dst,src FROM current_edges),degrees AS (SELECT \
        n.id,n.type,count(DISTINCT l.neighbor) AS degree FROM current_nodes n LEFT JOIN neighbors l \
        ON l.id=n.id GROUP BY n.id),norms AS (SELECT type,avg(degree) AS mean_degree FROM degrees \
        GROUP BY type) SELECT \
        n.id,n.pinned,s.access_count,s.last_cited_at,d.degree,t.mean_degree,(SELECT c.recorded_at \
        FROM node_versions v JOIN graph_commits c INDEXED BY graph_commits_viewer_recorded_v1 \
        ON c.id=v.commit_id WHERE v.id=n.id ORDER BY \
        v.version LIMIT 1) AS created_at,(SELECT count(DISTINCT e.episode_id) FROM graph_evidence e \
        WHERE e.target=n.id AND e.version=n.version) AS sources,s.rowid FROM current_nodes n JOIN \
        node_stats s ON s.node_id=n.id JOIN degrees d ON d.id=n.id JOIN norms t ON t.type=n.type",
    )?;
    let mut scores = Vec::new();
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let mut base = row.get::<_, Option<String>>(6)?
            .as_deref()
            .map(parse_time)
            .transpose()?
            .unwrap_or(instant);
        if let Some(cited) = row.get::<_, Option<String>>(3)? {
            base = base.max(parse_time(&cited)?);
        }
        let age = (instant - base).num_microseconds().unwrap_or(0) as f64 / 86400.0 / 1e6;
        let degree: f64 = row.get(4)?;
        let mean: f64 = row.get(5)?;
        let cited: f64 = row.get(2)?;
        let sources: f64 = row.get(7)?;
        let pinned: bool = row.get(1)?;
        let importance = if pinned {
            1.0
        } else {
            (0.30
                + 0.25 * degree / (degree + mean + 1.0)
                + 0.30 * cited / (cited + 3.0)
                + 0.15 * sources / (sources + 3.0))
                .min(0.95)
        };
        let decay = if pinned {
            1.0
        } else {
            (-age.max(0.0) / 90.0).exp2()
        };
        scores.push(Score {
            rowid: row.get(8)?,
            id: row.get(0)?,
            importance,
            decay,
        });
    }
    scores.sort_unstable_by_key(|s| s.rowid);
    Ok(scores)
}

#[test]
fn continuous_refresh_allows_concurrent_citation_and_discards_stale_scores() {
    let f = crate::tests::Fixture::new();
    let id = f.remember("old", "Old belief", "old")["id"].as_str().unwrap().to_owned();
    let graph = &f.graph;
    let instant = Utc::now();
    let (cut, scores) = graph.store.read(|tx| {
        let cut = watermark(tx.sql())?;
        let receipt = graph.cite(dto::Citation {
            event_id: "mid-refresh".into(),
            ids: vec![id.clone()],
            shown: vec![],
            query: None,
        })?;
        assert_eq!(receipt["cited"], json!([id]));
        Ok((cut, calculate(tx.sql(), instant)?))
    }).unwrap();
    assert_eq!(scores.len(), 1);
    graph.store.write(|tx| {
        assert!(!publish_current(tx, cut, &scores)?);
        let score: f64 = tx.sql().query_row(
            "SELECT importance FROM node_stats WHERE node_id=?", [&id], |r| r.get(0),
        )?;
        assert_eq!(score, 0.55);
        Ok(())
    }).unwrap();

    let gate = ContinuousRefresh::default();
    crate::work_timing::take();
    gate.run(graph, instant).unwrap();
    assert!(crate::work_timing::take().contains_key("importance_publish"));
    gate.run(graph, instant).unwrap();
    assert!(!crate::work_timing::take().contains_key("importance_read"));
    let expected = 0.30 + 0.30 / 4.0 + 0.15 / 4.0;
    graph.store.read(|tx| {
        let score: f64 = tx.sql().query_row(
            "SELECT importance FROM node_stats WHERE node_id=?", [&id], |r| r.get(0),
        )?;
        assert_eq!(score, expected);
        Ok(())
    }).unwrap();
    f.remember("new", "New belief", "new");
    gate.run(graph, instant).unwrap();
    assert!(crate::work_timing::take().contains_key("importance_publish"));
}

#[test]
fn media_ingest_during_refresh_keeps_its_defaults_and_does_not_starve_publication() {
    let f = crate::tests::Fixture::new();
    f.remember("before", "Old belief", "old");
    let store = &f.graph.store;
    let (cut, scores) = store.read(|tx| {
        Ok((watermark(tx.sql())?, calculate(tx.sql(), Utc::now())?))
    }).unwrap();
    store.command(
        &context("job/fixture".into(), "fixture".into(), "media".into()),
        &json!({"op":"media_ingest"}),
        |tx, _| {
            tx.sql().execute("INSERT INTO node_stats(node_id) VALUES('new-media')", [])?;
            Ok(json!({}))
        },
    ).unwrap();
    store.write(|tx| {
        assert!(publish_current(tx, cut, &scores)?);
        let values: (f64, f64) = tx.sql().query_row(
            "SELECT a.importance,b.importance FROM node_stats a,node_stats b \
             WHERE a.node_id=? AND b.node_id='new-media'",
            [&scores[0].id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(values, (scores[0].importance, 0.5));
        assert_ne!(cut, watermark(tx.sql())?);
        Ok(())
    }).unwrap();
}
