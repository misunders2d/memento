//! Bounded source-backed stewardship with one prepared graph authority cut.
use crate::util::*;
use crate::{Graph, jobs::Job, pipeline_schema::WorkResult};
use memento_core::{Error, Result};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::sync::Arc;
#[path = "consolidation_apply.rs"]
mod apply;
#[cfg(test)]
pub(crate) use apply::step;
#[path = "consolidation_context.rs"]
mod context_builder;
pub const VERSION: &str = "consolidate-v16";
pub const ELIGIBLE: &str = "EXISTS (SELECT 1 FROM graph_evidence g JOIN episodes e ON e.id=g.episode_id WHERE \
    g.target=c.id AND g.version=1 AND NOT (CASE WHEN e.kind='developer' THEN \
    legacy_native_context(e.source,e.kind,NULL,NULL) WHEN e.kind='user' AND e.source GLOB \
    'native:*:codex' THEN legacy_native_context(e.source,e.kind,e.text,e.metadata) ELSE 0 END))";
pub const UNPARKED: &str = "NOT EXISTS (SELECT 1 FROM historical_parked_candidates h WHERE h.candidate_id=c.id AND \
    h.released_at IS NULL)";
pub const AWAITING: &str = "(d.next_review_at>?3 OR (d.decision='review' AND NOT EXISTS (SELECT 1 FROM review_proposals \
    p WHERE p.id=d.target_id AND NOT EXISTS (SELECT 1 FROM review_decisions r WHERE \
    r.proposal_id=p.id) AND \
    ((json_extract(p.command,'$.identity.status')='exact_matches_not_supplied' AND EXISTS \
    (SELECT 1 FROM json_each(p.base_versions) j WHERE j.value<>(SELECT max(n.version) FROM \
    node_versions n WHERE n.id=j.key))) OR (json_extract(p.command,'$.op')='remember' AND \
    json_extract(p.command,'$.type')='person' AND json_type(p.command,'$.identity') IS \
    NULL)))))";

/// Advisory ANN lookup runs outside every writer transaction. Authority failures
/// propagate; the provider itself labels an unavailable derived search pending.
pub trait DiscoveryProvider: Send + Sync {
    fn discover(&self, candidate_ids: &[String]) -> Result<Value>;
}
#[derive(Clone)]
pub struct Consolidator {
    pub progress: Option<Arc<crate::batch_progress::Progress>>,
    pub graph: Graph,
    pub discovery: Option<Arc<dyn DiscoveryProvider>>,
    pub search_configured: bool,
}
impl Consolidator {
    pub fn new(graph: Graph) -> Self {
        Self {
            graph,
            progress: (std::env::var("MEMENTO_CONSOLIDATION_PROGRESS").as_deref() == Ok("1"))
                .then(Arc::default),
            discovery: None,
            search_configured: false,
        }
    }
    pub fn with_discovery(mut self, provider: Arc<dyn DiscoveryProvider>) -> Self {
        self.discovery = Some(provider);
        self.search_configured = true;
        self
    }
    pub fn prepare_discovery(&self, job: &Job) -> Result<Option<Value>> {
        if let Some(provider) = &self.discovery {
            let ids = strings(&job.payload["candidate_ids"])?;
            return Ok(Some(provider.discover(&ids)?));
        }
        Ok(self
            .search_configured
            .then(|| json!({"candidates":{},"pending":true})))
    }
    pub fn pending(
        &self,
        limit: usize,
        after: i64,
        through: i64,
        unreserved: bool,
    ) -> Result<Vec<Value>> {
        self.graph
            .store
            .read(|tx| pending_in(tx.sql(), limit, after, through, unreserved))
    }
    pub fn prepare(&self, job: &Job, discovery: Option<&Value>) -> Result<Value> {
        self.graph.store.read(|tx| {
            context_builder::prepare(
                tx.sql(),
                tx.data_dir(),
                job,
                discovery,
                self.search_configured,
            )
        })
    }
    /// The model's view of a leased context. Validation always reads the stored context,
    /// never this view, so the view omits storage bookkeeping the policy never names and
    /// shows source identities as packet-local equality labels. Nothing the model must echo
    /// (candidate, node, edge and episode ids, quotes, offsets) is changed.
    pub fn model_input(context: &Value) -> Value {
        let mut view = Value::Object(
            context
                .as_object()
                .into_iter()
                .flatten()
                .filter(|(key, _)| !key.starts_with('_') && *key != "loop_policy_version")
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        );
        // local_time (with weekday) resolves an explicit relative due date only.
        let zone = context["timezone"].as_str();
        let mut labels = SourceLabels::default();
        for (section, bookkeeping) in [
            ("candidates", &["run_id", "position", "decision_id"][..]),
            ("existing_nodes", &["commit_id"][..]),
            ("existing_relations", &["commit_id"][..]),
        ] {
            for item in view
                .get_mut(section)
                .and_then(Value::as_array_mut)
                .into_iter()
                .flatten()
            {
                let Some(fields) = item.as_object_mut() else {
                    continue;
                };
                for key in bookkeeping {
                    fields.remove(*key);
                }
                if section != "candidates" {
                    // Supplied nodes and relations are always the active current version.
                    if fields.get("state").is_some_and(|state| state == "active") {
                        fields.remove("state");
                    }
                    if fields.get("superseded_by").is_some_and(Value::is_null) {
                        fields.remove("superseded_by");
                    }
                }
                for reference in fields
                    .get_mut("evidence")
                    .and_then(Value::as_array_mut)
                    .into_iter()
                    .flatten()
                {
                    if section == "candidates" {
                        reference["local_time"] = json!(crate::loop_due::local_time(
                            reference["occurred_at"].as_str(),
                            zone
                        ));
                    }
                    labels.apply(reference);
                }
            }
        }
        for window in view
            .get_mut("raw_windows")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            labels.apply(window);
        }
        // A snapshot with no marker, date or choice says nothing.
        if let Some(snapshots) = view
            .get_mut("loop_snapshots")
            .and_then(Value::as_object_mut)
        {
            snapshots.retain(|_, snapshot| {
                snapshot
                    .as_object()
                    .is_none_or(|fields| fields.values().any(|value| !value.is_null()))
            });
        }
        view
    }
    pub fn apply(
        &self,
        job: &Job,
        context: &Value,
        output: &Value,
        agent: &str,
        model: Option<&str>,
        usage: Option<&Value>,
    ) -> WorkResult<Value> {
        apply::apply(self, job, context, output, agent, model, usage)
    }
}
/// Packet-local labels for the source identities a plan never outputs and only compares:
/// equal originals share one label, numbered by first appearance in packet order, so the
/// same stored context always yields the same view (claim and every `read` page). A native
/// id's original is its source, conversation and native id together.
#[derive(Default)]
struct SourceLabels {
    known: [std::collections::HashMap<String, String>; 3],
}
impl SourceLabels {
    fn apply(&mut self, reference: &mut Value) {
        // Some harnesses number native records per conversation (`step:3`, ordinals), so one
        // native id can name records in different conversations. Read before relabelling.
        let native = reference
            .get("native_id")
            .and_then(Value::as_str)
            .map(|native| {
                json!([
                    reference.get("source"),
                    reference.get("conversation_id"),
                    native
                ])
                .to_string()
            });
        for (known, (key, prefix)) in self.known.iter_mut().zip([
            ("conversation_id", 'k'),
            ("event_id", 'e'),
            ("native_id", 'n'),
        ]) {
            let original = if key == "native_id" {
                native.clone()
            } else {
                reference
                    .get(key)
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            };
            let Some(original) = original else {
                continue;
            };
            let next = known.len() + 1;
            let label = known
                .entry(original)
                .or_insert_with(|| format!("{prefix}{next}"))
                .clone();
            reference[key] = json!(label);
        }
    }
}
// Continuous claims start at row zero. Keep a small superset of undecided
// rowids outside the writer. Both source tables are append-only. The writer
// unions in every later candidate and every later decision (including a
// reopening), then applies all original predicates on its own snapshot.
#[derive(Default)]
pub(crate) struct PendingCut {
    candidates: i64,
    decisions: i64,
    positions: String,
}

const CHANGED: &str = "c.rowid IN (SELECT value FROM json_each(?6) UNION ALL \
    SELECT rowid FROM candidates WHERE rowid>?7 UNION ALL \
    SELECT a.rowid FROM candidate_decisions d CROSS JOIN candidates a \
    WHERE d.rowid>?8 AND a.id=d.candidate_id)";

impl PendingCut {
    pub(crate) fn advance(&self, db: &Connection) -> Result<Option<Self>> {
        let (candidates, decisions): (i64, i64) = db.query_row(
            "SELECT coalesce((SELECT max(rowid) FROM candidates),0), \
             coalesce((SELECT max(rowid) FROM candidate_decisions),0)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if (self.candidates, self.decisions) != (0, 0)
            && candidates - self.candidates < 512
            && decisions - self.decisions < 512
        {
            return Ok(None);
        }
        // No FTS dependency. A missing posting must never hide work.
        let filter = if self.positions.is_empty() { "1" } else { CHANGED };
        let mut stmt = db.prepare(&format!(
            "SELECT c.rowid FROM candidates c WHERE {filter} AND NOT EXISTS \
             (SELECT 1 FROM candidate_decisions d WHERE d.rowid=(SELECT max(x.rowid) \
             FROM candidate_decisions x WHERE x.candidate_id=c.id) \
             AND d.decision IN ('promote','reject')) LIMIT 8193"
        ))?;
        if !self.positions.is_empty() {
            stmt.raw_bind_parameter(6, &self.positions)?;
            stmt.raw_bind_parameter(7, self.candidates)?;
            stmt.raw_bind_parameter(8, self.decisions)?;
        }
        let mut rows = stmt.raw_query();
        let mut positions = Vec::new();
        while let Some(row) = rows.next()? {
            positions.push(row.get::<_, i64>(0)?);
        }
        // Large unprocessed imports keep the original streaming query.
        Ok(Some(Self {
            candidates,
            decisions,
            positions: if positions.len() > 8192 {
                String::new()
            } else {
                serde_json::to_string(&positions)?
            },
        }))
    }
}

pub fn pending_in(
    db: &Connection,
    limit: usize,
    after: i64,
    through: i64,
    unreserved: bool,
) -> Result<Vec<Value>> {
    pending_at(db, limit, after, through, unreserved, None)
}

pub(crate) fn pending_at(
    db: &Connection,
    limit: usize,
    after: i64,
    through: i64,
    unreserved: bool,
    cut: Option<&PendingCut>,
) -> Result<Vec<Value>> {
    let cut = cut.filter(|cut| !cut.positions.is_empty());
    let filter = if cut.is_some() { CHANGED } else { "1" };
    let sql = format!(
            "SELECT c.*,c.rowid AS position,r.recorded_at AS extracted_at,(SELECT d.id FROM \
            candidate_decisions d WHERE d.candidate_id=c.id ORDER BY d.rowid DESC LIMIT 1) AS \
            decision_id FROM candidates c JOIN extraction_runs r ON r.id=c.run_id WHERE {filter} AND \
            {ACTIVE_CANDIDATE} AND {ELIGIBLE} AND {UNPARKED} AND c.rowid>?1 AND c.rowid<=?2 AND (?5=0 \
            OR NOT EXISTS (SELECT 1 FROM jobs j,json_each(j.payload,'$.candidate_ids') held WHERE \
            j.kind='consolidate' AND j.state IN ('pending','leased') AND held.value=c.id)) AND NOT \
            EXISTS (SELECT 1 FROM candidate_decisions d WHERE d.candidate_id=c.id AND d.rowid=(SELECT \
            max(x.rowid) FROM candidate_decisions x WHERE x.candidate_id=c.id) AND {AWAITING}) ORDER BY \
            c.rowid LIMIT ?4"
    );
    let now = crate::jobs::timestamp();
    if let Some(cut) = cut {
        rows(db, &sql, params![after, through, now, limit as i64,
            i64::from(unreserved), cut.positions, cut.candidates, cut.decisions])
    } else {
        rows(db, &sql, params![after, through, now, limit as i64, i64::from(unreserved)])
    }
}
pub fn ineligible(db: &Connection, ids: &[String]) -> Result<Vec<String>> {
    if ids.is_empty() {
        return Ok(vec![]);
    }
    Ok(rows(
        db,
        &format!(
            "SELECT c.id FROM candidates c WHERE c.id IN (SELECT value FROM json_each(?)) AND NOT \
            ({ELIGIBLE} AND {UNPARKED})"
        ),
        [encode_json(&json!(ids))?],
    )?
    .into_iter()
    .map(|row| row["id"].as_str().unwrap().to_owned())
    .collect())
}
pub(super) fn strings(value: &Value) -> Result<Vec<String>> {
    value
        .as_array()
        .ok_or(Error::Validation("Invalid identifier list"))?
        .iter()
        .map(|value| {
            value
                .as_str()
                .map(str::to_owned)
                .ok_or(Error::Validation("Invalid identifier"))
        })
        .collect()
}
pub(super) fn unique(values: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    values
        .into_iter()
        .filter(|value| seen.insert(value.clone()))
        .collect()
}
pub fn native_trace(episode: &Value) -> Option<&'static str> {
    let source = episode["source"].as_str()?;
    let parts = source.split(':').collect::<Vec<_>>();
    if parts.len() != 3
        || parts[0] != "native"
        || parts[1].is_empty()
        || !["pi", "omp", "claude", "codex", "agy"].contains(&parts[2])
    {
        return None;
    }
    let metadata = &episode["metadata"];
    if metadata["native_id"].as_str().is_none_or(str::is_empty)
        || metadata.get("native_context_kinds").is_some()
        || metadata.get("content_item_kinds").is_some()
    {
        return None;
    }
    if episode["kind"] == "tool"
        && metadata["extraction_mode"] == "tool_output"
        && metadata["evidence_eligible"] != false
    {
        return Some("result");
    }
    if episode["kind"] == "assistant" && metadata["extraction_mode"] == "message" {
        return Some(if metadata["evidence_eligible"] == false {
            "attempt"
        } else {
            "assistant"
        });
    }
    None
}
pub(super) fn word_terms(text: &str, minimum: usize, limit: usize) -> Vec<String> {
    let folded = crate::unicode::casefold(text);
    let mut words = vec![];
    let mut current = String::new();
    for letter in folded.chars().chain(std::iter::once(' ')) {
        if crate::unicode::is_word(letter) {
            current.push(letter);
        } else if !current.is_empty() {
            if current.chars().count() >= minimum && !words.contains(&current) {
                words.push(current.clone());
                if words.len() == limit {
                    break;
                }
            }
            current.clear();
        }
    }
    words
}
pub(super) fn continuation(db: &Connection, target: &str) -> Result<Option<Vec<String>>> {
    let mut chain = vec![target.to_owned()];
    for _ in 0..64 {
        let n = node(db, chain.last().unwrap())?;
        if n["state"] == "active" {
            return Ok(Some(chain));
        }
        let Some(next) = n["superseded_by"].as_str() else {
            return Ok(None);
        };
        let proven = if n["state"] == "refined" {
            one(db, "SELECT 1 FROM edge_versions WHERE src=? AND rel='supersedes' AND dst=? AND version=1", params![next, n["id"].as_str()])?.is_some()
        } else if n["state"] == "merged" {
            one(
                db,
                "SELECT 1 FROM entity_merges WHERE source=? AND target=?",
                params![n["id"].as_str(), next],
            )?
            .is_some()
        } else {
            return Ok(None);
        };
        if !proven || chain.iter().any(|id| id == next) {
            return Ok(None);
        }
        chain.push(next.into());
    }
    Ok(None)
}
