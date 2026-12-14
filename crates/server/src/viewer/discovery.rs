//! Bounded read-only browsing and connection finding on the current viewer snapshot.
use super::{CURRENT_EDGE, CURRENT_NODE, IN_SCOPE, label, scope};
use crate::query_rows::{array, rows};
use memento_ann::eligibility::{HIDDEN_MEDIA_SQL, visible_sql};
use memento_core::{Error, Result};
use rusqlite::{Connection, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscoveryQuery {
    kind: String,
    #[serde(default)]
    links: bool,
    scope: Option<String>,
    from: Option<String>,
    to: Option<String>,
    before: Option<String>,
    cursor: Option<i64>,
    category: Option<String>,
    month: Option<String>,
}

const PAGE: usize = 60;
const MAX_VISITS: usize = 25000;
const MAX_EDGES: usize = 60000;

fn node_filter() -> String {
    format!("{CURRENT_NODE} AND {IN_SCOPE} AND {}", visible_sql("n.id"))
}

fn decorate(nodes: &mut [Value]) -> Result<()> {
    for n in nodes {
        n["label"] = json!(label(n["label"].as_str().unwrap_or_default()));
        n["scope"] = array(&n["scope"])?;
    }
    Ok(())
}

fn nodes_by_id(db: &Connection, inside: Option<&str>, ids: &[String]) -> Result<Vec<Value>> {
    let mut nodes = rows(
        db,
        &format!(
            "SELECT n.id,n.type,n.scope,substr(n.text,1,240) AS label,c.recorded_at AS at
         FROM node_versions n JOIN graph_commits c INDEXED BY graph_commits_viewer_recorded_v1 ON c.id=n.commit_id
         WHERE n.id IN (SELECT value FROM json_each(?2)) AND {}",
            node_filter()
        ),
        params![inside, serde_json::to_string(ids)?],
    )?;
    decorate(&mut nodes)?;
    Ok(nodes)
}

pub fn discover(db: &Connection, q: &DiscoveryQuery) -> Result<Value> {
    let inside = q.scope.as_deref();
    scope(inside)?;
    if q.kind == "path" {
        return path(
            db,
            inside,
            q.from.as_deref().unwrap_or_default(),
            q.to.as_deref().unwrap_or_default(),
        );
    }
    let cursor = q.cursor.unwrap_or(i64::MAX);
    if cursor <= 0 {
        return Err(Error::Validation("Invalid discovery cursor"));
    }
    if matches!(q.kind.as_str(), "conflicts" | "connections") {
        return link_page(db, inside, cursor, q.kind == "conflicts");
    }
    // Send aggregate counts only. Each group can be opened with the same
    // scope, visibility and recording-month predicate as the overview.
    if q.kind == "library" && q.category.is_none() {
        let groups = rows(db, &format!(
            "SELECT n.type, coalesce(strftime('%Y-%m',c.recorded_at),'undated') AS month, count(*) AS count
             FROM node_versions n NOT INDEXED CROSS JOIN graph_commits c INDEXED BY graph_commits_viewer_recorded_v1 ON c.id=n.commit_id
             WHERE {CURRENT_NODE} AND {IN_SCOPE} AND n.id NOT IN ({HIDDEN_MEDIA_SQL})
             GROUP BY n.type,month ORDER BY month DESC,n.type"
        ),[inside])?;
        return Ok(json!({"groups":groups,"nodes":[],"edges":[]}));
    }
    // Keyset by insertion order. A timeline is a filter on visible, current
    // versions by recording date. Never resurrect a deleted or superseded fact.
    let mut date = None;
    let mut anchor = None;
    let predicate = match q.kind.as_str() {
        "recent" => "1",
        "notes" => "n.type <> 'media'",
        "library" => {
            date = q.month.clone();
            anchor = q.category.as_deref();
            "n.type=?4 AND (?3 IS NULL OR coalesce(strftime('%Y-%m',c.recorded_at),'undated')=?3)"
        }
        "decisions" => "n.type='decision'",
        "timeline" => {
            let day = chrono::NaiveDate::parse_from_str(
                q.before.as_deref().unwrap_or_default(),
                "%Y-%m-%d",
            )
            .map_err(|_| Error::Validation("Expected a calendar day"))?;
            date = Some(day.to_string());
            "date(c.recorded_at)<=?3"
        }
        "revisit" => {
            anchor = q.from.as_deref();
            if let Some(id) = anchor {
                if nodes_by_id(db, inside, &[id.to_owned()])?.is_empty() {
                    return Err(Error::NotFound("Memory not found in this scope"));
                }
            }
            "julianday(c.recorded_at)<=julianday('now','-30 days') AND
             NOT EXISTS(SELECT 1 FROM node_stats s WHERE s.node_id=n.id AND julianday(s.last_cited_at)>julianday('now','-30 days'))"
        }
        _ => return Err(Error::Validation("Invalid discovery view")),
    };
    let linked = if q.kind == "revisit" && anchor.is_some() {
        format!(
        "AND n.id<>?4 AND n.id IN (SELECT e.dst FROM edge_versions e WHERE e.src=?4 AND {CURRENT_EDGE}
         UNION SELECT e.src FROM edge_versions e WHERE e.dst=?4 AND {CURRENT_EDGE})"
    )
    } else {
        String::new()
    };
    // The type index sorts every decision by rowid before applying LIMIT.
    // Walk backwards from the page cursor instead. Linked reads still use the ID index.
    let scan = if !linked.is_empty() {
        ""
    } else {
        "NOT INDEXED"
    };
    // SQLite otherwise probes media and episode provenance before joining the
    // commit. CASE skips those random reads for every discarded recording date.
    let filter = match q.kind.as_str() {
        "timeline" | "revisit" | "library" | "notes" => {
            format!("CASE WHEN {predicate} THEN {} ELSE 0 END", node_filter())
        }
        _ => format!("{} AND {predicate}", node_filter()),
    };
    let sql = format!(
        "SELECT n.rowid AS cursor,n.id,n.type,n.scope,substr(n.text,1,240) AS label,c.recorded_at AS at
         FROM node_versions n {scan} JOIN graph_commits c INDEXED BY graph_commits_viewer_recorded_v1 ON c.id=n.commit_id
         WHERE n.rowid<?2 AND {filter} {linked} ORDER BY n.rowid DESC LIMIT ?5"
    );
    let mut nodes = rows(
        db,
        &sql,
        params![inside, cursor, date, anchor, PAGE as i64 + 1],
    )?;
    let more = nodes.len() > PAGE;
    nodes.truncate(PAGE);
    decorate(&mut nodes)?;
    let next = more.then(|| nodes[PAGE - 1]["cursor"].clone());
    let edges = if q.links {
        let ids = nodes.iter().map(|n| &n["id"]).collect::<Vec<_>>();
        rows(db,&format!("SELECT e.id,e.src,e.dst,e.rel,c.recorded_at AS at
              FROM edge_versions e JOIN graph_commits c INDEXED BY graph_commits_viewer_recorded_v1 ON c.id=e.commit_id
              WHERE e.src IN (SELECT value FROM json_each(?1)) AND e.dst IN (SELECT value FROM json_each(?1))
              AND {CURRENT_EDGE} AND (?2 IS NULL OR date(c.recorded_at)<=?2) ORDER BY e.rowid LIMIT 3000"),
              params![serde_json::to_string(&ids)?,date.filter(|_| q.kind=="timeline")])?
    } else {
        Vec::new()
    };
    Ok(json!({"nodes":nodes,"edges":edges,"next":next}))
}

fn link_page(db: &Connection, inside: Option<&str>, cursor: i64, conflicts: bool) -> Result<Value> {
    // Page by actual relationships. Recently uploaded files can otherwise
    // fill every slot with isolated nodes. No inferred or synthetic edges.
    let condition = if conflicts {
        "e.rel IN ('contradicts','conflicts_with','disagrees_with','incompatible_with','refutes','contradicted_by')"
    } else {
        "e.src <> e.dst"
    };
    let limit = if conflicts { PAGE } else { 144 };
    let sql = format!(
        "SELECT e.id,e.src,e.dst,e.rel,e.rowid AS cursor FROM edge_versions e
         WHERE e.rowid<?2 AND {condition}
         AND {CURRENT_EDGE}
         AND EXISTS(SELECT 1 FROM node_versions n WHERE n.id=e.src AND {filter})
         AND EXISTS(SELECT 1 FROM node_versions n WHERE n.id=e.dst AND {filter})
         ORDER BY e.rowid DESC LIMIT ?3",
        filter = node_filter()
    );
    let mut edges = rows(db, &sql, params![inside, cursor, limit as i64 + 1])?;
    let more = edges.len() > limit;
    edges.truncate(limit);
    let next = more.then(|| edges[limit - 1]["cursor"].clone());
    let ids = edges
        .iter()
        .flat_map(|e| ["src", "dst"].map(|key| e[key].as_str().unwrap().to_owned()))
        .collect::<Vec<_>>();
    let nodes = nodes_by_id(db, inside, &ids)?;
    Ok(json!({"nodes":nodes,"edges":edges,"next":next}))
}

struct Frontier {
    layer: Vec<String>,
    parent: HashMap<String, (String, Value)>,
}
impl Frontier {
    fn start(id: &str) -> Self {
        Self {
            layer: vec![id.to_owned()],
            parent: HashMap::from([(id.to_owned(), (String::new(), Value::Null))]),
        }
    }
    fn trace(&self, mut id: String) -> (Vec<String>, Vec<Value>) {
        let mut nodes = vec![id.clone()];
        let mut edges = Vec::new();
        while let Some((prev, edge)) = self.parent.get(&id) {
            if edge.is_null() {
                break;
            }
            nodes.push(prev.clone());
            edges.push(edge.clone());
            id = prev.clone();
        }
        (nodes, edges)
    }
}

// Expand one complete BFS layer on the smaller side. Keep edge direction in the
// result even when the shortest connection traverses it backwards.
fn path(db: &Connection, inside: Option<&str>, from: &str, to: &str) -> Result<Value> {
    if from.is_empty() || to.is_empty() || from == to {
        return Err(Error::Validation("Choose two different memories"));
    }
    if nodes_by_id(db, inside, &[from.to_owned(), to.to_owned()])?.len() != 2 {
        return Err(Error::NotFound("Memory not found in this scope"));
    }
    let mut a = Frontier::start(from);
    let mut b = Frontier::start(to);
    let mut budget = MAX_EDGES;
    let filter = node_filter();
    let branch = |src: &str, dst: &str| {
        format!(
            "SELECT e.{src},e.{dst},e.id,e.src,e.dst,e.rel FROM edge_versions e
         WHERE e.{src} IN (SELECT value FROM json_each(?2)) AND {CURRENT_EDGE}
         AND EXISTS(SELECT 1 FROM node_versions n WHERE n.id=e.{dst} AND {filter})"
        )
    };
    let mut step = db.prepare(&format!(
        "{} UNION ALL {} LIMIT ?3",
        branch("src", "dst"),
        branch("dst", "src")
    ))?;
    while !a.layer.is_empty() && !b.layer.is_empty() {
        let (side, other) = if a.layer.len() <= b.layer.len() {
            (&mut a, &b)
        } else {
            (&mut b, &a)
        };
        let mut edges = step.query(params![
            inside,
            serde_json::to_string(&side.layer)?,
            budget as i64 + 1
        ])?;
        side.layer.clear();
        while let Some(edge) = edges.next()? {
            if budget == 0 || side.parent.len() + other.parent.len() >= MAX_VISITS {
                return Err(Error::Unavailable(
                    "Connection search limit reached. Try a narrower scope.",
                ));
            }
            budget -= 1;
            let id: String = edge.get(1)?;
            if side.parent.contains_key(&id) {
                continue;
            }
            let link = json!({"id":edge.get::<_,String>(2)?,"src":edge.get::<_,String>(3)?,"dst":edge.get::<_,String>(4)?,"rel":edge.get::<_,String>(5)?});
            side.parent.insert(id.clone(), (edge.get(0)?, link));
            if other.parent.contains_key(&id) {
                let (mut ids, mut links) = a.trace(id.clone());
                ids.reverse();
                links.reverse();
                let (tail, rest) = b.trace(id);
                ids.extend(tail.into_iter().skip(1));
                links.extend(rest);
                let nodes = nodes_by_id(db, inside, &ids)?;
                return Ok(json!({"nodes":nodes,"edges":links,"path":ids}));
            }
            side.layer.push(id);
        }
    }
    Ok(json!({"nodes":[],"edges":[],"path":[]}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn paths_preserve_relations_and_fail_closed_on_hidden_intermediates() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("
        CREATE TABLE node_versions(id TEXT,version,state,scope,commit_id,type,text);
        CREATE TABLE edge_versions(id,version,state,src,dst,rel,commit_id);
        CREATE TABLE graph_commits(id,recorded_at);
        CREATE INDEX graph_commits_viewer_recorded_v1 ON graph_commits(id,recorded_at);
        CREATE TABLE node_stats(node_id,last_cited_at);
        CREATE TABLE forgotten_targets(target);
        CREATE TABLE captured_media(node_id,sha256);
        CREATE TABLE captured_media_refs(episode_id,sha256);
        CREATE TABLE media_files(node_id,sha256);
        CREATE TABLE episodes(id,event_id,source);
        CREATE TABLE forgotten_sources(source,event_id);
        INSERT INTO graph_commits VALUES('k','2020-01-01T10:00:00Z');
        INSERT INTO node_versions VALUES
            ('a',1,'active','[\"personal\"]','k','decision','Alpha'),
            ('b',1,'active','[\"professional\"]','k','knowledge','Bridge'),
            ('c',1,'active','[\"personal\"]','k','knowledge','Charlie');
        INSERT INTO edge_versions VALUES ('x',1,'active','a','b','contradicts','k'),('y',1,'active','c','b','mentions','k');").unwrap();
        let get = |kind: &str, scope: Option<&str>| {
            discover(
                &db,
                &DiscoveryQuery {
                    kind: kind.into(),
                    links: true,
                    scope: scope.map(String::from),
                    from: Some("a".into()),
                    to: Some("c".into()),
                    cursor: None,
                    category: None,
                    month: None,
                    before: Some("2019-12-31".into()),
                },
            )
            .unwrap()
        };
        let groups = get("library", Some("personal"));
        assert_eq!(groups["groups"].as_array().unwrap().len(), 2);
        assert_eq!(groups["groups"][0]["month"], "2020-01");
        assert_eq!(
            get("connections", None)["edges"].as_array().unwrap().len(),
            2
        );
        assert_eq!(get("connections", Some("personal"))["edges"], json!([]));
        let route = get("path", None);
        assert_eq!(route["path"], json!(["a", "b", "c"]));
        assert_eq!(route["edges"][1]["src"], "c");
        assert_eq!(get("path", Some("personal"))["path"], json!([]));
        assert_eq!(get("decisions", None)["nodes"][0]["id"], "a");
        assert_eq!(get("conflicts", None)["edges"][0]["id"], "x");
        assert_eq!(get("conflicts", Some("personal"))["edges"], json!([]));
        assert_eq!(get("revisit", None)["nodes"][0]["id"], "b");
        assert_eq!(get("timeline", None)["nodes"], json!([]));
        db.execute_batch("INSERT INTO forgotten_targets VALUES('b')")
            .unwrap();
        assert_eq!(get("revisit", None)["nodes"], json!([]));
        assert_eq!(get("path", None)["path"], json!([]));
        assert_eq!(get("conflicts", None)["edges"], json!([]));
        assert_eq!(get("recent", None)["nodes"].as_array().unwrap().len(), 2);
        db.execute_batch(
            "WITH RECURSIVE i(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM i WHERE n<60)
             INSERT INTO node_versions SELECT 'item'||n,1,'active','[]','k','knowledge','Item' FROM i"
        ).unwrap();
        db.execute_batch(
            "INSERT INTO node_versions VALUES('file',1,'active','[]','k','media','file.png')",
        )
        .unwrap();
        assert_eq!(get("notes", None)["nodes"][0]["id"], "item60");
        assert_eq!(get("connections", None)["nodes"], json!([]));
        let group: DiscoveryQuery = serde_json::from_value(
            json!({"kind":"library","category":"knowledge","month":"2020-01","scope":"personal"}),
        )
        .unwrap();
        assert_eq!(discover(&db, &group).unwrap()["nodes"][0]["id"], "c");
        // Shared media stays visible through any surviving reference.
        let media_count = || {
            get("library", None)["groups"].as_array().unwrap().iter()
                .find(|g| g["type"] == "media").map_or(0, |g| g["count"].as_i64().unwrap())
        };
        assert_eq!(media_count(), 1);
        db.execute_batch("INSERT INTO captured_media VALUES('file','blob'),(NULL,'pending');
            INSERT INTO captured_media_refs VALUES('missing','blob'),('old','blob'),('live','blob');
            INSERT INTO episodes VALUES('old','1','src'),('live','2','src');
            INSERT INTO forgotten_sources VALUES('src','1')").unwrap();
        assert_eq!(media_count(), 1);
        db.execute_batch("INSERT INTO forgotten_sources VALUES('src','2')").unwrap();
        assert_eq!(media_count(), 0);
        assert_eq!(get("recent", None)["nodes"][0]["id"], "item60");
        db.execute_batch("DELETE FROM forgotten_sources").unwrap();
        assert_eq!(media_count(), 1);
        let first = get("recent", None);
        assert_eq!(first["nodes"].as_array().unwrap().len(), PAGE);
        let q: DiscoveryQuery = serde_json::from_value(json!({
            "kind":"recent", "cursor":first["next"]
        }))
        .unwrap();
        let second = discover(&db, &q).unwrap();
        assert_eq!(second["nodes"].as_array().unwrap().len(), 3);
        assert!(second["next"].is_null());
        assert_eq!(second["nodes"][1]["id"], "c");
        assert_eq!(second["nodes"][2]["id"], "a");
    }
}
