//! Existing read-only viewer DTOs. Caller owns snapshot/HTTP Host/security headers.
mod discovery;
mod map;
pub use discovery::{DiscoveryQuery, discover};
pub use map::{CHILDREN, MapCache, MapQuery, map};
use crate::query_rows::{self, ACTIVE_CANDIDATE, one, rows};
use memento_ann::eligibility::visible_sql;
use memento_core::{Error, Result};
use memento_domain::loops;
use rusqlite::{Connection, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
pub const MAX_NODES: usize = 50_000;
pub const CSP: &str = "default-src 'self'; img-src 'self' data:; object-src 'none'; base-uri 'none'; \
    frame-ancestors 'none'; form-action 'none'";
pub const STATIC_FILES: &[&str] = &[
    "app.js",
    "explore.js",
    "map.js",
    "app.css",
    "memento.png",
    "layout-worker.js",
    "vendor/graphology.umd.min.js",
    "vendor/sigma.min.js",
    "vendor/forceatlas2.min.js",
];
pub(crate) const CURRENT_NODE: &str = "n.state='active' AND n.version=(SELECT max(v.version) FROM node_versions v WHERE v.id=n.id) \
    AND NOT EXISTS (SELECT 1 FROM forgotten_targets f WHERE f.target=n.id)";
pub(crate) const CURRENT_EDGE: &str = "e.state='active' AND e.version=(SELECT max(v.version) FROM edge_versions v WHERE v.id=e.id) \
    AND NOT EXISTS(SELECT 1 FROM forgotten_targets f WHERE f.target=e.id)";
pub(crate) const OPEN_LOOP: &str =
    "l.rowid=(SELECT max(x.rowid) FROM loop_events x WHERE x.target=l.target) AND l.state='open'";
/// The node set the viewer shows: current versions together with their commit.
/// The covering index keeps `recorded_at` reads off the large commit payloads;
/// SQLite otherwise prefers the primary key and walks their overflow pages.
const NODES: &str = "node_versions n JOIN graph_commits c INDEXED BY graph_commits_viewer_recorded_v1 \
    ON c.id=n.commit_id";
const IN_SCOPE: &str = "(?1 IS NULL OR EXISTS(SELECT 1 FROM json_each(n.scope) WHERE value=?1))";
const IN_IDS: &str = "n.id IN (SELECT value FROM json_each(?2))";
fn default_view() -> String {
    "memories".into()
}
fn fifty() -> u32 {
    50
}
fn hundred() -> u32 {
    100
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GraphQuery {
    #[serde(default = "default_view")]
    pub view: String,
    pub scope: Option<String>,
    #[serde(default)]
    pub all: bool,
    pub id: Option<String>,
    pub responsibility: Option<String>,
    /// Memories and around without loops, behaviors or global edge counts;
    /// memories also without edges. Node selection is unchanged.
    #[serde(default)]
    pub lite: bool,
}
impl Default for GraphQuery {
    fn default() -> Self {
        Self {
            view: default_view(),
            scope: None,
            all: false,
            id: None,
            responsibility: None,
            lite: false,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchQuery {
    pub q: String,
    pub scope: Option<String>,
    #[serde(default = "hundred")]
    pub limit: u32,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PageQuery {
    #[serde(default)]
    pub offset: u64,
    #[serde(default = "fifty")]
    pub limit: u32,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConversationQuery {
    pub source: String,
    pub conversation_id: String,
    #[serde(default)]
    pub after: u64,
    #[serde(default = "fifty")]
    pub limit: u32,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidatesQuery {
    pub q: Option<String>,
    #[serde(default)]
    pub offset: u64,
    #[serde(default = "fifty")]
    pub limit: u32,
}
pub(crate) fn scope(value: Option<&str>) -> Result<()> {
    if value.is_some_and(|s| !["personal", "professional"].contains(&s)) {
        return Err(Error::Validation("Invalid viewer scope"));
    }
    Ok(())
}
fn page(offset: u64, limit: u32, max: u32) -> Result<()> {
    if offset > i64::MAX as u64 || limit == 0 || limit > max {
        return Err(Error::Validation("Invalid viewer page bounds"));
    }
    Ok(())
}
fn whitespace(c: char) -> bool {
    c.is_whitespace() || ('\u{001c}'..='\u{001f}').contains(&c)
}
pub(crate) fn label(text: &str) -> String {
    text.split(whitespace)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(80)
        .collect()
}
pub(crate) fn within(item: &Value, scope: Option<&str>) -> bool {
    scope.is_none_or(|scope| {
        item["scope"]
            .as_array()
            .is_some_and(|s| s.iter().any(|v| v == scope))
    })
}
pub(crate) fn loop_value(row: &Value, now: &str) -> Value {
    json!({
        "due_at":row["due_at"],
        "deferred":row["deferred_until"].as_str().is_some_and(|v|!v.is_empty()&&v>now),
        "overdue":row["due_at"].as_str().is_some_and(|v|!v.is_empty()&&v<now),
        "responsibility":row["responsibility"].as_str().unwrap_or("unknown")
    })
}
pub(crate) fn behavior_map(db: &Connection, targets: &[String]) -> Result<HashMap<String, Value>> {
    // A behavior comes from the content commit (creation or same-ID
    // revision) that produced the current version, as in domain::behavior;
    // recovered legacy content resolves through the replacement it came from.
    let owners = rows(
        db,
        "WITH cur AS (SELECT c.id,c.version FROM node_versions c WHERE c.version=(SELECT \
        max(x.version) FROM node_versions x WHERE x.id=c.id) AND c.type='experience' AND c.id IN \
        (SELECT value FROM json_each(?1))), own AS (SELECT cur.id,coalesce(r.source_id,cur.id) AS \
        source,coalesce(r.source_version,cur.version) AS at FROM cur LEFT JOIN node_revisions r ON \
        r.id=cur.id AND r.version=(SELECT max(y.version) FROM node_revisions y WHERE y.id=cur.id \
        AND y.version<=cur.version)) SELECT own.id,own.source,d.version,d.commit_id FROM own JOIN \
        node_versions d ON d.id=own.source AND d.version=coalesce((SELECT max(r.version) FROM \
        node_revisions r WHERE r.id=own.source AND r.version<=own.at),1)",
        [serde_json::to_string(targets)?],
    )?;
    let ids = owners
        .iter()
        .map(|n| n["commit_id"].clone())
        .collect::<Vec<_>>();
    let mut parsed = HashMap::<String, HashMap<(String, i64), Value>>::new();
    // Legacy supersedes produced a replacement at version 1; same-ID
    // revisions produce the reported version of the revised memory.
    let produced = |outcome: &Value, operation: &str| -> Option<(String, i64)> {
        if let Some(id) = outcome["superseded_by"].as_str() {
            return Some((id.into(), 1));
        }
        let id = outcome["id"].as_str()?.to_owned();
        if operation == "remember" {
            return Some((id, 1));
        }
        outcome["version"]
            .as_i64()
            .filter(|version| *version > 1)
            .map(|version| (id, version))
    };
    for record in rows(
        db,
        "SELECT id,request,result FROM graph_commits WHERE id IN (SELECT value FROM json_each(?))",
        [serde_json::to_string(&ids)?],
    )? {
        let request: Value = serde_json::from_str(
            record["request"]
                .as_str()
                .ok_or(Error::Unavailable("Invalid behavior authority record"))?,
        )?;
        let result: Value = serde_json::from_str(
            record["result"]
                .as_str()
                .ok_or(Error::Unavailable("Invalid behavior authority result"))?,
        )?;
        let command = &request["command"];
        let mut found = HashMap::new();
        if command["op"] == "consolidate" {
            for action in command["output"]["actions"]
                .as_array()
                .into_iter()
                .flatten()
            {
                let outcome = &result["results"][action["candidate_id"].as_str().unwrap_or("")];
                if let Some(id) = produced(outcome, action["operation"].as_str().unwrap_or("")) {
                    if ["remember", "supersede"]
                        .contains(&action["operation"].as_str().unwrap_or(""))
                        && action["type"] == "experience"
                        && action["behavior"]
                            .as_object()
                            .is_some_and(|v| !v.is_empty())
                    {
                        found
                            .entry(id)
                            .or_insert_with(|| action["behavior"].clone());
                    }
                }
            }
            for repair in command["output"]["repairs"]
                .as_array()
                .into_iter()
                .flatten()
            {
                let outcome = &result["repair_results"][repair["target"].as_str().unwrap_or("")];
                if let Some(id) = produced(outcome, "supersede") {
                    if repair["operation"] == "supersede"
                        && repair["type"] == "experience"
                        && repair["behavior"]
                            .as_object()
                            .is_some_and(|v| !v.is_empty())
                    {
                        found
                            .entry(id)
                            .or_insert_with(|| repair["behavior"].clone());
                    }
                }
            }
        }
        parsed.insert(record["id"].as_str().unwrap().into(), found);
    }
    let mut result = HashMap::new();
    for owner in owners {
        let id = owner["id"].as_str().unwrap();
        let key = (
            owner["source"].as_str().unwrap().to_owned(),
            owner["version"].as_i64().unwrap_or(1),
        );
        if let Some(value) = parsed
            .get(owner["commit_id"].as_str().unwrap())
            .and_then(|m| m.get(&key))
        {
            result.insert(id.into(), value.clone());
        }
    }
    Ok(result)
}
/// Rank with exactly the rounded weight the viewer returns.
fn weight(pinned: i64, raw: f64) -> Result<f64> {
    if pinned != 0 {
        return Ok(1.0);
    }
    if !raw.is_finite() {
        return Err(Error::Unavailable("Invalid viewer weight"));
    }
    format!("{raw:.4}")
        .parse::<f64>()
        .map_err(|_| Error::Unavailable("Invalid viewer weight"))
}
/// One pass over the current in-scope nodes: their count and the memories view's
/// top 200 by returned weight (ties by id) together with the 100 most recently
/// recorded (ties by rowid), exactly the two ORDER BY ... LIMIT sets.
pub(crate) fn memory_rows_sql() -> String {
    format!(
        "SELECT n.id,n.rowid,n.pinned,coalesce(s.importance,0.5)*coalesce(s.decay,1),c.recorded_at \
        FROM {NODES} LEFT JOIN node_stats s ON s.node_id=n.id WHERE {CURRENT_NODE} AND {IN_SCOPE}"
    )
}
fn memory_selection(db: &Connection, scope: Option<&str>) -> Result<(usize, Vec<String>)> {
    let mut stmt = db.prepare_cached(&memory_rows_sql())?;
    let mut all = Vec::new();
    let mut found = stmt.query([scope])?;
    while let Some(r) = found.next()? {
        let id: String = r.get(0)?;
        let rowid: i64 = r.get(1)?;
        let weight = weight(r.get(2)?, r.get(3)?)?;
        let at: String = r.get(4)?;
        all.push((id, rowid, weight, at));
    }
    let total = all.len();
    all.sort_unstable_by(|a, b| {
        b.2.partial_cmp(&a.2)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    let mut chosen = all.iter().take(200).map(|n| n.0.clone()).collect::<HashSet<_>>();
    all.sort_unstable_by(|a, b| b.3.cmp(&a.3).then(a.1.cmp(&b.1)));
    chosen.extend(all.into_iter().take(100).map(|n| n.0));
    Ok((total, chosen.into_iter().collect()))
}
fn select_ids<P: rusqlite::Params>(db: &Connection, sql: &str, params: P) -> Result<Vec<String>> {
    Ok(rows(db, sql, params)?
        .into_iter()
        .map(|r| r["id"].as_str().unwrap().to_owned())
        .collect())
}
/// Current viewer nodes among `targets`, each mapped to whether it is inside the scope.
fn current(
    db: &Connection,
    scope: Option<&str>,
    targets: &[String],
) -> Result<HashMap<String, bool>> {
    Ok(rows(
        db,
        &format!("SELECT n.id,{IN_SCOPE} AS inside FROM {NODES} WHERE {IN_IDS} AND {CURRENT_NODE}"),
        params![scope, serde_json::to_string(targets)?],
    )?
    .into_iter()
    .map(|r| (r["id"].as_str().unwrap().to_owned(), r["inside"] == 1))
    .collect())
}
fn role<'a>(roles: &'a HashMap<String, Value>, target: &str) -> &'a str {
    roles
        .get(target)
        .and_then(|value| value["responsibility"].as_str())
        .unwrap_or("unknown")
}
/// Readable list of the open memory and relation loops the loop view counts,
/// soonest due first. A relation endpoint outside the scope is neither named nor linked.
fn loop_list(
    db: &Connection,
    loop_state: &dyn Fn(&str) -> Value,
    nodes: &[&String],
    edges: &[&Value],
    ends: &HashMap<String, bool>,
    cap: usize,
) -> Result<Vec<Value>> {
    let visible = |id: &str| ends.get(id) == Some(&true);
    let mut wanted = nodes.iter().map(|id| id.as_str()).collect::<Vec<_>>();
    for e in edges {
        wanted.extend(
            ["src", "dst"]
                .map(|k| e[k].as_str().unwrap())
                .into_iter()
                .filter(|id| visible(id)),
        );
    }
    let found = rows(
        db,
        &format!(
            "SELECT n.id,n.type,substr(n.text,1,240) AS text,n.scope FROM node_versions n WHERE \
            n.id IN (SELECT value FROM json_each(?1)) AND {CURRENT_NODE}"
        ),
        [serde_json::to_string(&wanted)?],
    )?
    .into_iter()
    .map(|r| (r["id"].as_str().unwrap().to_owned(), r))
    .collect::<HashMap<_, _>>();
    let mut items = Vec::new();
    for id in nodes {
        if let Some(n) = found.get(id.as_str()) {
            items.push(json!({"id":id,"kind":"memory","type":n["type"],
                "label":label(n["text"].as_str().unwrap()),
                "scope":query_rows::array(&n["scope"])?,"loop":loop_state(id)}));
        }
    }
    for e in edges {
        let end = |key: &str| {
            let id = e[key].as_str().unwrap();
            match found.get(id) {
                Some(n) if visible(id) => (json!(id), label(n["text"].as_str().unwrap())),
                _ => (Value::Null, "(memory in another scope)".into()),
            }
        };
        let ((src, from), (dst, to)) = (end("src"), end("dst"));
        let id = e["id"].as_str().unwrap();
        items.push(
            json!({"id":id,"kind":"relation","rel":e["rel"],"src":src,"dst":dst,
            "label":format!("{from} — {} → {to}", e["rel"].as_str().unwrap_or("")),
            "loop":loop_state(id)}),
        );
    }
    // Deferred last; dated before undated; earliest due first.
    let key = |v: &Value| {
        let due = v["loop"]["due_at"].as_str().unwrap_or("");
        (
            v["loop"]["deferred"] == true,
            due.is_empty(),
            due.to_owned(),
            v["id"].as_str().unwrap_or("").to_owned(),
        )
    };
    items.sort_by_cached_key(key);
    items.truncate(cap);
    Ok(items)
}
/// Stage clock for one graph request: names and elapsed microseconds only.
struct Stages(std::time::Instant, Vec<(&'static str, u128)>);
impl Stages {
    fn new() -> Self {
        Self(std::time::Instant::now(), Vec::new())
    }
    fn lap(&mut self, name: &'static str) {
        self.1.push((name, self.0.elapsed().as_micros()));
        self.0 = std::time::Instant::now();
    }
}
pub fn graph(db: &Connection, q: &GraphQuery, now: &str) -> Result<Value> {
    let started = std::time::Instant::now();
    let mut stages = Stages::new();
    let result = graph_timed(db, q, now, MAX_NODES, &mut stages);
    // One stderr line per request, like status_timing: no IDs, text or scope value.
    let stages_us = stages
        .1
        .into_iter()
        .map(|(k, v)| (k.to_owned(), json!(v as u64)))
        .collect::<serde_json::Map<_, _>>();
    eprintln!(
        "{}",
        json!({"event":"viewer_timing","view":q.view,"scoped":q.scope.is_some(),"lite":q.lite,
            "ok":result.is_ok(),"total_us":started.elapsed().as_micros() as u64,"stages_us":stages_us})
    );
    result
}
/// Each view selects its nodes in SQL; labels, behaviors and loop roles are
/// resolved only for what is returned. Header counts stay whole-graph.
#[cfg(test)]
pub(crate) fn graph_capped(
    db: &Connection,
    q: &GraphQuery,
    now: &str,
    cap: usize,
) -> Result<Value> {
    graph_timed(db, q, now, cap, &mut Stages::new())
}
fn count_nodes(db: &Connection, scope: Option<&str>) -> Result<usize> {
    Ok(db.query_row(
        &format!("SELECT count(*) FROM {NODES} WHERE {CURRENT_NODE} AND {IN_SCOPE}"),
        [scope],
        |r| r.get(0),
    )?)
}
/// The focus nodes and their current in-scope neighbors over current edges.
fn neighborhood(
    db: &Connection,
    scope: Option<&str>,
    focus: &HashSet<String>,
) -> Result<Vec<String>> {
    let others = select_ids(
        db,
        &format!(
            "SELECT e.dst AS id FROM edge_versions e WHERE e.src IN (SELECT value FROM json_each(?1)) \
        AND {CURRENT_EDGE} UNION SELECT e.src FROM edge_versions e WHERE e.dst IN (SELECT value \
        FROM json_each(?1)) AND {CURRENT_EDGE}"
        ),
        [serde_json::to_string(focus)?],
    )?;
    let mut chosen = focus.iter().cloned().collect::<Vec<_>>();
    chosen.extend(
        current(db, scope, &others)?
            .into_iter()
            .filter(|(id, scoped)| *scoped && !focus.contains(id))
            .map(|(id, _)| id),
    );
    Ok(chosen)
}
/// Viewer node values, sorted by id, for `chosen` (or every current in-scope node).
fn node_values(
    db: &Connection,
    scope: Option<&str>,
    chosen: Option<&[String]>,
) -> Result<Vec<Value>> {
    let select = format!(
        "SELECT n.id,n.type,substr(n.text,1,240) AS \
        text,n.scope,n.pinned,c.recorded_at,coalesce(s.importance,0.5)*coalesce(s.decay,1) AS \
        weight FROM {NODES} LEFT JOIN node_stats s ON s.node_id=n.id WHERE {CURRENT_NODE} AND \
        {IN_SCOPE}"
    );
    let found = match chosen {
        None => rows(db, &select, [scope])?,
        Some(chosen) => rows(
            db,
            &format!("{select} AND {IN_IDS}"),
            params![scope, serde_json::to_string(chosen)?],
        )?,
    };
    let mut nodes = Vec::new();
    for row in found {
        let weight = weight(
            row["pinned"].as_i64().unwrap_or(0),
            row["weight"]
                .as_f64()
                .ok_or(Error::Unavailable("Invalid viewer weight"))?,
        )?;
        nodes.push(json!({
            "id":row["id"],
            "type":row["type"],
            "label":label(row["text"].as_str().unwrap()),
            "scope":query_rows::array(&row["scope"] )?,
            "weight":weight,
            "at":row["recorded_at"],
            "behavior":null,
            "loop":null
        }));
    }
    nodes.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    Ok(nodes)
}
/// Current edges with both ends in `returned`, in rowid order. `whole` scans
/// every current edge instead of probing the endpoint indexes.
fn edges_among(db: &Connection, returned: &HashSet<String>, whole: bool) -> Result<Vec<Value>> {
    Ok(if whole {
        rows(db, &format!("SELECT e.id,e.src,e.rel,e.dst FROM edge_versions e WHERE {CURRENT_EDGE} ORDER BY e.rowid"), [])?
            .into_iter()
            .filter(|e| {
                returned.contains(e["src"].as_str().unwrap())
                    && returned.contains(e["dst"].as_str().unwrap())
            })
            .collect::<Vec<_>>()
    } else {
        rows(
            db,
            &format!("SELECT e.id,e.src,e.rel,e.dst FROM edge_versions e WHERE e.src IN (SELECT value FROM \
                json_each(?1)) AND e.dst IN (SELECT value FROM json_each(?1)) AND {CURRENT_EDGE} ORDER BY \
                e.rowid"),
            [serde_json::to_string(returned)?],
        )?
    })
}
/// `lite=true` for memories and around: the same node selection without loop
/// markers, behaviors or global edge counts. Memories return no edges and
/// count every current in-scope node; around counts only its neighborhood and
/// ignores `all`. Loop counts and node `behavior`/`loop` stay empty.
fn graph_lite(db: &Connection, q: &GraphQuery, cap: usize, stages: &mut Stages) -> Result<Value> {
    let inside = q.scope.as_deref();
    let mut result = json!({
        "view":q.view,
        "lite":true,
        "total_nodes":0,
        "total_edges":null,
        "loops":{"open":0,"deferred":0,"unresolved":0,"items":[],
            "candidates":{"total":0,"items":[]}},
        "too_large":false,
        "nodes":[],
        "edges":[]
    });
    let mut focus = HashSet::new();
    let chosen = if q.view == "around" {
        let id = q.id.clone().unwrap_or_default();
        if current(db, inside, std::slice::from_ref(&id))?.get(&id) != Some(&true) {
            return Err(Error::NotFound("Memory not found in this scope"));
        }
        focus.insert(id);
        let chosen = neighborhood(db, inside, &focus)?;
        result["total_nodes"] = json!(chosen.len());
        Some(chosen)
    } else if q.all {
        let total = count_nodes(db, inside)?;
        result["total_nodes"] = json!(total);
        if total > cap {
            result["too_large"] = json!(true);
            return Ok(result);
        }
        None
    } else {
        let (total, chosen) = memory_selection(db, inside)?;
        result["total_nodes"] = json!(total);
        Some(chosen)
    };
    if chosen.as_ref().is_some_and(|c| c.len() > cap) {
        result["too_large"] = json!(true);
        return Ok(result);
    }
    stages.lap("select");
    let mut nodes = node_values(db, inside, chosen.as_deref())?;
    for node in &mut nodes {
        node["focus"] = json!(focus.contains(node["id"].as_str().unwrap()));
    }
    stages.lap("nodes");
    if q.view == "around" {
        let returned = nodes
            .iter()
            .map(|n| n["id"].as_str().unwrap().to_owned())
            .collect::<HashSet<_>>();
        let mut edges = edges_among(db, &returned, false)?;
        for edge in &mut edges {
            edge["loop"] = Value::Null;
        }
        result["total_edges"] = json!(edges.len());
        result["edges"] = json!(edges);
        stages.lap("edges");
    }
    result["nodes"] = json!(nodes);
    Ok(result)
}
fn graph_timed(
    db: &Connection,
    q: &GraphQuery,
    now: &str,
    cap: usize,
    stages: &mut Stages,
) -> Result<Value> {
    scope(q.scope.as_deref())?;
    if q.responsibility
        .as_deref()
        .is_some_and(|value| !loops::valid_responsibility(value))
    {
        return Err(Error::Validation("Invalid loop responsibility"));
    }
    if !["memories", "behaviors", "loops", "around"].contains(&q.view.as_str()) {
        return Err(Error::Validation("Invalid graph view"));
    }
    let inside = q.scope.as_deref();
    if q.lite && ["memories", "around"].contains(&q.view.as_str()) {
        return graph_lite(db, q, cap, stages);
    }
    let wanted = q.responsibility.as_deref();
    // Unfiltered views show assigned loops; unresolved (unknown) ones only on request.
    let keep = |roles: &HashMap<String, Value>, target: &str| match wanted {
        None => role(roles, target) != "unknown",
        Some(w) => w == role(roles, target),
    };
    // The memories selection counts the same rows, so the scan runs once.
    let selection = if q.view == "memories" && !q.all {
        Some(memory_selection(db, inside)?)
    } else {
        None
    };
    let total_nodes = match &selection {
        Some((total, _)) => *total,
        None => count_nodes(db, inside)?,
    };
    stages.lap("total_nodes");
    // Resolve the current in-scope node set once; checking it per edge with correlated
    // version/scope subqueries took ~16 s on a production-sized graph.
    let total_edges: usize = db.query_row(
        &format!(
            "WITH shown(id) AS MATERIALIZED (SELECT n.id FROM {NODES} WHERE {CURRENT_NODE} AND {IN_SCOPE}) \
             SELECT count(*) FROM edge_versions e WHERE {CURRENT_EDGE} \
             AND e.src IN (SELECT id FROM shown) AND e.dst IN (SELECT id FROM shown)"
        ),
        [inside],
        |r| r.get(0),
    )?;
    stages.lap("total_edges");
    let markers = rows(
        db,
        &format!("SELECT l.target,l.due_at,l.deferred_until FROM loop_events l WHERE {OPEN_LOOP}"),
        [],
    )?
    .into_iter()
    .map(|row| (row["target"].as_str().unwrap().to_owned(), row))
    .collect::<HashMap<_, _>>();
    let targets = markers.keys().cloned().collect::<Vec<_>>();
    stages.lap("markers");
    let loop_nodes = current(db, inside, &targets)?;
    let loop_edges = rows(
        db,
        &format!(
            "SELECT e.id,e.src,e.rel,e.dst FROM edge_versions e WHERE e.id IN (SELECT value FROM \
            json_each(?1)) AND {CURRENT_EDGE}"
        ),
        [serde_json::to_string(&targets)?],
    )?
    .into_iter()
    .filter(|e| !loop_nodes.contains_key(e["id"].as_str().unwrap()))
    .collect::<Vec<_>>();
    let ends = current(
        db,
        inside,
        &loop_edges
            .iter()
            .flat_map(|e| {
                [
                    e["src"].as_str().unwrap().to_owned(),
                    e["dst"].as_str().unwrap().to_owned(),
                ]
            })
            .collect::<Vec<_>>(),
    )?;
    let loop_edges = loop_edges
        .into_iter()
        .filter(|e| {
            ends.contains_key(e["src"].as_str().unwrap())
                && ends.contains_key(e["dst"].as_str().unwrap())
        })
        .collect::<Vec<_>>();
    stages.lap("loop_targets");
    let candidate_rows = loops::visible_loop_targets(
        db,
        rows(
            db,
            &format!(
                "SELECT c.id,c.kind AS candidate_kind,c.src AS loop_src,c.dst AS \
        loop_dst,substr(c.text,1,240) AS text,c.scope,l.due_at,l.deferred_until FROM loop_events l \
        JOIN candidates c ON c.id=l.target WHERE {OPEN_LOOP} AND {ACTIVE_CANDIDATE} ORDER BY \
        l.due_at IS NULL,l.due_at,c.rowid DESC"
            ),
            [],
        )?,
    )?;
    // Roles are resolved only for loops this response can show or count: open
    // markers on retired memories, edges or candidates never reach the page.
    let shown = loop_nodes
        .keys()
        .cloned()
        .chain(
            loop_edges
                .iter()
                .map(|e| e["id"].as_str().unwrap().to_owned()),
        )
        .chain(
            candidate_rows
                .iter()
                .map(|r| r["id"].as_str().unwrap().to_owned()),
        )
        .collect::<Vec<_>>();
    stages.lap("loop_candidates");
    let roles = loops::responsibilities(db, &shown)?;
    stages.lap("responsibilities");
    let unknown = |id: &str| role(&roles, id) == "unknown";
    let mut unresolved = loop_nodes
        .iter()
        .filter(|(id, scoped)| **scoped && unknown(id))
        .count()
        + loop_edges
            .iter()
            .filter(|e| {
                (ends[e["src"].as_str().unwrap()] || ends[e["dst"].as_str().unwrap()])
                    && unknown(e["id"].as_str().unwrap())
            })
            .count();
    let loop_edges = loop_edges
        .into_iter()
        .filter(|e| keep(&roles, e["id"].as_str().unwrap()))
        .collect::<Vec<_>>();
    let listed_nodes = loop_nodes
        .iter()
        .filter(|(id, scoped)| **scoped && keep(&roles, id))
        .map(|(id, _)| id)
        .collect::<Vec<_>>();
    let listed_edges = loop_edges
        .iter()
        .filter(|e| ends[e["src"].as_str().unwrap()] || ends[e["dst"].as_str().unwrap()])
        .collect::<Vec<_>>();
    let loop_items = if q.view == "loops" {
        let state = |id: &str| {
            let mut row = markers[id].clone();
            row["responsibility"] = json!(role(&roles, id));
            loop_value(&row, now)
        };
        loop_list(db, &state, &listed_nodes, &listed_edges, &ends, cap)?
    } else {
        Vec::new()
    };
    let deferred = |target: &str| loop_value(&markers[target], now)["deferred"] == true;
    let mut looped = listed_nodes
        .iter()
        .map(|id| deferred(id))
        .collect::<Vec<_>>();
    looped.extend(
        listed_edges
            .iter()
            .map(|e| deferred(e["id"].as_str().unwrap())),
    );
    let mut candidates = Vec::new();
    for row in candidate_rows {
        let item = json!({
            "id":row["id"],
            "label":label(row["text"].as_str().unwrap()),
            "scope":query_rows::array(&row["scope"])?,
            "loop":null
        });
        if within(&item, inside) && unknown(row["id"].as_str().unwrap()) {
            unresolved += 1;
        }
        if within(&item, inside) && keep(&roles, row["id"].as_str().unwrap()) {
            looped.push(loop_value(&row, now)["deferred"] == true);
            candidates.push((row, item));
        }
    }
    let full_candidate_loops = q.all && q.view == "loops";
    let candidate_overflow = full_candidate_loops && candidates.len() > cap;
    let candidate_limit = if candidate_overflow {
        0
    } else if full_candidate_loops {
        cap
    } else {
        100
    };
    let candidate_total = candidates.len();
    candidates.truncate(candidate_limit);
    let items = candidates
        .into_iter()
        .map(|(mut row, mut item)| {
            row["responsibility"] = json!(role(&roles, row["id"].as_str().unwrap()));
            item["loop"] = loop_value(&row, now);
            item
        })
        .collect::<Vec<_>>();
    let loop_counts = json!({
        "open":looped.iter().filter(|d|!**d).count(),
        "deferred":looped.iter().filter(|d|**d).count(),
        "unresolved":unresolved,
        "items":loop_items,
        "candidates":{"total":candidate_total,"items":items}
    });
    let mut result = json!({
        "view":q.view,
        "total_nodes":total_nodes,
        "total_edges":total_edges,
        "loops":loop_counts,
        "too_large":false,
        "nodes":[],
        "edges":[]
    });
    stages.lap("loop_counts");
    let mut focus = HashSet::new();
    if q.view == "around" {
        let id = q.id.clone().unwrap_or_default();
        if current(db, inside, std::slice::from_ref(&id))?.get(&id) != Some(&true) {
            return Err(Error::NotFound("Memory not found in this scope"));
        }
        focus.insert(id);
    }
    // In the loop view "Show all" lists every loop candidate; it never loads unrelated memories.
    let all = q.all && q.view != "loops";
    // "Show all" is refused from the count alone, before any node is read.
    if (all && total_nodes > cap) || candidate_overflow {
        result["too_large"] = json!(true);
        return Ok(result);
    }
    let mut behaviors = None;
    match q.view.as_str() {
        "behaviors" => {
            let experiences = select_ids(
                db,
                &format!(
                    "SELECT n.id FROM {NODES} WHERE n.type='experience' AND {CURRENT_NODE} AND {IN_SCOPE}"
                ),
                [inside],
            )?;
            let map = behavior_map(db, &experiences)?;
            focus.extend(
                map.iter()
                    .filter(|(_, b)| !b["authority"].is_null())
                    .map(|(id, _)| id.clone()),
            );
            behaviors = Some(map);
        }
        "loops" => {
            focus.extend(
                loop_nodes
                    .iter()
                    .filter(|(id, scoped)| **scoped && keep(&roles, id))
                    .map(|(id, _)| id.clone()),
            );
            for edge in &loop_edges {
                for endpoint in ["src", "dst"] {
                    let id = edge[endpoint].as_str().unwrap();
                    if ends[id] {
                        focus.insert(id.to_owned());
                    }
                }
            }
        }
        _ => (),
    }
    let chosen = if all {
        None
    } else if let Some((_, ids)) = selection {
        Some(ids)
    } else {
        Some(neighborhood(db, inside, &focus)?)
    };
    if chosen.as_ref().is_some_and(|c| c.len() > cap) {
        result["too_large"] = json!(true);
        return Ok(result);
    }
    stages.lap("select");
    let mut nodes = node_values(db, inside, chosen.as_deref())?;
    let returned = nodes
        .iter()
        .map(|n| n["id"].as_str().unwrap().to_owned())
        .collect::<HashSet<_>>();
    stages.lap("nodes");
    let mut edges = edges_among(db, &returned, chosen.is_none())?;
    stages.lap("edges");
    let behaviors = match behaviors {
        Some(map) => map,
        None => behavior_map(
            db,
            &nodes
                .iter()
                .filter(|n| n["type"] == "experience")
                .map(|n| n["id"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>(),
        )?,
    };
    let loop_of = |id: &str| {
        markers.get(id).filter(|_| keep(&roles, id)).map(|row| {
            let mut row = row.clone();
            row["responsibility"] = json!(role(&roles, id));
            loop_value(&row, now)
        })
    };
    for node in &mut nodes {
        let id = node["id"].as_str().unwrap().to_owned();
        if let Some(behavior) = behaviors.get(&id) {
            node["behavior"] = behavior["authority"].clone();
        }
        if let Some(value) = loop_of(&id) {
            node["loop"] = value;
        }
        node["focus"] = json!(focus.contains(&id));
    }
    for edge in &mut edges {
        let id = edge["id"].as_str().unwrap().to_owned();
        // A loop on an ID that is also a current node belongs to the node.
        edge["loop"] = loop_of(&id)
            .filter(|_| !loop_nodes.contains_key(&id))
            .unwrap_or(Value::Null);
    }
    stages.lap("behaviors");
    result["nodes"] = json!(nodes);
    result["edges"] = json!(edges);
    Ok(result)
}
#[derive(Deserialize, Default)]
pub struct NodeQuery {
    pub scope: Option<String>,
    /// Continue the links after this cursor, from the previous reply's `links_next`.
    pub links_after: Option<i64>,
}
pub fn node(db: &Connection, id: &str, now: &str) -> Result<Value> {
    scoped_node(db,id,now,&NodeQuery::default())
}
/// Links returned at once; `links_total` always counts all of them.
const NODE_LINKS: usize = 200;
pub fn scoped_node(db: &Connection, id: &str, now: &str, q: &NodeQuery) -> Result<Value> {
    let inside = q.scope.as_deref();
    scope(inside)?;
    let row = one(
        db,
        &format!(
            "SELECT n.id,n.type,n.text,n.scope FROM node_versions n WHERE n.id=?2 AND {CURRENT_NODE} AND {IN_SCOPE} AND {}",
            visible_sql("n.id")
        ),
        params![inside,id],
    )?
    .ok_or(Error::NotFound("Memory not found"))?;
    let mut event = one(
        db,
        &format!(
            "SELECT l.due_at,l.deferred_until FROM loop_events l WHERE l.target=? AND {OPEN_LOOP}"
        ),
        [id],
    )?;
    if let Some(event) = event.as_mut() {
        event["responsibility"] = json!(loops::responsibility(db, id)?);
    }
    let linked = format!(
        "FROM edge_versions e JOIN \
        node_versions n ON n.id=CASE WHEN e.src=?2 THEN e.dst ELSE e.src END WHERE (e.src=?2 OR \
        e.dst=?2) AND {CURRENT_EDGE} AND {CURRENT_NODE} AND {IN_SCOPE} AND {}",
        visible_sql("n.id")
    );
    let links_total: i64 =
        db.query_row(&format!("SELECT count(*) {linked}"), params![inside, id], |r| r.get(0))?;
    let mut links = rows(
        db,
        &format!(
            "SELECT e.rowid AS cursor,e.rel,e.src,e.dst,n.id,n.type,substr(n.text,1,240) AS text {linked} \
            AND e.rowid>?3 ORDER BY e.rowid LIMIT ?4"
        ),
        params![inside, id, q.links_after.unwrap_or(0), NODE_LINKS as i64 + 1],
    )?;
    let links_next = (links.len() > NODE_LINKS).then(|| links[NODE_LINKS - 1]["cursor"].clone());
    links.truncate(NODE_LINKS);
    let behavior = if row["type"] == "experience" {
        behavior_map(db, &[id.to_owned()])?.remove(id)
    } else {
        None
    };
    Ok(json!({
        "id":row["id"],
        "type":row["type"],
        "text":row["text"],
        "scope":query_rows::array(&row["scope"] )?,
        "behavior":behavior,
        "loop":event.map(|l|loop_value(&l,now)),
        "links":links.into_iter().map(|l|json!({
            "rel":l["rel"],
            "outgoing":l["src"]==id,
            "id":l["id"],
            "type":l["type"],
            "label":label(l["text"].as_str().unwrap())
        })).collect::<Vec<_>>(),
        "links_total":links_total,
        "links_next":links_next
    }))
}
pub fn literal_match(q: &str) -> Option<String> {
    let query = q
        .split(whitespace)
        .filter(|s| !s.is_empty())
        .map(|s| format!("\"{}\"", s.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" ");
    if query.is_empty() { None } else { Some(query) }
}
pub fn search(db: &Connection, q: &SearchQuery) -> Result<Value> {
    scope(q.scope.as_deref())?;
    page(0, q.limit, 200)?;
    if q.q.is_empty() || q.q.chars().count() > 512 {
        return Err(Error::Validation("Invalid viewer search query"));
    }
    let Some(query) = literal_match(&q.q) else {
        return Ok(json!({"results":[]}));
    };
    let result = rows(
        db,
        &format!(
            "SELECT n.id,n.type,substr(n.text,1,240) AS text,n.scope FROM node_fts JOIN node_versions n \
        ON n.id=node_fts.id AND n.version=node_fts.version WHERE node_fts MATCH ?1 AND \
        {CURRENT_NODE} AND (?2 IS NULL OR EXISTS(SELECT 1 FROM json_each(n.scope) WHERE value=?2)) \
        AND {} ORDER BY bm25(node_fts),n.id LIMIT ?3",
            visible_sql("n.id")
        ),
        params![query, q.scope, q.limit],
    )?;
    Ok(json!({
        "results":result.into_iter().map(|r|json!({"id":r["id"],"type":r["type"],"label":label(r["text"].as_str().unwrap())})).collect::<Vec<_>>()
    }))
}
pub fn conversations(db: &Connection, q: &PageQuery) -> Result<Value> {
    page(q.offset, q.limit, 100)?;
    let total: i64 = db.query_row(
        "SELECT count(*) FROM processing_progress WHERE latest_seq>seq",
        [],
        |r| r.get(0),
    )?;
    let mut items = rows(
        db,
        "SELECT p.source,p.conversation_id,p.seq AS cursor,p.latest_at,h.parked_through,h.live_seq \
        AS live_cursor,(h.source IS NOT NULL) AS parked FROM processing_progress p LEFT JOIN \
        historical_parking h ON h.source=p.source AND h.conversation_id=p.conversation_id WHERE \
        p.latest_seq>p.seq ORDER BY p.latest_at DESC,p.source,p.conversation_id LIMIT ? OFFSET ?",
        params![q.limit, q.offset],
    )?;
    for row in &mut items {
        row["parked"] = json!(row["parked"].as_i64().unwrap() != 0);
    }
    Ok(json!({"total":total,"items":items}))
}
pub fn conversation<F: FnMut(&Value) -> Result<Option<String>>>(
    db: &Connection,
    q: &ConversationQuery,
    mut original: F,
) -> Result<Value> {
    page(q.after, q.limit, 100)?;
    for s in [&q.source, &q.conversation_id] {
        if s.is_empty() || s.chars().count() > 256 {
            return Err(Error::Validation("Invalid conversation identity"));
        }
    }
    let records = rows(
        db,
        "SELECT \
            e.seq,e.id,e.source,e.conversation_id,e.kind,e.occurred_at,e.captured_at,e.text,e.text_runs,e.text_sha256,e.raw_frame \
            FROM episodes e WHERE e.source=? AND e.conversation_id=? AND e.seq>? AND NOT EXISTS(SELECT \
            1 FROM forgotten_sources f WHERE f.source=e.source AND f.event_id=e.event_id) ORDER BY \
            e.seq LIMIT ?",
        params![q.source, q.conversation_id, q.after, q.limit],
    )?;
    let mut items = Vec::new();
    for row in records {
        let text = match original(&row) {
            Ok(v) => v,
            Err(Error::Unavailable(_)) => None,
            Err(error) => return Err(error),
        };
        let truncated = text.as_ref().is_some_and(|t| t.chars().count() > 4000);
        items.push(json!({
            "seq":row["seq"],
            "id":row["id"],
            "kind":row["kind"],
            "at":if row["occurred_at"].is_null(){row["captured_at"].clone()}else{row["occurred_at"].clone()},
            "text":text.map(|t|t.chars().take(4000).collect::<String>()),
            "truncated":truncated
        }));
    }
    Ok(json!({"items":items}))
}
pub fn candidates(db: &Connection, q: &CandidatesQuery) -> Result<Value> {
    page(q.offset, q.limit, 100)?;
    if q.q.as_ref().is_some_and(|s| s.chars().count() > 512) {
        return Err(Error::Validation("Invalid candidate query"));
    }
    let query = q.q.as_deref().and_then(literal_match);
    let predicate = format!(
        "{ACTIVE_CANDIDATE} AND (?1 IS NULL OR c.id IN (SELECT id FROM candidate_fts WHERE \
        candidate_fts MATCH ?1))"
    );
    let total: i64 = db.query_row(
        &format!("SELECT count(*) FROM candidates c WHERE {predicate}"),
        [&query],
        |r| r.get(0),
    )?;
    let mut items = rows(
        db,
        &format!(
            "SELECT c.id,c.kind,c.type,substr(c.text,1,400) AS \
        text,c.confidence,c.scope,g.recorded_at,(SELECT d.decision FROM candidate_decisions d WHERE \
        d.candidate_id=c.id ORDER BY d.rowid DESC LIMIT 1) AS decision,(SELECT l.state FROM \
        loop_events l WHERE l.target=c.id ORDER BY l.rowid DESC LIMIT 1) AS loop FROM candidates c \
        JOIN extraction_runs r ON r.id=c.run_id JOIN graph_commits g ON g.id=r.commit_id WHERE \
        {predicate} ORDER BY c.rowid DESC LIMIT ?2 OFFSET ?3"
        ),
        params![query, q.limit, q.offset],
    )?;
    for row in &mut items {
        row["scope"] = query_rows::array(&row["scope"])?;
        row["loop"] = json!(row["loop"] == "open");
    }
    Ok(json!({"total":total,"items":items}))
}
pub fn host_allowed(host: &str, allowed: &[String]) -> bool {
    crate::trusted_host(allowed, host)
}
