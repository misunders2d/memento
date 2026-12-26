//! Literal name context; partial-name relevance never establishes identity.
mod connections;
mod first_name;
mod ranks;
use crate::records::{self, merge, one, rows};
use memento_ann::eligibility::{ACTIVE_CANDIDATE, legacy_only, visible_sql};
use memento_core::{Error, Result};
use memento_domain::unicode::{has_name_token, name_contained as contained, name_tokens as tokens};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use crate::recall_timings::{Stage, note};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Instant;
/// Existing tokenizer, shared by full-name anchors and grounded one-hop subject admission.
pub fn contains_name(name: &str, text: &str) -> bool {
    contained(name, &tokens(text))
}
/// Merge targets with an alias matching this request, read lazily once per cut.
pub type ConnectionAliases = HashSet<String>;
pub fn connection_name_matches(
    db: &Connection,
    item: &Value,
    query: &str,
    automatic: bool,
    aliases: &mut Option<ConnectionAliases>,
) -> Result<bool> {
    let at = Instant::now();
    let matched = connection_name_matches_inner(db, item, query, automatic, aliases);
    note(Stage::ConnectionCheck, at);
    matched
}
fn connection_name_matches_inner(
    db: &Connection,
    item: &Value,
    query: &str,
    automatic: bool,
    aliases: &mut Option<ConnectionAliases>,
) -> Result<bool> {
    // Debate 2 item 4a (automatic recall only; explicit keeps main's tokens, review B F4): a
    // possessive "'s" is not a word of its own, so "what's my son's" shares no token with
    // "Mira's husband"; a standalone one-letter word still counts.
    let request: HashSet<_> = tokens(&possessive_free(query, automatic)).into_iter().collect();
    if request.is_empty() {
        return Ok(false);
    }
    let overlaps = |name: &str| {
        tokens(&possessive_free(name_head(name), automatic))
            .iter()
            .any(|token| request.contains(token))
    };
    if overlaps(
        item["name"]
            .as_str()
            .unwrap_or(item["text"].as_str().unwrap_or("")),
    ) {
        return Ok(true);
    }
    if aliases.is_none() {
        // Use the same token check before resolving the reviewed merge lineage. FTS token
        // boundaries differ from name tokens, so a MATCH filter could drop valid aliases.
        // Use the in-memory name index's exact-token alias postings when ready to avoid a
        // full alias_fts table scan on every cut; fall back to full scan while building/busy.
        let at = Instant::now();
        let read = (|| -> Result<ConnectionAliases> {
            let mut sources = Vec::new();
            let until = Instant::now() + std::time::Duration::from_millis(250);
            match crate::name_index::alias_candidates(db, &request, until)? {
                Some(rowids) if rowids.is_empty() => return Ok(ConnectionAliases::new()),
                Some(rowids) => {
                    let ids_json = json!(rowids).to_string();
                    let mut spellings = db.prepare_cached(
                        "SELECT id,text FROM alias_fts WHERE rowid IN (SELECT value FROM json_each(?1))",
                    )?;
                    let mut spellings = spellings.query([ids_json])?;
                    while let Some(row) = spellings.next()? {
                        if overlaps(row.get_ref(1)?.as_str().map_err(rusqlite::Error::from)?) {
                            sources.push(row.get::<_, String>(0)?);
                        }
                    }
                }
                None => {
                    let mut spellings = db.prepare_cached("SELECT id,text FROM alias_fts")?;
                    let mut spellings = spellings.query([])?;
                    while let Some(row) = spellings.next()? {
                        if overlaps(row.get_ref(1)?.as_str().map_err(rusqlite::Error::from)?) {
                            sources.push(row.get::<_, String>(0)?);
                        }
                    }
                }
            }
            if sources.is_empty() {
                return Ok(ConnectionAliases::new());
            }
            let sources = json!(sources).to_string();
            let mut lineage = db.prepare_cached(
                "WITH RECURSIVE canonical(target,depth) AS (
                    SELECT target,0 FROM entity_merges
                    WHERE source IN (SELECT value FROM json_each(?1))
                    UNION ALL
                    SELECT m.superseded_by,c.depth+1 FROM canonical c
                    JOIN node_versions m ON m.id=c.target AND m.state IN ('merged','refined')
                    AND m.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=c.target)
                    WHERE m.superseded_by IS NOT NULL AND c.depth<64
                ) SELECT target FROM canonical",
            )?;
            let mut targets = ConnectionAliases::new();
            for target in lineage.query_map([sources], |row| row.get::<_, String>(0))? {
                targets.insert(target?);
            }
            Ok(targets)
        })();
        note(Stage::ConnectionAlias, at);
        *aliases = Some(read?);
    }
    Ok(aliases
        .as_ref()
        .unwrap()
        .contains(item["id"].as_str().unwrap()))
}
/// Item 4a's possessive rule applies to automatic recall only; explicit text is unchanged.
fn possessive_free(text: &str, automatic: bool) -> String {
    if automatic { without_possessive(text) } else { text.to_owned() }
}
/// Drops a possessive "'s" / "’s" ending a word (it would tokenize as a lone "s").
fn without_possessive(text: &str) -> String {
    let chars = text.chars().collect::<Vec<_>>();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        let possessive = matches!(chars[i], '\'' | '\u{2019}')
            && i > 0
            && chars[i - 1].is_alphanumeric()
            && matches!(chars.get(i + 1), Some('s' | 'S'))
            && chars.get(i + 2).is_none_or(|c| !c.is_alphanumeric() && *c != '_');
        if possessive {
            i += 2;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}
fn identity(text: &str) -> String {
    text.to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}
/// Main's exact-name anchors (the lookup before J2), unchanged.
#[cfg(test)]
pub fn anchors(
    db: &Connection,
    query: &str,
    limit: usize,
    scope: Option<&str>,
) -> Result<Vec<Value>> {
    Ok(legacy(db, query, limit, scope, false)?.anchors)
}
/// Main's exact-name selection, kept exactly (recheck-B #1): the first 64 distinct request
/// tokens, each source's bm25 top 64, the same ordering, budget and rendering. Whole-prompt
/// names never change it; they are offered afterwards by [`fill`], into what it left.
/// `found` is every row that lookup matched; `gate` is how many anchors main rendered, the
/// count its archive admission decision uses. With `defer_parked` (automatic, J11) a parked
/// anchor never takes the anchor budget or the gate count: at most one is held back as the
/// fallback.
#[derive(Default)]
pub struct Legacy {
    pub anchors: Vec<Value>,
    pub parked: Option<Value>,
    pub gate: usize,
    pub found: BTreeMap<String, Value>,
    /// Automatic only (debate 2 item 4b): exact anchors whose one-token name is a common word
    /// in this store, held back so they take a context only after the facts, their recorded
    /// connections and partial names (in anchor order).
    pub common: Vec<Value>,
    /// Reused by partial lookup on the same read snapshot, including any unresolved bounds.
    pub(crate) population: NamePopulation,
}
/// Debate 2 item 4b: a one-token entity name that is a common word here, by the partial
/// lookup's rarity rule (more than max(16, active/100) eligible nodes carry the token).
/// Narrowed by review B F3 so a genuine name keeps main's exact priority:
/// - a person is never held back (homographic personal names: "May", "Will", "Rose");
/// - nor an entity whose reviewed alias the request also names ("May Studio" for "May");
/// - only incidental uses count: rows other than the entity and not linked to it by an
///   active recorded connection, carrying the exact spelling (unicode61 folds "Rosé" and
///   "Rose" together; `name_tokens` does not), so a df of at most 16 on that probe keeps the
///   name's exact priority at any population.
/// The population threshold is the partial lookup's, on the same snapshot and scope.
/// Unrelated growth only raises it, so it can only return a name to main's order.
#[derive(Default)]
pub(crate) struct NamePopulation {
    reads: ranks::Reads,
    /// The exact threshold max(16, eligible/100), once known on this read snapshot.
    threshold: Option<i64>,
    /// What this snapshot has learned about the eligible count without the full exception read.
    bounds: Option<PopulationBounds>,
    /// Exception queries this population ran (tests check which decisions skipped them).
    exact_reads: u32,
}
/// eligible = counted - hidden, with hidden_min <= hidden <= hidden_max.
#[derive(Clone, Copy)]
struct PopulationBounds {
    counted: i64,
    hidden_min: i64,
    hidden_max: i64,
}
impl PopulationBounds {
    const FLOOR: i64 = 16;
    fn low(&self) -> i64 {
        Self::FLOOR.max(self.counted.saturating_sub(self.hidden_max) / 100)
    }
    fn high(&self) -> i64 {
        Self::FLOOR.max((self.counted - self.hidden_min) / 100)
    }
}

impl NamePopulation {
    // Rarity is exactly df <= 16, or eligible >= 100 * df; that is df <= max(16, eligible/100).
    // The threshold lies in [low, high] from the counter and a key-only bound on the exception
    // tables, so a df outside (low, high] is decided without the exception query. Inside, the
    // exception read stops as soon as it has seen enough hidden nodes to make the token common.
    fn is_rare(
        &mut self,
        db: &Connection,
        scope: Option<&str>,
        mut df: impl FnMut(i64) -> Result<i64>,
        stage: Option<Stage>,
    ) -> Result<bool> {
        const FLOOR: i64 = PopulationBounds::FLOOR;
        if df(FLOOR + 1)? <= FLOOR {
            return Ok(true);
        }
        if let Some(threshold) = self.threshold {
            return Ok(threshold > FLOOR && df(threshold + 1)? <= threshold);
        }
        let bounds = match self.bounds {
            Some(bounds) => bounds,
            None => {
                let at = Instant::now();
                let bounds = population_bounds(db, scope);
                if let Some(stage) = stage {
                    note(stage, at);
                }
                let bounds = bounds?;
                self.bounds = Some(bounds);
                bounds
            }
        };
        if bounds.low() == bounds.high() {
            self.threshold = Some(bounds.high());
            return Ok(bounds.high() > FLOOR && df(bounds.high() + 1)? <= bounds.high());
        }
        let frequency = df(bounds.high() + 1)?;
        if frequency > bounds.high() {
            return Ok(false);
        }
        if frequency <= bounds.low() {
            return Ok(true);
        }
        // low < df <= high: rare exactly when hidden <= counted - 100 * df (the slack). The first
        // read stops early; a second one on this snapshot counts everything, so a run of tokens
        // costs at most two exception reads.
        let slack = bounds.counted - 100 * frequency;
        let limit = if self.exact_reads == 0 { slack + 1 } else { -1 };
        let at = Instant::now();
        self.exact_reads += 1;
        let hidden = hidden_population(db, scope, limit);
        if let Some(stage) = stage {
            note(stage, at);
        }
        let hidden = hidden?;
        if limit < 0 || hidden <= slack {
            // The read finished below its limit: this is the exact hidden count.
            let threshold = FLOOR.max((bounds.counted - hidden) / 100);
            self.threshold = Some(threshold);
            return Ok(frequency <= threshold);
        }
        self.bounds = Some(PopulationBounds { hidden_min: hidden, ..bounds });
        Ok(false)
    }
}
/// The latest-active counter for `scope` (MEL-740, `recall_population.sql`); 0 when no node
/// has carried this scope value while latest and active. A missing counter is an error.
fn counted_population(db: &Connection, scope: Option<&str>) -> Result<i64> {
    let counted: Option<i64> = db
        .query_row(
            "SELECT active FROM recall_population_v1 WHERE kind=?1 AND scope=?2",
            params![i64::from(scope.is_some()), scope.unwrap_or("")],
            |r| r.get(0),
        )
        .optional()?;
    match (counted, scope) {
        (Some(counted), _) => Ok(counted),
        (None, Some(_)) => Ok(0),
        (None, None) => Err(Error::Unavailable("Recall population counter is missing")),
    }
}
/// Upper bound on rows that can hide a counted node, read from the rowid ends of
/// `forgotten_targets` and `captured_media` (rowids are distinct integers, so
/// max - min + 1 is at least the row count). Four b-tree edge reads; no row is visited.
const EXCEPTION_BOUND_SQL: &str = "SELECT coalesce((SELECT max(rowid) FROM forgotten_targets)-(SELECT min(rowid) FROM forgotten_targets)+1,0), \
     coalesce((SELECT max(rowid) FROM captured_media)-(SELECT min(rowid) FROM captured_media)+1,0)";
fn population_bounds(db: &Connection, scope: Option<&str>) -> Result<PopulationBounds> {
    let counted = counted_population(db, scope)?;
    if counted < 100 * (PopulationBounds::FLOOR + 1) {
        // eligible <= counted < 1,700: the threshold is exactly the floor; no exception read.
        return Ok(PopulationBounds { counted, hidden_min: 0, hidden_max: 0 });
    }
    let (forgotten, media): (i64, i64) = db.query_row(EXCEPTION_BOUND_SQL, [], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let mut hidden_max = forgotten.saturating_add(media).min(counted);
    // Each forgotten target can hide its own node and at most one shared
    // capture (media_files.node_id and captured_media.sha256 are unique).
    // Every other hidden capture either lacks an existing episode or has a
    // reference on the forgotten-source list. Count these references by key.
    // Standalone comparison connections have no store hint.
    if media > 0 {
        if let Ok(missing) = db.query_row("SELECT media_exception_bound()", [], |r| r.get::<_, i64>(0)) {
            let base = forgotten.saturating_mul(2).saturating_add(missing);
            if base < hidden_max {
                let lost: i64 = db.query_row(
                    "SELECT count(*) FROM forgotten_sources f CROSS JOIN episodes e \
                     ON e.source=f.source AND e.event_id=f.event_id CROSS JOIN captured_media_refs r \
                     ON r.episode_id=e.id",
                    [],
                    |r| r.get(0),
                )?;
                hidden_max = hidden_max.min(base.saturating_add(lost));
                // A small set of tombstones often hides no current node.
                // Only probe their keys when proving this could avoid a full
                // media scan at a name-frequency boundary.
                if missing == 0 && lost == 0 && (1..=128).contains(&forgotten)
                    && hidden_max > counted % 100
                {
                    let unaffected: bool = db.query_row(
                        "SELECT NOT EXISTS(SELECT 1 FROM forgotten_targets f CROSS JOIN node_versions n \
                         ON n.id=f.target WHERE n.state IS 'active' AND n.version=(SELECT max(x.version) \
                         FROM node_versions x WHERE x.id=n.id)) AND NOT EXISTS(SELECT 1 FROM \
                         forgotten_targets f CROSS JOIN media_files m ON m.node_id=f.target \
                         CROSS JOIN captured_media cm ON cm.sha256=m.sha256 WHERE cm.node_id IS NOT NULL)",
                        [],
                        |r| r.get(0),
                    )?;
                    if unaffected {
                        hidden_max = 0;
                    }
                }
            }
        }
    }
    Ok(PopulationBounds { counted, hidden_min: 0, hidden_max })
}
/// The exact eligible node population on this read snapshot (MEL-740): nodes whose latest
/// version is active, in `scope` if given, visible (captured media) and not forgotten.
/// The counter gives the latest active nodes; the forgotten and media-hidden ones among them
/// are subtracted (see `hidden_population`). Never reads node_versions beyond those keys.
/// Recall decides rarity from bounds instead (`NamePopulation`); tests check this exact count.
#[cfg(test)]
pub(crate) fn eligible_population(db: &Connection, scope: Option<&str>) -> Result<i64> {
    let counted = counted_population(db, scope)?;
    if counted == 0 {
        return Ok(0);
    }
    Ok(counted - hidden_population(db, scope, -1)?)
}
/// min(hidden, limit) (no limit when negative): latest active nodes in `scope` that are
/// forgotten or media-hidden. It visits every `forgotten_targets` row and every distinct
/// captured media node until `limit` hidden nodes are found, reading node_versions by key only;
/// its work grows with those two tables, never with the node population.
fn hidden_population(db: &Connection, scope: Option<&str>, limit: i64) -> Result<i64> {
    Ok(db.query_row(&hidden_population_sql(), params![scope, limit], |r| r.get(0))?)
}
/// Forgotten nodes, then media-hidden nodes that are not forgotten: two disjoint streams, so
/// the count needs no de-duplication table and stops at `?2`. CROSS JOIN keeps the exception
/// tables outermost. Scope matching is the counter's own: text that is not JSON carries no
/// scope value (and never fails the read).
fn hidden_population_sql() -> String {
    let latest_in_scope = "n.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=n.id) AND n.state IS 'active' \
        AND (?1 IS NULL OR EXISTS(SELECT 1 FROM json_each(CASE WHEN json_valid(n.scope, 2) THEN n.scope ELSE '[]' END) WHERE value=?1))";
    // Resolve the two tombstone sets once. Check episode existence by its
    // covering ID index, never by reading every referenced episode body.
    // A single live capture makes the node visible, even across shared blobs.
    // Both NOT IN subqueries select NOT NULL keys.
    format!(
        "SELECT count(*) FROM (
           SELECT 1 FROM forgotten_targets f CROSS JOIN node_versions n
           WHERE n.id=f.target AND {latest_in_scope}
           UNION ALL
           SELECT 1 FROM (
             {hidden_media}
           ) c CROSS JOIN node_versions n WHERE n.id=c.id AND {latest_in_scope}
           AND NOT EXISTS(SELECT 1 FROM forgotten_targets f WHERE f.target=n.id)
           LIMIT ?2)",
        hidden_media = memento_ann::eligibility::HIDDEN_MEDIA_SQL,
    )
}

#[cfg(test)]
#[test]
fn name_rarity_keeps_the_exact_scoped_boundary_without_counting_every_match() {
    let dir = tempfile::tempdir().unwrap();
    let store = memento_core::Store::open(dir.path().join("data")).unwrap();
    store
        .write(|tx| {
            tx.sql().execute_batch(
                "INSERT INTO graph_commits VALUES('c0','c0','{}','{}','owner','Rarity fixture','2026-01-01T00:00:00Z');
                 WITH RECURSIVE fixtures(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM fixtures WHERE n < 4000)
                 INSERT INTO node_versions SELECT 'n'||n,1,'c0','knowledge','Rarity fixture node','active',NULL,NULL,NULL,0,
                     CASE WHEN n <= 2000 THEN '[\"owner\"]' ELSE '[\"other\"]' END FROM fixtures;",
            )?;
            Ok(())
        })
        .unwrap();
    store
        .read(|tx| {
            let db = tx.sql();
            let mut population = NamePopulation::default();
            let mut rare = |frequency: i64| {
                population.is_rare(db, Some("owner"), |limit| Ok(frequency.min(limit)), None).unwrap()
            };
            assert!(rare(16));
            assert!(!rare(41));
            assert!(rare(20));
            assert!(rare(19));
            assert!(!rare(21));
            assert!(rare(20));
            assert_eq!(population.threshold, Some(20));
            Ok(())
        })
        .unwrap();
}

#[cfg(test)]
#[test]
fn eligible_population_matches_the_full_predicate_through_visibility_changes() {
    let dir = tempfile::tempdir().unwrap();
    let store = memento_core::Store::open(dir.path().join("data")).unwrap();
    let episode = |event: &str| {
        store
            .capture(
                serde_json::from_value(json!({
                    "source":"synthetic","event_id":event,"conversation_id":"population",
                    "kind":"user","text":"Population fixture source","metadata":{}
                }))
                .unwrap(),
            )
            .unwrap()
            .id
    };
    let (live, gone) = (episode("live"), episode("gone"));
    let old = |db: &Connection, scope: Option<&str>| -> i64 {
        let active = format!(
            "n.state='active' AND n.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=n.id) AND {} AND NOT EXISTS(SELECT 1 FROM forgotten_targets f WHERE f.target=n.id) AND (?2 IS NULL OR EXISTS(SELECT 1 FROM json_each(n.scope) WHERE value=?2))",
            visible_sql("n.id")
        );
        db.query_row(
            &format!("SELECT count(*) FROM node_versions n WHERE n.state IS 'active' AND {active}"),
            params![Option::<i64>::None, scope],
            |r| r.get(0),
        )
        .unwrap()
    };
    let check = |label: &str| {
        store
            .read(|tx| {
                for scope in [None, Some("personal"), Some("professional"), Some("absent")] {
                    assert_eq!(eligible_population(tx.sql(), scope).unwrap(), old(tx.sql(), scope), "{label} {scope:?}");
                }
                Ok(())
            })
            .unwrap();
    };
    let write = |sql: &str, values: &[&dyn rusqlite::ToSql]| {
        store.write(|tx| Ok(tx.sql().execute(sql, values)?)).unwrap();
    };
    write("INSERT INTO graph_commits VALUES('c0','c0','{}','{}','owner','Population fixture','2026-01-01T00:00:00Z')", &[]);
    for (id, scope) in [("plain", "[\"personal\"]"), ("forgot", "[\"personal\"]"), ("shown", "[\"professional\"]"),
        ("bare", "[\"personal\",\"professional\"]"), ("source", "[\"personal\"]"), ("shared", "[\"professional\"]"),
        ("owner", "[\"professional\"]"), ("retired", "[\"personal\"]")] {
        write("INSERT INTO node_versions VALUES(?1,1,'c0','media',?1,'active',NULL,NULL,NULL,0,?2)", &[&id, &scope]);
    }
    check("plain nodes");
    write("INSERT INTO forgotten_targets VALUES('forgot','c0','node')", &[]);
    check("forgotten target");
    // `shown` has a live reference; `bare` has none; `source` is referenced only from a forgotten source.
    for (sha, node) in [("s-shown", "shown"), ("s-bare", "bare"), ("s-source", "source"), ("s-shared", "shared")] {
        write("INSERT INTO captured_media VALUES(?1,'image','x.png','indexed',NULL,?2,NULL)", &[&sha, &node]);
    }
    write("INSERT INTO captured_media_refs VALUES('s-shown',?1,0,1,'x')", &[&live]);
    write("INSERT INTO captured_media_refs VALUES('s-source',?1,0,1,'x')", &[&gone]);
    write("INSERT INTO captured_media_refs VALUES('s-shared',?1,0,1,'x')", &[&live]);
    check("captured media");
    write("INSERT INTO forgotten_sources SELECT source,event_id,'source','c0' FROM episodes WHERE id=?1", &[&gone]);
    check("forgotten source episode");
    // A forgotten media node holding the same blob tombstones every capture of it.
    write("INSERT INTO media_files VALUES('owner','s-shared','x.png','image','c0')", &[]);
    write("INSERT INTO forgotten_targets VALUES('owner','c0','node')", &[]);
    check("shared blob tombstone");
    write("INSERT INTO captured_media_refs VALUES('s-bare','missing-episode',0,1,'x')", &[]);
    check("dangling reference cannot show a capture");
    write("INSERT INTO captured_media VALUES('s-other','image','x.png','indexed',NULL,'shared',NULL)", &[]);
    write("INSERT INTO captured_media_refs VALUES('s-other',?1,0,1,'x')", &[&live]);
    check("a second visible capture of a hidden node");
    write("INSERT INTO captured_media_refs VALUES('s-bare',?1,0,1,'x')", &[&live]);
    check("new live reference");
    write("INSERT INTO node_versions VALUES('retired',2,'c0','media','retired','retired',NULL,NULL,NULL,0,'[\"personal\"]')", &[]);
    write("INSERT INTO node_versions VALUES('shown',2,'c0','media','shown','active',NULL,NULL,NULL,0,'[\"personal\"]')", &[]);
    check("retired latest and scope change");
    // The hidden-node read reaches node_versions only by key.
    store
        .read(|tx| {
            let mut q = tx.sql().prepare(&format!("EXPLAIN QUERY PLAN {}", hidden_population_sql()))?;
            let plan = q.query_map(params![Some("personal"), -1], |r| r.get::<_, String>(3))?.collect::<rusqlite::Result<Vec<_>>>()?;
            assert!(plan.iter().all(|step| !(step.starts_with("SCAN n") || step.starts_with("SCAN x") || step.contains("SCAN node_versions"))), "{plan:#?}");
            assert!(plan.iter().any(|step| step.contains("SEARCH e USING COVERING INDEX") && step.contains("(id=?)")), "{plan:#?}");
            assert!(plan.iter().any(|step| step.contains("SEARCH n USING COVERING INDEX node_versions_recall_population_v2 (state=? AND id=?")), "{plan:#?}");
            Ok(())
        })
        .unwrap();
}

// MEL-740 counter correction fixtures: synthetic text only.
#[cfg(test)]
fn population_store(nodes: &[(&str, i64)]) -> (tempfile::TempDir, std::sync::Arc<memento_core::Store>, String) {
    let dir = tempfile::tempdir().unwrap();
    let store = memento_core::Store::open(dir.path().join("data")).unwrap();
    let live = store
        .capture(
            serde_json::from_value(json!({
                "source":"synthetic","event_id":"live","conversation_id":"population",
                "kind":"user","text":"Population fixture source","metadata":{}
            }))
            .unwrap(),
        )
        .unwrap()
        .id;
    store
        .write(|tx| {
            let db = tx.sql();
            db.execute("INSERT INTO graph_commits VALUES('c0','c0','{}','{}','owner','Population fixture','2026-01-01T00:00:00Z')", [])?;
            for (scope, count) in nodes {
                db.execute(
                    "WITH RECURSIVE k(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM k WHERE n < ?2)
                     INSERT INTO node_versions SELECT ?1||'-'||n,1,'c0','knowledge','Population fixture node','active',NULL,NULL,NULL,0,?1 FROM k",
                    params![scope, count],
                )?;
            }
            Ok(())
        })
        .unwrap();
    (dir, store, live)
}
#[cfg(test)]
#[test]
fn a_memory_changed_thousands_of_times_costs_a_name_no_more_than_one_changed_once() {
    use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};
    let work = |versions: i64| {
        let (_dir, store, _) = population_store(&[]);
        store
            .write(|tx| {
                let db = tx.sql();
                // An old name leads to a merged entry, that one to the current entry.
                for (id, text, last, next) in
                    [("mid", "Quillmark Works", "merged", Some("end")), ("end", "Quillmark Press", "active", None)]
                {
                    db.execute(
                        "WITH RECURSIVE k(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM k WHERE n<?1)
                         INSERT INTO node_versions SELECT ?2,n,'c0','organization',?3,iif(n=?1,?4,'active'),NULL,NULL,
                         iif(n=?1,?5,NULL),0,'[]' FROM k",
                        params![versions, id, text, last, next],
                    )?;
                }
                db.execute_batch(
                    "INSERT INTO node_versions VALUES('other',1,'c0','organization','Other','active',NULL,NULL,NULL,0,'[]');
                     INSERT INTO entity_merges VALUES('old','mid','c0');
                     INSERT INTO alias_fts VALUES('old','Quillmark Yard');
                     INSERT INTO edge_versions VALUES('edge',1,'c0','other','uses','end','active');",
                )?;
                Ok(())
            })
            .unwrap();
        store
            .read(|tx| {
                let db = tx.sql();
                let steps = Arc::new(AtomicUsize::new(0));
                let count = steps.clone();
                db.progress_handler(1, Some(move || {
                    count.fetch_add(1, Ordering::Relaxed);
                    false
                }));
                let until = Instant::now() + std::time::Duration::from_secs(20);
                let named = exact(db, &tokens("quillmark yard"), None, &mut BTreeMap::new(), &mut false, until, &ranks::Reads::default())?;
                let names = steps.swap(0, Ordering::Relaxed);
                let part = partials(db, "about yard", &[1.0; 768], None, -1.0, &mut NamePopulation::default(), false)?;
                let half_known = steps.swap(0, Ordering::Relaxed);
                let near = records::related(db, "other", 1, None)?;
                let related = steps.swap(0, Ordering::Relaxed);
                db.progress_handler(0, None::<fn() -> bool>);
                assert_eq!(named.keys().collect::<Vec<_>>(), ["end"]);
                assert_eq!(near[0]["id"], "end");
                drop(part);
                Ok([names, half_known, related])
            })
            .unwrap()
    };
    let (once, often) = (work(1), work(3000));
    for (once, often) in once.into_iter().zip(often) {
        assert!(often < once + 500, "{once} steps for one version, {often} for 3000");
    }
}
#[cfg(test)]
#[test]
fn normal_media_ingestion_preserves_the_zero_exception_bound_until_a_reference_is_lost() {
    let (_dir, store, live) = population_store(&[("[]", 2000)]);
    store.write(|tx| {
        tx.sql().execute_batch(
            "INSERT INTO forgotten_targets VALUES('already-retired','c0','node');
             INSERT INTO captured_media SELECT id,'image','f','waiting',NULL,NULL,NULL \
             FROM node_versions WHERE rowid<=200;"
        )?;
        tx.sql().execute("INSERT INTO captured_media_refs SELECT sha256,?1,0,1,'x' FROM captured_media", [&live])?;
        tx.sql().execute_batch("UPDATE captured_media SET node_id=sha256,state='indexed'")?;
        Ok(())
    }).unwrap();
    let bound = || store.read(|tx| {
        let b = population_bounds(tx.sql(), None)?;
        let actual = b.counted - full_population(tx.sql(), None);
        assert!(actual <= b.hidden_max, "{actual} > {}", b.hidden_max);
        Ok((actual, b.hidden_max))
    }).unwrap();
    assert_eq!(bound(), (0, 0));
    store.write(|tx| {
        tx.sql().execute_batch(
            "INSERT OR REPLACE INTO captured_media_refs(rowid,sha256,episode_id,start,end,quote) \
             VALUES (1,'other','missing',0,1,'x');
             INSERT INTO captured_media VALUES('pending','image','f','waiting',NULL,NULL,NULL);
             UPDATE captured_media SET node_id='[]-201' WHERE sha256='pending';"
        )?;
        Ok(())
    }).unwrap();
    assert_eq!(bound().0, 2);
}

#[cfg(test)]
#[test]
fn population_bound_survives_reopen_forgetting_and_lost_references() {
    let (dir, store, live) = population_store(&[("[]", 3000)]);
    store.write(|tx| {
        tx.sql().execute_batch(
            "INSERT INTO captured_media SELECT id,'image','f','indexed',NULL,id,NULL \
             FROM node_versions WHERE rowid<=500;"
        )?;
        tx.sql().execute("INSERT INTO captured_media_refs SELECT sha256,?1,0,1,'x' FROM captured_media", [&live])?;
        Ok(())
    }).unwrap();
    drop(store);
    let store = memento_core::Store::open(dir.path().join("data")).unwrap();
    let check = || store.read(|tx| {
        let b = population_bounds(tx.sql(), None)?;
        let actual = b.counted - full_population(tx.sql(), None);
        assert!(actual <= b.hidden_max, "{actual} > {}", b.hidden_max);
        Ok((actual, b.hidden_max))
    }).unwrap();
    assert_eq!(check(), (0, 0));
    store.write(|tx| {
        tx.sql().execute_batch(
            "DELETE FROM captured_media_refs WHERE rowid=1;
             UPDATE captured_media_refs SET episode_id='absent' WHERE rowid=2;
             INSERT INTO captured_media VALUES('new','image','f','indexed',NULL,'[]-501',NULL);
             INSERT INTO media_files VALUES('owner','[]-3','f','image','c0');
             INSERT INTO forgotten_targets VALUES('owner','c0','node');"
        )?;
        Ok(())
    }).unwrap();
    assert_eq!(check().0, 4);
    store.write(|tx| {
        tx.sql().execute("INSERT INTO forgotten_sources SELECT source,event_id,'t','c0' FROM episodes WHERE id=?1", [&live])?;
        Ok(())
    }).unwrap();
    assert_eq!(check().0, 501);
}

// The full predicate the counter replaces, with the counter's scope matching (text that is
// not JSON carries no scope value instead of failing the read).
#[cfg(test)]
fn full_population(db: &Connection, scope: Option<&str>) -> i64 {
    db.query_row(
        &format!(
            "SELECT count(*) FROM node_versions n WHERE n.state='active' AND n.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=n.id) AND {} AND NOT EXISTS(SELECT 1 FROM forgotten_targets f WHERE f.target=n.id) AND (?1 IS NULL OR EXISTS(SELECT 1 FROM json_each(CASE WHEN json_valid(n.scope, 2) THEN n.scope ELSE '[]' END) WHERE value=?1))",
            visible_sql("n.id")
        ),
        params![scope],
        |r| r.get(0),
    )
    .unwrap()
}

#[cfg(test)]
#[test]
fn eligible_population_skips_malformed_scopes_on_forgotten_and_hidden_media_nodes() {
    let (_dir, store, _) = population_store(&[("[\"owner\"]", 3), ("not json", 2), ("{\"owner\"", 1)]);
    store
        .write(|tx| {
            // A forgotten node and a hidden media node (no live reference), both with scope
            // text that is not JSON; one more of each in the owner scope.
            tx.sql().execute_batch(
                "INSERT INTO forgotten_targets VALUES('not json-1','c0','node');
                 INSERT INTO captured_media VALUES('s-bad','image','x.png','indexed',NULL,'not json-2',NULL);
                 INSERT INTO captured_media VALUES('s-bad2','image','x.png','indexed',NULL,'{\"owner\"-1',NULL);
                 INSERT INTO forgotten_targets VALUES('[\"owner\"]-1','c0','node');
                 INSERT INTO captured_media VALUES('s-own','image','x.png','indexed',NULL,'[\"owner\"]-2',NULL);",
            )?;
            Ok(())
        })
        .unwrap();
    store
        .read(|tx| {
            let db = tx.sql();
            assert_eq!(eligible_population(db, Some("owner"))?, 1);
            assert_eq!(eligible_population(db, Some("owner"))?, full_population(db, Some("owner")));
            assert_eq!(eligible_population(db, None)?, 6 - 5);
            assert_eq!(eligible_population(db, None)?, full_population(db, None));
            assert_eq!(eligible_population(db, Some("absent"))?, 0);
            Ok(())
        })
        .unwrap();
}

#[cfg(test)]
#[test]
fn name_rarity_decides_from_bounds_and_reads_exceptions_only_inside_the_band() {
    let decide = |nodes: i64, sql: &str, frequency: i64| -> (bool, Option<i64>, u32) {
        let (_dir, store, live) = population_store(&[("[\"owner\"]", nodes), ("[\"other\"]", 50)]);
        store
            .write(|tx| {
                tx.sql().execute_batch(sql)?;
                tx.sql().execute("UPDATE captured_media_refs SET episode_id=?1", [&live])?;
                Ok(())
            })
            .unwrap();
        store
            .read(|tx| {
                let db = tx.sql();
                let mut population = NamePopulation::default();
                let rare = population.is_rare(db, Some("owner"), |cap| Ok(frequency.min(cap)), None)?;
                // The decision is the full predicate's: df <= max(16, eligible / 100).
                let exact = 16.max(full_population(db, Some("owner")) / 100);
                assert_eq!(rare, frequency <= 16 || (exact > 16 && frequency <= exact), "{nodes} {frequency}");
                Ok((rare, population.threshold, population.exact_reads))
            })
            .unwrap()
    };
    let one_hidden = "INSERT INTO forgotten_targets VALUES('[\"owner\"]-1','c0','node');";
    // Counter below 1,700: the threshold is exactly 16; no exception read of any kind.
    assert_eq!(decide(1699, one_hidden, 17), (false, Some(16), 0));
    // 1,700 counted, one forgotten: 1,699 eligible keeps the threshold at 16, not 17; the
    // exception read stops at the first hidden node (slack 0).
    assert_eq!(decide(1700, one_hidden, 17), (false, None, 1));
    // 2,000 counted, one hidden: bounds [19, 20]; 19 rare and 21 common without the exact
    // read; 20 is inside the band and one hidden node (1,999 eligible) makes it common.
    assert_eq!(decide(2000, one_hidden, 19), (true, None, 0));
    assert_eq!(decide(2000, one_hidden, 21), (false, None, 0));
    assert_eq!(decide(2000, one_hidden, 20), (false, None, 1));
    // Visible media widen the bound but never move the threshold.
    let visible = "WITH RECURSIVE k(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM k WHERE n < 150)
        INSERT INTO captured_media SELECT 'v'||n,'image','x.png','indexed',NULL,'[\"owner\"]-'||n,NULL FROM k;
        INSERT INTO captured_media_refs SELECT sha256,'pending',0,1,'x' FROM captured_media;";
    assert_eq!(decide(2000, visible, 20), (true, Some(20), 1));
    assert_eq!(decide(2000, visible, 18), (true, None, 0));
    // Nothing hidden: bounds meet, so the threshold is exact without any exception read.
    assert_eq!(decide(2000, "", 20), (true, Some(20), 0));
}

// One snapshot, descending dfs inside a wide band (hidden media behind many out-of-scope
// forgotten rows): at most two exception reads, then the cached exact threshold decides.
#[cfg(test)]
#[test]
fn name_rarity_reads_exceptions_at_most_twice_per_snapshot() {
    let (_dir, store, _) = population_store(&[("[\"owner\"]", 3000), ("[\"other\"]", 2000)]);
    store
        .write(|tx| {
            tx.sql().execute_batch(
                "INSERT INTO forgotten_targets SELECT id,'c0','node' FROM node_versions WHERE id LIKE '[\"other\"]-%';
                 WITH RECURSIVE k(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM k WHERE n < 250)
                 INSERT INTO captured_media SELECT 'h'||n,'image','x.png','indexed',NULL,'[\"owner\"]-'||n,NULL FROM k;",
            )?;
            Ok(())
        })
        .unwrap();
    store
        .read(|tx| {
            let db = tx.sql();
            // 3,000 counted, 250 hidden: threshold 27; bounds [16, 30].
            let mut population = NamePopulation::default();
            for frequency in (17..=31).rev() {
                let rare = population.is_rare(db, Some("owner"), |cap| Ok(frequency.min(cap)), None)?;
                assert_eq!(rare, frequency <= 27, "{frequency}");
            }
            assert_eq!(population.threshold, Some(27));
            assert_eq!(population.exact_reads, 2);
            Ok(())
        })
        .unwrap();
}

#[cfg(test)]
#[test]
fn recall_shares_exception_reads_between_exact_and_partial_names() {
    let (_dir, store, _) = population_store(&[(r#"["owner"]"#, 3000), (r#"["other"]"#, 300)]);
    let mut vector = [0.; 768];
    vector[0] = 1.;
    store
        .write(|tx| {
            let db = tx.sql();
            db.execute_batch(
                r#"INSERT INTO forgotten_targets
                       SELECT id,'c0','node' FROM node_versions WHERE scope='["other"]';
                   WITH RECURSIVE k(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM k WHERE n < 250)
                   INSERT INTO captured_media SELECT 'h'||n,'image','fixture.png','indexed',NULL,'["owner"]-'||n,NULL FROM k;
                   INSERT INTO node_versions VALUES
                       ('amber',1,'c0','organization','Amber','active',NULL,NULL,NULL,0,'["owner"]'),
                       ('opal',1,'c0','person','Opal Moss','active',NULL,NULL,NULL,0,'["owner"]');
                   WITH RECURSIVE k(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM k WHERE n < 29)
                   INSERT INTO node_versions
                       SELECT 'fact-'||n,1,'c0','knowledge',
                           CASE WHEN n <= 26 THEN 'amber opal notes' ELSE 'amber notes' END,
                           'active',NULL,NULL,NULL,0,'["owner"]' FROM k;
                   INSERT INTO vector_items VALUES(1,'opal','node',1);"#,
            )?;
            db.execute(
                "INSERT INTO vector_blobs VALUES(1,?1,1,0,'hot')",
                [memento_core::F32Blob::from_values(&vector)?.as_bytes()],
            )?;
            Ok(())
        })
        .unwrap();
    store
        .read(|tx| {
            let db = tx.sql();
            let mut names = legacy(db, "amber opal", 6, Some("owner"), true)?;
            assert_eq!(names.common[0]["id"], "amber");
            assert_eq!(names.population.exact_reads, 1);
            assert_eq!(names.population.threshold, None);
            let mut output = names.anchors;
            add_partials(
                db, "amber opal", &vector, Some("owner"), -1., &[], &mut output, 6,
                &mut names.population, true,
            )?;
            assert_eq!(names.population.exact_reads, 2);
            assert_eq!(names.population.threshold, Some(27));
            Ok(())
        })
        .unwrap();
}

// Exception-heavy synthetic fixture (MEL-740): EP_NODES owner nodes plus as many forgotten
// and as many hidden-media nodes in another scope, and visible media. Checks every decision
// against the full predicate and prints timings; EXPLAIN shows the bound query visits no row.
// `EP_NODES=100000 cargo test --release -p memento-server --lib exception_heavy -- --nocapture`
#[cfg(test)]
#[test]
fn exception_heavy_population_bounds_and_plans() {
    let nodes: i64 = std::env::var("EP_NODES").ok().and_then(|s| s.parse().ok()).unwrap_or(5000);
    let (_dir, store, live) = population_store(&[("[\"owner\"]", nodes), ("[\"other\"]", 2 * nodes), ("not json", nodes / 10)]);
    store
        .write(|tx| {
            let db = tx.sql();
            db.execute("INSERT INTO forgotten_targets SELECT id,'c0','node' FROM node_versions WHERE id LIKE '[\"other\"]-%' AND CAST(substr(id,11) AS INTEGER) <= ?1", [nodes])?;
            db.execute("INSERT INTO captured_media SELECT 'h'||id,'image','x.png','indexed',NULL,id,NULL FROM node_versions WHERE id LIKE '[\"other\"]-%' AND CAST(substr(id,11) AS INTEGER) > ?1", [nodes])?;
            db.execute("INSERT INTO captured_media SELECT 'v'||id,'image','x.png','indexed',NULL,id,NULL FROM node_versions WHERE id LIKE '[\"owner\"]-%' AND CAST(substr(id,11) AS INTEGER) <= ?1", [nodes / 2])?;
            db.execute("INSERT INTO captured_media_refs SELECT sha256,?1,0,1,'x' FROM captured_media WHERE sha256 LIKE 'v%'", [&live])?;
            db.execute("INSERT INTO forgotten_targets SELECT id,'c0','node' FROM node_versions WHERE id LIKE 'not json-%'", [])?;
            Ok(())
        })
        .unwrap();
    store
        .read(|tx| {
            let db = tx.sql();
            let plan = |sql: &str, values: &[&dyn rusqlite::ToSql]| -> rusqlite::Result<Vec<String>> {
                let mut q = db.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
                q.query_map(values, |r| r.get::<_, String>(3))?.collect()
            };
            let bound_plan = plan(EXCEPTION_BOUND_SQL, &[])?;
            assert!(bound_plan.iter().all(|step| step == "SCAN CONSTANT ROW" || !step.contains("SCAN")), "{bound_plan:#?}");
            assert_eq!(bound_plan.iter().filter(|step| step.starts_with("SEARCH ")).count(), 4, "{bound_plan:#?}");
            let hidden_plan = plan(&hidden_population_sql(), &[&"owner", &-1])?;
            assert!(hidden_plan.iter().all(|step| !(step.starts_with("SCAN n") || step.contains("SCAN node_versions") || step.contains("TEMP B-TREE"))), "{hidden_plan:#?}");
            for scope in [Some("owner"), Some("other"), None] {
                let at = Instant::now();
                let bounds = population_bounds(db, scope)?;
                let bounds_us = at.elapsed().as_micros();
                let at = Instant::now();
                let eligible = eligible_population(db, scope)?;
                let exact_us = at.elapsed().as_micros();
                let at = Instant::now();
                let full = full_population(db, scope);
                let full_us = at.elapsed().as_micros();
                assert_eq!(eligible, full, "{scope:?}");
                let exact = 16.max(eligible / 100);
                assert!(bounds.low() <= exact && exact <= bounds.high(), "{scope:?}");
                let (mut skipped, mut read, mut slowest) = (0, 0, 0);
                let (low, high) = (bounds.low(), bounds.high());
                let mut samples = vec![17, low, low + 1, exact, exact + 1, high, high + 1];
                samples.retain(|f| *f >= 17);
                samples.sort();
                samples.dedup();
                for frequency in samples {
                    let mut population = NamePopulation::default();
                    let at = Instant::now();
                    let rare = population.is_rare(db, scope, |cap| Ok(frequency.min(cap)), None)?;
                    slowest = slowest.max(at.elapsed().as_micros());
                    assert_eq!(rare, exact > 16 && frequency <= exact, "{scope:?} {frequency}");
                    if population.exact_reads == 0 { skipped += 1 } else { read += 1 }
                }
                println!("EP_POPULATION {}", json!({"nodes": nodes, "scope": scope, "eligible": eligible, "low": bounds.low(), "high": bounds.high(), "threshold": exact,
                    "bounds_us": bounds_us, "exact_us": exact_us, "full_scan_us": full_us, "df_decided_by_bounds": skipped, "df_needing_exact": read, "slowest_decision_us": slowest}));
            }
            println!("EP_PLAN bound={bound_plan:?}\nEP_PLAN hidden={hidden_plan:?}");
            Ok(())
        })
        .unwrap();
}

fn common_name(
    db: &Connection,
    item: &Value,
    scope: Option<&str>,
    population: &mut NamePopulation,
    aliases: Option<&Vec<String>>,
) -> Result<bool> {
    if item["type"] == "person" {
        return Ok(false);
    }
    let name = tokens(name_head(item["text"].as_str().unwrap_or("")));
    let [token] = name.as_slice() else { return Ok(false) };
    if aliases.is_some_and(|spellings| spellings.iter().any(|alias| tokens(alias) != name)) {
        return Ok(false);
    }
    let at = Instant::now();
    let id = item["id"].as_str().unwrap_or("");
    let common = common_word(db, id, token, scope, population);
    note(Stage::NamesCommon, at);
    common
}
// Verdicts of `common_word`, by database. One holds exactly as long as the rows it reads:
// each table is append-only (or, for captured media, only gains rows and links), so their ends
// identify the state. The early and the full request of one prompt share it.
type CommonMark = [i64; 8];
type CommonWords = (CommonMark, HashMap<(String, String, Option<String>), bool>);
static COMMON_WORDS: std::sync::LazyLock<std::sync::Mutex<HashMap<String, CommonWords>>> =
    std::sync::LazyLock::new(Default::default);
const COMMON_WORDS_MAX: usize = 4096;
fn common_mark(db: &Connection) -> Result<(String, CommonMark)> {
    let mut statement = db.prepare_cached(
        "SELECT (SELECT db_uuid FROM runtime_state WHERE singleton=1),\
         coalesce((SELECT max(rowid) FROM node_versions),0),coalesce((SELECT max(rowid) FROM edge_versions),0),\
         coalesce((SELECT max(rowid) FROM forgotten_targets),0),coalesce((SELECT max(rowid) FROM forgotten_sources),0),\
         coalesce((SELECT max(rowid) FROM captured_media),0),coalesce((SELECT max(rowid) FROM captured_media_refs),0),\
         coalesce((SELECT max(rowid) FROM media_files),0),(SELECT count(*) FROM captured_media WHERE node_id IS NOT NULL)",
    )?;
    Ok(statement.query_row([], |r| {
        let mut mark = CommonMark::default();
        for (i, end) in mark.iter_mut().enumerate() {
            *end = r.get(i + 1)?;
        }
        Ok((r.get(0)?, mark))
    })?)
}
fn common_word(
    db: &Connection,
    id: &str,
    token: &str,
    scope: Option<&str>,
    population: &mut NamePopulation,
) -> Result<bool> {
    let (uuid, mark) = common_mark(db)?;
    let key = (id.to_owned(), token.to_owned(), scope.map(str::to_owned));
    let words = || COMMON_WORDS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(common) = words().get(&uuid).filter(|(held, _)| *held == mark).and_then(|(_, known)| known.get(&key)) {
        return Ok(*common);
    }
    let common = read_common_word(db, id, token, scope, population)?;
    let mut words = words();
    let (held, known) = words.entry(uuid).or_default();
    if *held != mark || known.len() >= COMMON_WORDS_MAX {
        known.clear();
        *held = mark;
    }
    known.insert(key, common);
    Ok(common)
}
/// The verdict asked twice through the cache, then read fresh.
#[cfg(test)]
pub(crate) fn common_word_verdicts(db: &Connection, id: &str, token: &str, scope: Option<&str>) -> Result<(bool, bool, bool)> {
    let ask = || common_word(db, id, token, scope, &mut NamePopulation::default());
    Ok((ask()?, ask()?, read_common_word(db, id, token, scope, &mut NamePopulation::default())?))
}
fn read_common_word(
    db: &Connection,
    id: &str,
    token: &str,
    scope: Option<&str>,
    population: &mut NamePopulation,
) -> Result<bool> {
    let active = format!(
        "n.state IS 'active' AND n.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=n.id) AND {} AND NOT EXISTS(SELECT 1 FROM forgotten_targets f WHERE f.target=n.id) AND (?2 IS NULL OR EXISTS(SELECT 1 FROM json_each(n.scope) WHERE value=?2))",
        visible_sql("n.id")
    );
    // Probe from each posting. Starting from the same high-degree anchor
    // for every spelling match scans its whole neighborhood repeatedly.
    let linked = "EXISTS(SELECT 1 FROM edge_versions e INDEXED BY edge_src WHERE e.src=n.id AND e.dst=?3 AND e.state='active' AND e.version=(SELECT max(x.version) FROM edge_versions x WHERE x.id=e.id)) OR EXISTS(SELECT 1 FROM edge_versions e INDEXED BY edge_dst WHERE e.dst=n.id AND e.src=?3 AND e.state='active' AND e.version=(SELECT max(x.version) FROM edge_versions x WHERE x.id=e.id))";
    // Incidental df up to `cap`: folded FTS hits are read in one fixed window (`SCAN`, the same
    // for every threshold, review B3) and only exact-spelling rows count. Unrelated growth then
    // only raises the threshold and never changes the count, so it can only return a name to
    // main's order; a long run of folded variants can only lower the count.
    const SCAN: i64 = 4096;
    // The second rarity probe can only raise the cap. Resume this same
    // fixed window, including folded spellings skipped by the first probe.
    let mut statement = db.prepare_cached(&format!(
        "SELECT node_fts.text FROM node_fts CROSS JOIN node_versions n ON n.id=node_fts.id AND n.version=node_fts.version WHERE node_fts MATCH ?1 AND {active} AND n.id<>?3 AND NOT ({linked}) LIMIT ?4"
    ))?;
    let mut rows = statement.query(params![quoted(token), scope, id, SCAN])?;
    let mut count = 0;
    let df = |cap: i64| -> Result<i64> {
        while let Some(row) = rows.next()? {
            if has_name_token(row.get_ref(0)?.as_str().map_err(rusqlite::Error::from)?, token) {
                count += 1;
                if count >= cap {
                    break;
                }
            }
        }
        Ok(count)
    };
    Ok(!population.is_rare(db, scope, df, None)?)
}
#[cfg(test)]
pub fn legacy(
    db: &Connection,
    query: &str,
    limit: usize,
    scope: Option<&str>,
    defer_parked: bool,
) -> Result<Legacy> {
    legacy_until(
        db,
        query,
        limit,
        scope,
        defer_parked,
        Instant::now() + std::time::Duration::from_secs(5),
    )
}
pub fn legacy_until(
    db: &Connection,
    query: &str,
    limit: usize,
    scope: Option<&str>,
    defer_parked: bool,
    until: Instant,
) -> Result<Legacy> {
    let mut out = Legacy::default();
    let budget = 2.min(limit);
    if budget == 0 {
        return Ok(out);
    }
    let request = tokens(query);
    let mut aliases = BTreeMap::new();
    let mut partial_view = false;
    let found = exact(db, &request, scope, &mut aliases, &mut partial_view, until, &out.population.reads)?;
    out.found = found.clone();
    let spelled = spellings(found.values());
    let mut ordered = found.into_values().collect::<Vec<_>>();
    ordered.sort_by(anchor_order);
    let mut counted = 0;
    for (i, item) in ordered
        .into_iter()
        .enumerate()
        .take(budget * 2 + usize::from(defer_parked))
    {
        let at = Instant::now();
        let rendered = render(db, &item, scope, &spelled, false, defer_parked.then_some(&request));
        note(Stage::NamesRender, at);
        if let Some(anchor) = rendered? {
            // J11 (the one named exception to main's selection): a held parked anchor is set
            // aside before slots are allocated, so it takes neither a slot nor the archive-
            // admission count from a current offer.
            if defer_parked && anchor["historical"] == true {
                out.parked.get_or_insert(anchor);
                continue;
            }
            // Main renders at most `budget` anchors among its first `budget * 2` rows.
            if i < budget * 2 && out.gate < budget {
                out.gate += 1;
            }
            if defer_parked && !partial_view && common_name(db, &item, scope, &mut out.population, aliases.get(item["id"].as_str().unwrap_or("")))? {
                out.common.push(anchor);
                continue;
            }
            counted += 1;
            out.anchors.push(anchor);
        }
        if counted == budget {
            break;
        }
    }
    Ok(out)
}
/// The one current person a narrow identity ask (`Who is Arlen?`, bare `Arlen`) names by given
/// name alone, labelled a first-name match, or `None` whenever anything else could answer to the
/// word (see `first_name`).
pub use first_name::{
    ask_is_explicit as first_name_ask, early_identity,
    identity as first_name_identity, place as place_first_name,
};
#[cfg(test)]
pub(crate) use first_name::{PROBES as FIRST_NAME_PROBES, STALL as FIRST_NAME_STALL};
/// A recorded connection of an entity context row: any but an unconfirmed candidate name match.
pub fn has_recorded_connection(row: &Value) -> bool {
    row["connections"].as_array().is_some_and(|connections| {
        connections.iter().any(|connection| connection["basis"] != "candidate_entity_match")
    })
}
/// The provisional offer uses only the current exact-name contexts from the
/// existing whole-prompt index. The full request still ranks every route.
pub fn early_context(
    db: &Connection,
    query: &str,
    scope: Option<&str>,
    limit: usize,
    until: Instant,
) -> Result<Vec<Value>> {
    let (rows, _) = fill_in(db, query, scope, None, &HashSet::new(), limit.min(2), until, true, true)?;
    Ok(rows)
}
pub(crate) type PreviousNames<'a> = (&'a BTreeMap<String, Value>, &'a NamePopulation);
/// Name offers for the additive phase (J2): exact names the whole prompt contains that main's
/// selection did not deliver (found only past its token/bm25 window, or left over its
/// budget), in main's anchor order and rendering, at most `want`. Parked entries are never
/// offered here (J11 holds at most one, chosen by the main selection). The whole-prompt
/// index is used only when ready; its state is returned for coverage reporting.
pub(crate) fn fill(
    db: &Connection,
    query: &str,
    scope: Option<&str>,
    legacy_found: Option<PreviousNames<'_>>,
    skip: &HashSet<String>,
    want: usize,
    until: std::time::Instant,
    automatic: bool,
) -> Result<(Vec<Value>, crate::name_index::Lookup)> {
    fill_in(db, query, scope, legacy_found, skip, want, until, false, automatic)
}
/// [`fill`]; with `window_first` (the early offer, which has no main selection to defer to)
/// names that main's own window would search (one token among the first 64 distinct request
/// tokens) come before names only the whole prompt reaches, each group in main's anchor
/// order: the order main's selection followed by its additive names would give.
#[allow(clippy::too_many_arguments)]
fn fill_in(
    db: &Connection,
    query: &str,
    scope: Option<&str>,
    legacy_found: Option<PreviousNames<'_>>,
    skip: &HashSet<String>,
    want: usize,
    until: std::time::Instant,
    window_first: bool,
    automatic: bool,
) -> Result<(Vec<Value>, crate::name_index::Lookup)> {
    let request = tokens(query);
    // The early offer takes no single words, so it never reads their (many) rows.
    let shortest = if window_first { 2 } else { 1 };
    let lookup = crate::name_index::lookup(db, &request, shortest, until)?;
    let mut found = BTreeMap::<String, (Value, bool)>::new();
    if let crate::name_index::Lookup::Ready(proposed) = &lookup {
        let fresh = ranks::Reads::default();
        let reads = legacy_found.map_or(&fresh, |(_, population)| &population.reads);
        for (id, row) in resolve_with_aliases(db, &request, scope, proposed, None, None, reads)? {
            // Single words can be ordinary prose or ambiguous across aliases and types; an entry
            // the prompt also names by its own single word is one.
            let own = tokens(row["text"].as_str().unwrap_or(""));
            if !window_first || own.len() > 1 || !own.iter().all(|token| request.contains(token)) {
                found.insert(id, (row, true));
            }
        }
    }
    // Main's own rows keep their spelling and alias label.
    if let Some((legacy_found, _)) = legacy_found {
        for (id, row) in legacy_found {
            found.insert(id.clone(), (row.clone(), false));
        }
    }
    let spelled = spellings(found.values().map(|(row, _)| row));
    let mut ordered = found
        .into_iter()
        .filter(|(id, _)| !skip.contains(id))
        .map(|(_, item)| item)
        .collect::<Vec<_>>();
    ordered.sort_by(|a, b| anchor_order(&a.0, &b.0));
    if window_first {
        let mut seen = HashSet::new();
        let window = request.iter().filter(|t| seen.insert(*t)).take(64).cloned().collect::<HashSet<_>>();
        let outside = |row: &Value| {
            let spelling = row["alias"].as_str().or_else(|| row["text"].as_str()).unwrap_or("");
            !tokens(spelling).iter().any(|t| window.contains(t))
        };
        ordered.sort_by_cached_key(|(row, _)| outside(row));
    }
    let mut out = Vec::new();
    for (item, light) in ordered {
        if out.len() >= want {
            break;
        }
        if std::time::Instant::now() >= until {
            return Err(Error::Unavailable(memento_core::store::READ_DEADLINE));
        }
        if let Some(anchor) = render(db, &item, scope, &spelled, light, automatic.then_some(&request))? {
            if anchor["historical"] != true {
                out.push(anchor);
            }
        }
    }
    Ok((out, lookup))
}
fn spellings<'a>(rows: impl Iterator<Item = &'a Value>) -> BTreeMap<(String, String), Vec<String>> {
    let mut spelled: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    for row in rows {
        spelled
            .entry((
                row["type"].as_str().unwrap().into(),
                identity(row["text"].as_str().unwrap()),
            ))
            .or_default()
            .push(row["id"].as_str().unwrap().into());
    }
    spelled
}
// Main's anchor order: durable first, then evidence count (durable) or latest source time
// (pending), then id.
fn anchor_order(a: &Value, b: &Value) -> std::cmp::Ordering {
    let durable_a = a["tier"] == "durable";
    let durable_b = b["tier"] == "durable";
    durable_b
        .cmp(&durable_a)
        .then_with(|| {
            if durable_a {
                b["evidence_count"]
                    .as_i64()
                    .unwrap_or(0)
                    .cmp(&a["evidence_count"].as_i64().unwrap_or(0))
            } else {
                b["source_at"]
                    .as_f64()
                    .unwrap_or(f64::NEG_INFINITY)
                    .total_cmp(&a["source_at"].as_f64().unwrap_or(f64::NEG_INFINITY))
            }
        })
        .then_with(|| a["id"].as_str().cmp(&b["id"].as_str()))
}
// Main's rendering of one found row; `light` rows (whole-prompt index) load the full
// durable summary first.
fn render(
    db: &Connection,
    item: &Value,
    scope: Option<&str>,
    spelled: &BTreeMap<(String, String), Vec<String>>,
    light: bool,
    query: Option<&[String]>,
) -> Result<Option<Value>> {
    let same = &spelled[&(
        item["type"].as_str().unwrap().into(),
        identity(item["text"].as_str().unwrap()),
    )];
    let mut anchor = if item["tier"] == "durable" {
        if light || item.get("created_at").is_none() {
            durable(db, &summary(db, item)?, scope, query)?
        } else {
            durable(db, item, scope, query)?
        }
    } else {
        pending(db, item, scope)?
    };
    if let Some(ref mut anchor) = anchor {
        if same.len() > 1 {
            anchor["same_name_count"] = json!(same.len());
            anchor["same_name_ids"] = json!(
                same.iter()
                    .filter(|id| Some(id.as_str()) != anchor["id"].as_str())
                    .collect::<Vec<_>>()
            );
            anchor["text"] = json!(format!(
                "One of {} separate entries spelled alike; not merged. {}",
                same.len(),
                anchor["text"].as_str().unwrap()
            ));
        }
    }
    Ok(anchor)
}
/// Whole-name rows by id; the first index to find an id keeps it. Each index
/// ranks its top 64 by bm25 then id, and only kept rows load summary columns.
/// `named_aliases`: per canonical id, the reviewed alias spellings the request names (also for an
/// id first found by its own name; review B F3). Selection (`found`) is unchanged.
fn exact(
    db: &Connection,
    request: &[String],
    scope: Option<&str>,
    named_aliases: &mut BTreeMap<String, Vec<String>>,
    partial_view: &mut bool,
    until: Instant,
    reads: &ranks::Reads,
) -> Result<BTreeMap<String, Value>> {
    let mut found = BTreeMap::new();
    let mut seen = HashSet::new();
    let terms = request
        .iter()
        .filter(|t| seen.insert((*t).clone()))
        .take(64)
        .collect::<Vec<_>>();
    // Review B3: the named-alias view is complete only if every distinct request token was
    // probed and the alias read was not cut at its 64-row cap.
    *partial_view = request.iter().collect::<HashSet<_>>().len() > 64;
    if terms.is_empty() {
        return Ok(found);
    }
    // Fast path: when the in-memory NameIndex trie is ready, resolve exact matches via keyed
    // rowid lookups instead of scanning node_fts, alias_fts and candidate_fts on disk.
    // Restrict to entities touching the first 64 distinct tokens so additive `fill` retains
    // its >64-token boundary.
    let at = Instant::now();
    if let crate::name_index::Lookup::Ready(proposed) =
        crate::name_index::lookup(db, request, 1, until)?
    {
        note(Stage::NamesPosting, at);
        let at = Instant::now();
        let window: HashSet<&str> = terms.iter().map(|t| t.as_str()).collect();
        found = resolve_with_aliases(
            db,
            request,
            scope,
            &proposed,
            Some(named_aliases),
            Some(&window),
            reads,
        )?;
        note(Stage::NamesLoad, at);
        return Ok(found);
    }
    let matched = terms
        .into_iter()
        .map(|s| format!("\"{}\"", s.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" OR ");
    let entity = "(n.type IN ('person','organization','project','concept','place','tool') OR EXISTS(SELECT 1 FROM memory_types t WHERE t.name=n.type AND t.category='entity'))";
    // The entity-type test first (debate 2 item 2): same predicate, facts rejected cheaply.
    let visible = format!(
        "{entity} AND n.state='active' AND n.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=n.id) AND {} AND (?2 IS NULL OR EXISTS(SELECT 1 FROM json_each(n.scope) WHERE value=?2)) AND NOT EXISTS(SELECT 1 FROM entity_merges m WHERE m.source=n.id) AND NOT EXISTS(SELECT 1 FROM forgotten_targets f WHERE f.target=n.id)",
        visible_sql("n.id")
    );
    let count = reads.count();
    let node = format!(
        "SELECT {},{count},?3 AS alias,'durable' AS tier FROM node_versions n WHERE n.id=?1 AND n.version=?2",
        records::NODE_SUMMARY
    );
    let missing = || Error::Unavailable("Entity name row is unavailable");
    let at = Instant::now();
    let posted = rows(
        db,
        &format!(
            "SELECT n.id,n.version,substr(n.text,1,240) AS text FROM node_fts JOIN node_versions n ON n.id=node_fts.id AND n.version=node_fts.version WHERE node_fts MATCH ?1 AND {visible} ORDER BY bm25(node_fts),n.id LIMIT 64"
        ),
        params![matched, scope],
    );
    let mut at = note(Stage::NamesPosting, at);
    for row in posted? {
        let id = row["id"].as_str().unwrap();
        if contained(row["text"].as_str().unwrap_or(""), request) && !found.contains_key(id) {
            let full = one(
                db,
                &node,
                params![id, row["version"].as_i64(), None::<&str>],
            )?;
            found.insert(id.to_owned(), full.ok_or_else(missing)?);
        }
    }
    at = note(Stage::NamesLoad, at);
    // Seeded from the matching alias rows (debate 2 item 2): only their sources can join the
    // final read, so the merge chains walked are exactly the ones main's whole-table walk kept.
    let aliases = format!(
        "WITH RECURSIVE canonical(source,target,depth) AS (SELECT source,target,0 FROM entity_merges WHERE source IN (SELECT id FROM alias_fts WHERE alias_fts MATCH ?1) UNION ALL SELECT c.source,m.superseded_by,c.depth+1 FROM canonical c JOIN node_versions m ON m.id=c.target AND m.state IN ('merged','refined') AND m.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=c.target) WHERE m.superseded_by IS NOT NULL AND c.depth<64) SELECT n.id,n.version,alias_fts.text AS alias FROM alias_fts JOIN canonical a ON a.source=alias_fts.id JOIN node_versions n ON n.id=a.target AND n.version=(SELECT max(v.version) FROM node_versions v WHERE v.id=a.target) WHERE alias_fts MATCH ?1 AND {visible} ORDER BY bm25(alias_fts),n.id LIMIT 64"
    );
    let posted = rows(db, &aliases, params![matched, scope])?;
    at = note(Stage::NamesAlias, at);
    *partial_view |= posted.len() >= 64;
    for row in posted {
        let (id, alias) = (row["id"].as_str().unwrap(), row["alias"].as_str());
        if contained(alias.unwrap_or(""), request) {
            named_aliases.entry(id.to_owned()).or_default().push(alias.unwrap_or("").to_owned());
        }
        if contained(alias.unwrap_or(""), request) && !found.contains_key(id) {
            let full = one(db, &node, params![id, row["version"].as_i64(), alias])?;
            found.insert(id.to_owned(), full.ok_or_else(missing)?);
        }
    }
    at = note(Stage::NamesLoad, at);
    let date = reads.date();
    let candidate = format!("SELECT c.id,c.type,c.text,c.scope,'candidate' AS tier,{date} FROM candidates c WHERE c.id=?1");
    let posted = reads.candidates(db, params![matched, scope], |active| format!(
            "SELECT c.id,c.text FROM candidate_fts JOIN candidates c ON c.id=candidate_fts.id WHERE candidate_fts MATCH ?1 AND c.kind='entity' AND {active} AND (?2 IS NULL OR EXISTS(SELECT 1 FROM json_each(c.scope) WHERE value=?2)) ORDER BY bm25(candidate_fts),c.id LIMIT 64"
    ));
    at = note(Stage::NamesPosting, at);
    for row in posted? {
        let id = row["id"].as_str().unwrap();
        if contained(row["text"].as_str().unwrap_or(""), request) && !found.contains_key(id) {
            let full = one(db, &candidate, [id])?;
            found.insert(id.to_owned(), full.ok_or_else(missing)?);
        }
    }
    for item in found.values_mut() {
        reads.rank(db, item)?;
    }
    note(Stage::NamesLoad, at);
    Ok(found)
}
fn visible_node() -> String {
    let entity = "(n.type IN ('person','organization','project','concept','place','tool') OR EXISTS(SELECT 1 FROM memory_types t WHERE t.name=n.type AND t.category='entity'))";
    format!(
        "{entity} AND n.state='active' AND n.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=n.id) AND {} AND (?2 IS NULL OR EXISTS(SELECT 1 FROM json_each(n.scope) WHERE value=?2)) AND NOT EXISTS(SELECT 1 FROM entity_merges m WHERE m.source=n.id) AND NOT EXISTS(SELECT 1 FROM forgotten_targets f WHERE f.target=n.id)",
        visible_sql("n.id")
    )
}
/// The current, visible, in-scope, unmerged and unforgotten entity rows among the proposed node
/// version rowids (a JSON array), light columns only.
fn live_nodes(db: &Connection, rowids: &str, scope: Option<&str>, count: &str) -> Result<Vec<Value>> {
    let visible = visible_node();
    rows(
        db,
        &format!(
            "SELECT n.id,n.version,n.type,substr(n.text,1,240) AS text,NULL AS alias,'durable' AS tier,\
            {count} \
            FROM node_versions n WHERE n.rowid IN (SELECT value FROM json_each(?1)) AND {visible} ORDER BY n.id"
        ),
        params![rowids, scope],
    )
}
/// Re-reads every proposed row on this cut under the live rules; containment is checked
/// on the live spelling.
#[cfg(test)]
fn resolve(
    db: &Connection,
    request: &[String],
    scope: Option<&str>,
    proposed: &[(crate::name_index::Kind, i64)],
) -> Result<BTreeMap<String, Value>> {
    resolve_with_aliases(db, request, scope, proposed, None, None, &ranks::Reads::default())
}
fn resolve_with_aliases(
    db: &Connection,
    request: &[String],
    scope: Option<&str>,
    proposed: &[(crate::name_index::Kind, i64)],
    mut named_aliases: Option<&mut BTreeMap<String, Vec<String>>>,
    window: Option<&HashSet<&str>>,
    reads: &ranks::Reads,
) -> Result<BTreeMap<String, Value>> {
    let mut found = BTreeMap::new();
    if proposed.is_empty() {
        return Ok(found);
    }
    let in_window = |text: &str| {
        window.is_none_or(|w| tokens(text).iter().any(|t| w.contains(t.as_str())))
    };
    let visible = visible_node();
    // Ranking needs only light columns; the full summary loads for rendered picks only.
    use crate::name_index::Kind;
    let ids = |kind: Kind| -> Result<Option<String>> {
        let list = proposed
            .iter()
            .filter(|(k, _)| *k == kind)
            .map(|(_, rowid)| *rowid)
            .collect::<Vec<_>>();
        if list.is_empty() {
            Ok(None)
        } else {
            Ok(Some(serde_json::to_string(&list)?))
        }
    };
    // One live read per source over every proposed row; containment re-checked on live text.
    let count = reads.count();
    if let Some(node_ids) = ids(Kind::Node)? {
        for row in live_nodes(db, &node_ids, scope, count)? {
            let id = row["id"].as_str().unwrap().to_owned();
            let text = row["text"].as_str().unwrap_or("");
            if in_window(text) && contained(text, request) {
                found.entry(id).or_insert(row);
            }
        }
    }
    // Of several aliases naming one target, the longest (most specific) spelling labels it.
    if let Some(alias_ids) = ids(Kind::Alias)? {
        let mut aliases = rows(
            db,
            "SELECT rowid,id,text FROM alias_fts WHERE rowid IN (SELECT value FROM json_each(?1))",
            [alias_ids],
        )?
        .into_iter()
        .filter(|alias| {
            let text = alias["text"].as_str().unwrap_or("");
            in_window(text) && contained(text, request)
        })
        .collect::<Vec<_>>();
        aliases.sort_by_key(|alias| {
            (
                std::cmp::Reverse(tokens(alias["text"].as_str().unwrap_or("")).len()),
                alias["rowid"].as_i64(),
            )
        });
        if !aliases.is_empty() {
            // Every contained alias resolves in one merge-chain read, seeded by alias rank; the
            // chain and the node read run in index order (CROSS JOIN fixes the loop order), so the
            // cost follows the contained aliases, not the table size. Per alias, as before, at most
            // 64 targets; the first (longest) alias to reach an id labels it.
            let seeds = serde_json::to_string(
                &aliases
                    .iter()
                    .enumerate()
                    .map(|(rank, alias)| {
                        json!({"rank":rank,"source":alias["id"],"text":alias["text"]})
                    })
                    .collect::<Vec<_>>(),
            )?;
            let canonical = format!(
                "WITH RECURSIVE seed(rank,source,alias) AS (SELECT json_extract(value,'$.rank'),json_extract(value,'$.source'),json_extract(value,'$.text') FROM json_each(?1)), \
                canonical(rank,alias,target,depth) AS (SELECT s.rank,s.alias,m.target,0 FROM seed s CROSS JOIN entity_merges m ON m.source=s.source \
                UNION ALL SELECT c.rank,c.alias,m.superseded_by,c.depth+1 FROM canonical c CROSS JOIN node_versions m ON m.id=c.target AND m.state IN ('merged','refined') AND m.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=c.target) WHERE m.superseded_by IS NOT NULL AND c.depth<64) \
                SELECT n.id,n.version,n.type,substr(n.text,1,240) AS text,a.alias AS alias,'durable' AS tier,{count},a.rank AS rank FROM canonical a CROSS JOIN node_versions n ON n.id=a.target AND n.version=(SELECT max(v.version) FROM node_versions v WHERE v.id=a.target) WHERE {visible} ORDER BY a.rank,n.id"
            );
            let mut per_alias = std::collections::HashMap::<i64, usize>::new();
            for mut row in rows(db, &canonical, params![seeds, scope])? {
                // `rank` is the last column, so removing it keeps the row's key order.
                let rank = row
                    .as_object_mut()
                    .unwrap()
                    .remove("rank")
                    .and_then(|r| r.as_i64())
                    .unwrap_or(0);
                let taken = per_alias.entry(rank).or_default();
                if *taken == 64 {
                    continue;
                }
                *taken += 1;
                let id = row["id"].as_str().unwrap().to_owned();
                if let Some(map) = named_aliases.as_deref_mut() {
                    if let Some(alias_text) = row["alias"].as_str() {
                        map.entry(id.clone()).or_default().push(alias_text.to_owned());
                    }
                }
                found.entry(id).or_insert(row);
            }
        }
    }
    if let Some(cand_ids) = ids(Kind::Candidate)? {
        let date = reads.date();
        let candidates = reads.candidates(db, params![cand_ids, scope], |active| format!(
            "SELECT c.id,c.type,c.text,c.scope,'candidate' AS tier,{date} FROM candidates c WHERE c.rowid IN (SELECT value FROM json_each(?1)) AND c.kind='entity' AND {active} AND (?2 IS NULL OR EXISTS(SELECT 1 FROM json_each(c.scope) WHERE value=?2)) ORDER BY c.id"
        ))?;
        for row in candidates {
            let id = row["id"].as_str().unwrap().to_owned();
            let text = row["text"].as_str().unwrap_or("");
            if in_window(text) && contained(text, request) {
                found.entry(id).or_insert(row);
            }
        }
    }
    for item in found.values_mut() {
        reads.rank(db, item)?;
    }
    Ok(found)
}
/// The full durable summary row (as the name lookup returned it before J2) for one pick.
fn summary(db: &Connection, item: &Value) -> Result<Value> {
    let sql = format!(
        "SELECT {},?4 AS evidence_count,?3 AS alias,'durable' AS tier FROM node_versions n WHERE n.id=?1 AND n.version=?2",
        records::NODE_SUMMARY
    );
    one(db, &sql, params![item["id"].as_str(), item["version"].as_i64(), item["alias"].as_str(), item["evidence_count"].as_i64()])?
        .ok_or(Error::Unavailable("Entity name row is unavailable"))
}
fn durable(
    db: &Connection,
    item: &Value,
    scope: Option<&str>,
    query: Option<&[String]>,
) -> Result<Option<Value>> {
    let id = item["id"].as_str().unwrap();
    let version = item["version"].as_i64().unwrap();
    if legacy_only(db, id, version)? {
        return Ok(None);
    }
    let mut record = item.clone();
    for key in ["evidence_count", "alias", "tier"] {
        record.as_object_mut().unwrap().remove(key);
    }
    records::scope(&mut record)?;
    merge(&mut record, json!({"tier":"durable","confirmed":true}));
    merge(&mut record, records::details(db, id, version)?);
    // Up to two grounded behavioral lessons retain their reserved slots.
    let mut picked = lessons(db, id, scope)?;
    if let Some(query) = query {
        connections::append(db, item, scope, query, &mut picked)?;
    } else {
        for row in records::related(db, id, 1, scope)? {
            if picked.len() == 5 {
                break;
            }
            if !picked.iter().any(|lesson| lesson["id"] == row["id"]) {
                picked.push(row);
            }
        }
    }
    let connections = picked
        .into_iter()
        .map(|row| {
            json!({
                "id":row["id"],
                "type":row["type"],
                "relation":row["relation"],
                "direction":row["direction"],
                "relation_id":row["edge_id"],
                "basis":"edge",
                "text":row["one_line"]
            })
        })
        .collect();
    Ok(Some(compose(
        record,
        item["text"].as_str().unwrap(),
        connections,
        item["alias"].as_str(),
    )?))
}
/// At most two linked behavior-bearing experience neighbors, by importance then id.
/// Bounded: twelve keyed adjacency rows, each with one behavior lookup.
fn lessons(db: &Connection, id: &str, scope: Option<&str>) -> Result<Vec<Value>> {
    let sql = format!(
        "SELECT n.id,n.version,n.type,substr(n.text,1,160) AS one_line,a.rel AS relation,a.direction,a.id AS edge_id FROM (SELECT e.id,e.dst AS target,e.rel,'out' AS direction FROM edge_versions e WHERE e.src=?2 AND e.state='active' AND e.version=(SELECT max(v.version) FROM edge_versions v WHERE v.id=e.id) UNION ALL SELECT e.id,e.src AS target,e.rel,'in' AS direction FROM edge_versions e WHERE e.dst=?2 AND e.state='active' AND e.version=(SELECT max(v.version) FROM edge_versions v WHERE v.id=e.id)) a CROSS JOIN node_versions n ON n.id=a.target AND n.version=(SELECT max(v.version) FROM node_versions v WHERE v.id=a.target) WHERE n.type='experience' AND n.id<>?2 AND n.state='active' AND NOT EXISTS(SELECT 1 FROM forgotten_targets f WHERE f.target=n.id) AND {} AND (?1 IS NULL OR EXISTS(SELECT 1 FROM json_each(n.scope) WHERE value=?1)) ORDER BY coalesce((SELECT importance FROM node_stats WHERE node_id=n.id),0.5) DESC,n.id,a.id LIMIT 12",
        visible_sql("n.id")
    );
    let mut result: Vec<Value> = Vec::new();
    for row in rows(db, &sql, params![scope, id])? {
        let lesson = row["id"].as_str().unwrap();
        if result.iter().any(|item| item["id"] == lesson)
            || legacy_only(db, lesson, row["version"].as_i64().unwrap())?
            || memento_domain::behavior(db, lesson)?.is_none()
        {
            continue;
        }
        result.push(row);
        if result.len() == 2 {
            break;
        }
    }
    Ok(result)
}
fn endpoint(db: &Connection, id: &str, scope: Option<&str>) -> Result<Option<Value>> {
    if let Some(mut row) = one(
        db,
        &format!(
            "SELECT c.id,c.type,substr(c.text,1,160) AS text FROM candidates c WHERE c.id=?1 AND {ACTIVE_CANDIDATE} AND (?2 IS NULL OR EXISTS(SELECT 1 FROM json_each(c.scope) WHERE value=?2))"
        ),
        params![id, scope],
    )? {
        row["tier"] = json!("candidate");
        return Ok(Some(row));
    }
    let Some(promoted) = one(
        db,
        "SELECT d.target_id FROM candidate_decisions d WHERE d.candidate_id=? AND d.rowid=(SELECT max(x.rowid) FROM candidate_decisions x WHERE x.candidate_id=?) AND d.decision='promote' AND d.target_id IS NOT NULL",
        [id, id],
    )?
    else {
        return Ok(None);
    };
    let sql = format!(
        "WITH RECURSIVE canonical(id,depth) AS (SELECT ?1,0 UNION ALL SELECT m.superseded_by,c.depth+1 FROM canonical c JOIN node_versions m ON m.id=c.id AND m.state IN ('merged','refined') AND m.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=c.id) WHERE m.superseded_by IS NOT NULL AND c.depth<64) SELECT n.id,n.type,substr(n.text,1,160) AS text FROM node_versions n WHERE n.id=(SELECT id FROM canonical ORDER BY depth DESC LIMIT 1) AND n.state='active' AND n.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=n.id) AND {} AND NOT EXISTS(SELECT 1 FROM entity_merges e WHERE e.source=n.id) AND NOT EXISTS(SELECT 1 FROM forgotten_targets f WHERE f.target=n.id) AND (?2 IS NULL OR EXISTS(SELECT 1 FROM json_each(n.scope) WHERE value=?2))",
        visible_sql("n.id")
    );
    let mut row = one(db, &sql, params![promoted["target_id"].as_str(), scope])?;
    if let Some(ref mut row) = row {
        row["tier"] = json!("durable");
    }
    Ok(row)
}
fn pending(db: &Connection, item: &Value, scope: Option<&str>) -> Result<Option<Value>> {
    let id = item["id"].as_str().unwrap();
    let Some(mut record) = records::candidate(db, id)? else {
        return Ok(None);
    };
    if legacy_only(db, id, 1)? {
        return Ok(None);
    }
    merge(&mut record, records::candidate_details(db, id)?);
    let mut connections = Vec::new();
    for row in rows(
        db,
        &format!(
            "SELECT c.id,c.type AS relation,c.src,c.dst FROM candidates c WHERE c.kind='relation' AND c.id IN (SELECT id FROM candidates WHERE kind='relation' AND src=?1 UNION SELECT id FROM candidates WHERE kind='relation' AND dst=?1) AND {ACTIVE_CANDIDATE} AND (?2 IS NULL OR EXISTS(SELECT 1 FROM json_each(c.scope) WHERE value=?2)) ORDER BY c.id LIMIT 32"
        ),
        params![id, scope],
    )? {
        let out = row["src"] == id;
        let other = if out {
            row["dst"].as_str()
        } else {
            row["src"].as_str()
        }
        .ok_or(Error::Unavailable(
            "Pending relation endpoint is unavailable",
        ))?;
        if let Some(mut endpoint) = endpoint(db, other, scope)? {
            merge(
                &mut endpoint,
                json!({
                    "relation":row["relation"],
                    "direction":if out{"out"}else{"in"},
                    "relation_id":row["id"],
                    "basis":"pending_relation"
                }),
            );
            connections.push(endpoint);
        }
        if connections.len() == 5 {
            break;
        }
    }
    let hints = format!(
        "SELECT m.target,n.type,substr(n.text,1,160) AS text FROM candidate_entity_matches m JOIN node_versions n ON n.id=m.target WHERE m.candidate_id=?1 AND m.name_match=1 AND n.state='active' AND n.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=m.target) AND {} AND NOT EXISTS(SELECT 1 FROM entity_merges e WHERE e.source=n.id) AND NOT EXISTS(SELECT 1 FROM forgotten_targets f WHERE f.target=n.id) AND (?2 IS NULL OR EXISTS(SELECT 1 FROM json_each(n.scope) WHERE value=?2)) ORDER BY m.target LIMIT 2",
        visible_sql("n.id")
    );
    for row in rows(db, &hints, params![id, scope])? {
        if connections.len() == 5 {
            break;
        }
        connections.push(json!({
            "id":row["target"],
            "type":row["type"],
            "text":row["text"],
            "relation":"possibly_same_as",
            "direction":"out",
            "relation_id":null,
            "basis":"candidate_entity_match"
        }));
    }
    Ok(Some(compose(
        record,
        item["text"].as_str().unwrap(),
        connections,
        None,
    )?))
}
fn compose(
    mut record: Value,
    name: &str,
    connections: Vec<Value>,
    alias: Option<&str>,
) -> Result<Value> {
    let clean = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let labels = record["scope"]
        .as_array()
        .ok_or(Error::Unavailable("Entity scope is unavailable"))?
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("/");
    let mut head = format!(
        "{} [{}; {}]",
        clean(name),
        record["type"].as_str().unwrap(),
        labels
    );
    if let Some(alias) = alias {
        head.push_str(&format!(
            " (matched alias {})",
            serde_json::to_string(&clean(alias))?
        ));
    }
    let body = body(&connections);
    merge(
        &mut record,
        json!({
            "text":format!("{head} {body}"),
            "category":"entity_context",
            "match":"entity_name",
            "connections":connections,
            "cosine":null,
            "score":1.0,
            "related":[]
        }),
    );
    record["duplicate_ids"] = json!([]);
    Ok(record)
}
// The rendered connection sentence of an entity context row.
fn body(connections: &[Value]) -> String {
    let clean = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut lines = Vec::new();
    for item in connections {
        let reference = match item["basis"].as_str() {
            Some("edge") => format!("edge {}", item["relation_id"].as_str().unwrap()),
            Some("pending_relation") => {
                format!("pending {}", item["relation_id"].as_str().unwrap())
            }
            _ => format!("memory {}", item["id"].as_str().unwrap()),
        };
        let other = format!(
            "{} [{}; {}]",
            clean(item["text"].as_str().unwrap())
                .chars()
                .take(60)
                .collect::<String>(),
            item["type"].as_str().unwrap(),
            reference
        );
        lines.push(if item["basis"] == "candidate_entity_match" {
            format!("possibly the same as durable {other} (unverified name match)")
        } else if item["direction"] == "out" {
            format!("{} {other}", item["relation"].as_str().unwrap())
        } else {
            format!("{other} {} this", item["relation"].as_str().unwrap())
        });
    }
    if lines.is_empty() {
        "No recorded connections.".into()
    } else {
        format!("Connections: {}.", lines.join("; "))
    }
}
/// Automatic delivery only: drops connections through parked (unverified historical)
/// candidates from an entity context row and re-renders its sentence; the row's own
/// parked state is handled by the caller's one-parked-candidate cap. Returns how many.
pub fn drop_parked_connections(db: &Connection, row: &mut Value) -> Result<usize> {
    let Some(connections) = row["connections"].as_array().cloned() else {
        return Ok(0);
    };
    let parked = |id: Option<&str>| -> Result<bool> {
        Ok(match id {
            Some(id) => one(
                db,
                "SELECT 1 AS parked FROM historical_parked_candidates WHERE candidate_id=? AND released_at IS NULL",
                [id],
            )?
            .is_some(),
            None => false,
        })
    };
    let mut kept = Vec::new();
    for item in &connections {
        let pending = item["basis"] == "pending_relation";
        if pending && (parked(item["relation_id"].as_str())? || parked(item["id"].as_str())?) {
            continue;
        }
        kept.push(item.clone());
    }
    let removed = connections.len() - kept.len();
    if removed > 0 {
        let text = row["text"].as_str().unwrap_or("").to_owned();
        match text.strip_suffix(&body(&connections)) {
            Some(head) => row["text"] = json!(format!("{head}{}", body(&kept))),
            // A sentence that cannot be re-rendered counts as parked itself, so the
            // caller's cap labels or drops it; it never reaches delivery unlabelled.
            None => row["historical"] = json!(true),
        }
        row["connections"] = json!(kept);
    }
    Ok(removed)
}

/// Recorded-connection context uses the same bounded renderer as exact name anchors.
pub fn from_connection(
    db: &Connection,
    item: &Value,
    scope: Option<&str>,
    query: Option<&str>,
) -> Result<Option<Value>> {
    let query = query.map(tokens);
    durable(db, item, scope, query.as_deref())
}

/// Read-only discovery name head. Gloss text is neither a name token nor an alias.
/// Stored text and identity matching remain unchanged.
fn name_head(text: &str) -> &str {
    text.split(['—', '–', ':', '\n', '(', ';', ','])
        .next()
        .unwrap_or("")
        .split(" - ")
        .next()
        .unwrap_or("")
        .trim()
}
fn quoted(token: &str) -> String {
    format!("\"{}\"", token.replace('"', "\"\""))
}
struct Partial {
    item: Value,
    rare: Vec<String>,
    cosine: f64,
    pure_name: bool,
}
fn partials(
    db: &Connection,
    query: &str,
    vector: &[f32; 768],
    scope: Option<&str>,
    floor: f64,
    population: &mut NamePopulation,
    automatic: bool,
) -> Result<Vec<Partial>> {
    use rusqlite::OptionalExtension;
    // Item 4a: a possessive "'s" is not a name word here either.
    let query_tokens = tokens(&possessive_free(query, automatic));
    let request = query_tokens
        .iter()
        .take(64)
        .cloned()
        .collect::<HashSet<_>>();
    if request.is_empty() {
        return Ok(Vec::new());
    }
    let mut terms = request.iter().map(|s| quoted(s)).collect::<Vec<_>>();
    terms.sort();
    let matched = terms.join(" OR ");
    let active = format!(
        "n.state IS 'active' AND n.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=n.id) AND {} AND NOT EXISTS(SELECT 1 FROM forgotten_targets f WHERE f.target=n.id) AND (?2 IS NULL OR EXISTS(SELECT 1 FROM json_each(n.scope) WHERE value=?2))",
        visible_sql("n.id")
    );
    let entity = "(n.type IN ('person','organization','project','concept','place','tool') OR EXISTS(SELECT 1 FROM memory_types t WHERE t.name=n.type AND t.category='entity'))";
    // The entity-type test first (debate 2 item 2): most FTS matches are facts, rejected
    // before the per-row version and visibility subqueries; same predicate, same rows.
    let eligible = format!(
        "{entity} AND {active} AND NOT EXISTS(SELECT 1 FROM entity_merges m WHERE m.source=n.id)"
    );
    let reads = &population.reads;
    let count = reads.count();
    let mut found = BTreeMap::<String, (Value, HashSet<String>, bool)>::new();
    let mut collect = |row: Value, name: &str| {
        let name = tokens(&possessive_free(name_head(name), automatic));
        if name.len() < 2 {
            return;
        }
        // Intent guard uses the entire query, not the bounded FTS discovery prefix.
        // One stored/reviewed name variant must account for every literal token.
        let pure_name = query_tokens.iter().all(|token| name.contains(token));
        let overlap = name
            .into_iter()
            .filter(|t| request.contains(t))
            .collect::<HashSet<_>>();
        if overlap.is_empty() {
            return;
        }
        let id = row["id"].as_str().unwrap().to_owned();
        let entry = found
            .entry(id)
            .or_insert_with(|| (row, HashSet::new(), false));
        entry.1.extend(overlap);
        entry.2 |= pure_name;
    };
    let at = Instant::now();
    // Common words match most memories and few are entities: the name index tells which, so only
    // those are read. Until it is ready every match is.
    let until = at + std::time::Duration::from_millis(250);
    let (nodes, candidates) = crate::name_index::entities(db, until)?
        .map_or((None, None), |rows| (Some(rows.nodes), Some(rows.candidates)));
    let posted = rows(
        db,
        &format!(
            "SELECT {},n.text AS name,{count},NULL AS alias,'durable' AS tier FROM node_fts JOIN node_versions n ON n.id=node_fts.id AND n.version=node_fts.version WHERE node_fts MATCH ?1 AND (?3 IS NULL OR substr(?3,node_fts.rowid,1)=x'01') AND {eligible} ORDER BY bm25(node_fts),n.id LIMIT 64",
            records::NODE_SUMMARY
        ),
        params![matched, scope, nodes],
    );
    note(Stage::PartialPosting, at);
    for row in posted? {
        let name = row["name"].as_str().unwrap().to_owned();
        collect(row, &name);
    }
    // Seeded from the matching alias rows, as in `exact` (debate 2 item 2).
    let aliases = format!(
        "WITH RECURSIVE canonical(source,target,depth) AS (SELECT source,target,0 FROM entity_merges WHERE source IN (SELECT id FROM alias_fts WHERE alias_fts MATCH ?1) UNION ALL SELECT c.source,m.superseded_by,c.depth+1 FROM canonical c JOIN node_versions m ON m.id=c.target AND m.state IN ('merged','refined') AND m.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=c.target) WHERE m.superseded_by IS NOT NULL AND c.depth<64) SELECT {},n.text AS name,{count},alias_fts.text AS alias,'durable' AS tier FROM alias_fts JOIN canonical a ON a.source=alias_fts.id JOIN node_versions n ON n.id=a.target AND n.version=(SELECT max(v.version) FROM node_versions v WHERE v.id=a.target) WHERE alias_fts MATCH ?1 AND {eligible} ORDER BY bm25(alias_fts),n.id LIMIT 64",
        records::NODE_SUMMARY
    );
    let at = Instant::now();
    let posted = rows(db, &aliases, params![matched, scope]);
    note(Stage::PartialAlias, at);
    for row in posted? {
        let alias = row["alias"].as_str().unwrap().to_owned();
        collect(row, &alias);
    }
    let at = Instant::now();
    let date = reads.date();
    let posted = reads.candidates(db, params![matched, scope, candidates], |active| format!(
            "SELECT c.id,1 AS version,c.type,c.text,c.text AS name,c.scope,'candidate' AS tier,{date} FROM candidate_fts JOIN candidates c ON c.id=candidate_fts.id WHERE candidate_fts MATCH ?1 AND (?3 IS NULL OR substr(?3,candidate_fts.rowid,1)=x'01') AND c.kind='entity' AND {active} AND (?2 IS NULL OR EXISTS(SELECT 1 FROM json_each(c.scope) WHERE value=?2)) ORDER BY bm25(candidate_fts),c.id LIMIT 64"
    ));
    note(Stage::PartialPosting, at);
    for row in posted? {
        let name = row["name"].as_str().unwrap().to_owned();
        collect(row, &name);
    }
    if found.is_empty() {
        return Ok(Vec::new());
    }
    let df = |token: &str, cap: i64| -> Result<i64> {
        let at = Instant::now();
        let df = db.query_row(
            &format!("SELECT count(*) FROM (SELECT n.id FROM node_fts JOIN node_versions n ON n.id=node_fts.id AND n.version=node_fts.version WHERE node_fts MATCH ?1 AND {active} LIMIT ?3)"),
            params![quoted(token), scope, cap],
            |r| r.get::<_, i64>(0),
        );
        note(Stage::PartialDf, at);
        Ok(df?)
    };
    let mut rarity = BTreeMap::new();
    let query_norm = vector
        .iter()
        .map(|v| (*v as f64).powi(2))
        .sum::<f64>()
        .sqrt();
    if !query_norm.is_finite() || query_norm <= 0. {
        return Ok(Vec::new());
    }
    let mut result = Vec::new();
    for (_, (mut item, overlap, pure_name)) in found {
        let id = item["id"].as_str().unwrap();
        let version = item["version"].as_i64().unwrap();
        // Keyed current-vector reads only; no whole-vector scan and no new ANN mask.
        let kind = if item["tier"] == "durable" {
            "node"
        } else {
            "candidate"
        };
        let at = Instant::now();
        let bytes: rusqlite::Result<Option<Vec<u8>>> = db
            .query_row("SELECT b.embedding FROM vector_items i JOIN vector_blobs b ON b.seq=i.seq WHERE i.target=? AND i.kind=? AND i.version=? AND b.current=1 ORDER BY i.seq LIMIT 1", params![id, kind, version], |r| r.get(0))
            .optional();
        note(Stage::PartialVectors, at);
        let Some(bytes) = bytes? else { continue };
        let values = memento_core::F32Blob::from_bytes(bytes)?.values();
        let norm = values
            .iter()
            .map(|v| (*v as f64).powi(2))
            .sum::<f64>()
            .sqrt()
            * query_norm;
        let cosine = values
            .iter()
            .zip(vector)
            .map(|(a, b)| *a as f64 * *b as f64)
            .sum::<f64>()
            / norm;
        if !norm.is_finite() || norm <= 0. || !cosine.is_finite() || cosine < floor {
            continue;
        }
        let legacy = || {
            let at = Instant::now();
            let only = legacy_only(db, id, version);
            note(Stage::PartialVectors, at);
            only
        };
        // Keep both gates ahead of ambiguity counting. The fast path avoids
        // loading original episodes for names with no rare word in common.
        let defer_legacy = population.reads.enabled;
        if !defer_legacy && legacy()? {
            continue;
        }
        let mut rare = Vec::new();
        for token in &overlap {
            if !rarity.contains_key(token) {
                let rare = population.is_rare(
                    db, scope, |cap| df(token, cap), Some(Stage::PartialPopulation),
                )?;
                rarity.insert(token.clone(), rare);
            }
            if rarity[token] {
                rare.push(token.clone());
            }
        }
        if rare.is_empty() || (defer_legacy && legacy()?) {
            continue;
        }
        item.as_object_mut().unwrap().remove("name");
        let at = Instant::now();
        population.reads.rank(db, &mut item)?;
        note(Stage::PartialPosting, at);
        result.push(Partial {
            item,
            rare,
            cosine: cosine.clamp(-1., 1.) as f32 as f64,
            pure_name,
        });
    }
    result.sort_by(|a, b| {
        (b.item["tier"] == "durable")
            .cmp(&(a.item["tier"] == "durable"))
            .then_with(|| b.cosine.total_cmp(&a.cosine))
            .then_with(|| {
                b.item["evidence_count"]
                    .as_i64()
                    .unwrap_or(0)
                    .cmp(&a.item["evidence_count"].as_i64().unwrap_or(0))
            })
            .then_with(|| {
                b.item["source_at"]
                    .as_f64()
                    .unwrap_or(f64::NEG_INFINITY)
                    .total_cmp(&a.item["source_at"].as_f64().unwrap_or(f64::NEG_INFINITY))
            })
            .then_with(|| a.item["id"].as_str().cmp(&b.item["id"].as_str()))
    });
    Ok(result)
}
/// Add relevance-qualified partial-name contexts after the actually retained facts/T2.
/// No identity decision, inferred edge or basis_memory_id is made by this path.
pub(crate) fn add_partials(
    db: &Connection,
    query: &str,
    vector: &[f32; 768],
    scope: Option<&str>,
    floor: f64,
    facts: &[Value],
    output: &mut Vec<Value>,
    limit: usize,
    population: &mut NamePopulation,
    automatic: bool,
) -> Result<()> {
    let budget = 2.min(limit);
    let contexts = |rows: &[Value]| {
        rows.iter()
            .filter(|r| r["category"] == "entity_context")
            .count()
    };
    if budget == 0 || contexts(output) >= budget {
        return Ok(());
    }
    let candidates = partials(db, query, vector, scope, floor, population, automatic)?;
    let placing = Instant::now();
    let query = automatic.then(|| tokens(query));
    let placed = place(db, scope, facts, output, limit, budget, candidates, query.as_deref());
    note(Stage::PartialPlace, placing);
    placed
}
// Corroboration, placement and rendering of the qualified partial candidates.
fn place(
    db: &Connection,
    scope: Option<&str>,
    facts: &[Value],
    output: &mut Vec<Value>,
    limit: usize,
    budget: usize,
    candidates: Vec<Partial>,
    query: Option<&[String]>,
) -> Result<()> {
    let contexts = |rows: &[Value]| {
        rows.iter()
            .filter(|r| r["category"] == "entity_context")
            .count()
    };
    let mut spelled = BTreeMap::<(String, String), Vec<String>>::new();
    for candidate in &candidates {
        spelled
            .entry((
                candidate.item["type"].as_str().unwrap().into(),
                identity(candidate.item["text"].as_str().unwrap()),
            ))
            .or_default()
            .push(candidate.item["id"].as_str().unwrap().into());
    }
    for candidate in candidates {
        if contexts(output) >= budget {
            break;
        }
        let id = candidate.item["id"].as_str().unwrap();
        if output
            .iter()
            .any(|r| r["id"] == id && r["category"] == "entity_context")
        {
            continue;
        }
        let retained = facts
            .iter()
            .filter(|f| output.iter().any(|r| r["id"] == f["id"]))
            .collect::<Vec<_>>();
        let shares = |fact: &Value, terms: &[String]| {
            // finish() reads this field from the same snapshot's immutable assertion.
            // Rendered text can include Source/Connected wrappers and is not corroboration.
            let Some(assertion) = fact["_full_text"].as_str() else {
                return false;
            };
            let text = tokens(assertion);
            terms.iter().any(|t| text.contains(t))
        };
        let corroborator = retained
            .iter()
            .filter(|f| shares(f, &candidate.rare))
            .min_by_key(|f| output.iter().position(|r| r["id"] == f["id"]).unwrap());
        // A higher entity cosine does not establish partial-name intent: e.g. a
        // modal/verb homograph can narrowly beat an unrelated retained fact.
        if corroborator.is_none() && !candidate.pure_name {
            continue;
        }
        let mut proposed = output
            .iter()
            .filter(|r| r["id"] != id)
            .cloned()
            .collect::<Vec<_>>();
        let first_fact = proposed
            .iter()
            .position(|r| retained.iter().any(|f| f["id"] == r["id"]));
        let after = if let Some(fact) = corroborator {
            proposed.iter().position(|r| r["id"] == fact["id"])
        } else {
            first_fact
        };
        let mut index = after.map(|i| i + 1).unwrap_or_else(|| {
            proposed
                .iter()
                .take_while(|r| r["category"] == "entity_context")
                .count()
        });
        if let Some(fact_index) = after {
            let basis = proposed[fact_index]["id"].clone();
            while index < proposed.len()
                && (proposed[index]["basis_memory_id"] == basis
                    || proposed[index]["match"] == "partial_entity_name")
            {
                index += 1;
            }
        }
        if corroborator.is_none() {
            while index < proposed.len()
                && proposed[index]["cosine"]
                    .as_f64()
                    .is_some_and(|c| c >= candidate.cosine)
            {
                index += 1;
            }
        }
        if index >= limit {
            continue;
        }
        let rendered = if candidate.item["tier"] == "durable" {
            durable(db, &candidate.item, scope, query)?
        } else {
            pending(db, &candidate.item, scope)?
        };
        let Some(mut anchor) = rendered else { continue };
        let same = &spelled[&(
            candidate.item["type"].as_str().unwrap().into(),
            identity(candidate.item["text"].as_str().unwrap()),
        )];
        if same.len() > 1 {
            anchor["same_name_count"] = json!(same.len());
            anchor["same_name_ids"] = json!(
                same.iter()
                    .filter(|other| other.as_str() != id)
                    .collect::<Vec<_>>()
            );
            anchor["text"] = json!(format!(
                "One of {} separate entries spelled alike; not merged. {}",
                same.len(),
                anchor["text"].as_str().unwrap()
            ));
        }
        anchor["match"] = json!("partial_entity_name");
        anchor["cosine"] = json!(candidate.cosine);
        anchor["score"] = json!(candidate.cosine);
        proposed.insert(index, anchor);
        proposed.truncate(limit);
        *output = proposed;
    }
    Ok(())
}

#[cfg(test)]
mod lesson_slot_tests {
    use super::*;
    use memento_core::{CommandContext, Store};

    #[test]
    fn linked_behavior_lesson_claims_a_connection_slot_on_a_hub_entity() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        let text = "For Hubtool deploys, run the dry-run first.";
        let source = store
            .capture(
                serde_json::from_value(json!({
                    "source":"synthetic",
                    "event_id":"lesson",
                    "conversation_id":"lesson",
                    "kind":"user",
                    "text":text,
                    "metadata":{}
                }))
                .unwrap(),
            )
            .unwrap();
        store
            .write(|tx| {
                let db = tx.sql();
                db.execute("INSERT INTO graph_commits VALUES('manual','manual','{}','{}','owner','Explicit manual relation fixture','2026-10-26T00:00:00Z')", [])?;
                db.execute("INSERT INTO node_versions VALUES('hub',1,'manual','tool','Hubtool','active',NULL,NULL,NULL,0,'[\"professional\"]')", [])?;
                // Ten peer edges whose ids sort before the lesson edge fill related()'s eight-edge window.
                for i in 0..10 {
                    let peer = format!("peer{i:02}");
                    db.execute("INSERT INTO node_versions VALUES(?1,1,'manual','person',?1,'active',NULL,NULL,NULL,0,'[\"professional\"]')", [&peer])?;
                    db.execute("INSERT INTO edge_versions VALUES(?,1,'manual','hub','related_to',?,'active')", params![format!("e{i:02}"), peer])?;
                }
                Ok(())
            })
            .unwrap();
        // Behavior comes only from the consolidation commit that produced the version.
        let context = CommandContext {
            command_id: "lesson".into(),
            actor: "fixture".into(),
            why: "Synthetic behavior provenance".into(),
        };
        let request = json!({
            "op":"consolidate",
            "output": {
                "actions": [
                    {
                        "candidate_id":"lesson",
                        "operation":"remember",
                        "type":"experience",
                        "behavior": {
                            "authority":"explicit_user",
                            "applicability":"Hubtool deploys",
                            "conduct":text,
                            "exceptions":[],
                            "rationale":"Exact fixture user instruction"
                        }
                    }
                ]
            }
        });
        store
            .command(&context, &request, |tx, commit| {
                tx.touch_target("lesson-node")?;
                tx.sql().execute("INSERT INTO node_versions VALUES('lesson-node',1,?,'experience',?,'active',NULL,NULL,NULL,0,'[\"professional\"]')", params![commit, text])?;
                tx.sql().execute(
                    "INSERT INTO graph_evidence(target,version,episode_id,start,end,quote) VALUES('lesson-node',1,?,0,?,?)",
                    params![source.id, text.chars().count() as i64, text],
                )?;
                tx.sql().execute("INSERT INTO edge_versions VALUES('z-lesson',1,?,'lesson-node','mentions','hub','active')", [commit])?;
                Ok(json!({"results":{"lesson":{"id":"lesson-node"}}}))
            })
            .unwrap();
        store
            .read(|tx| {
                let db = tx.sql();
                assert!(memento_domain::behavior(db, "lesson-node")?.is_some());
                // related() keeps its arbitrary first-eight-edges semantics for other callers.
                let related = records::related(db, "hub", 1, None)?;
                assert_eq!(related.len(), 8);
                assert!(!related.iter().any(|row| row["id"] == "lesson-node"));
                let found = anchors(db, "How do Hubtool deploys work?", 2, None)?;
                let anchor = found.iter().find(|anchor| anchor["id"] == "hub").unwrap();
                let connections = anchor["connections"].as_array().unwrap();
                assert_eq!(connections.len(), 5);
                assert_eq!(connections[0]["id"], "lesson-node");
                assert_eq!(connections[0]["relation"], "mentions");
                assert_eq!(connections[0]["direction"], "in");
                assert_eq!(connections[0]["relation_id"], "z-lesson");
                assert!(connections[1..].iter().all(|row| row["type"] == "person"));
                assert!(
                    anchor["text"]
                        .as_str()
                        .unwrap()
                        .contains("[experience; edge z-lesson] mentions this")
                );
                Ok(())
            })
            .unwrap();
    }
}

#[cfg(test)]
mod exact_name_equivalence_tests {
    // The whole-prompt index path (J2): every row the phrase index proposes, re-read live.
    pub(super) fn whole(db: &Connection, request: &[String], scope: Option<&str>) -> Result<BTreeMap<String, Value>> {
        let index = crate::name_index::rebuilt(db)?;
        resolve(db, request, scope, &crate::name_index::propose(&index, request))
    }
    // Main's anchors plus the additive whole-prompt names into the free contexts.
    pub(super) fn offered(db: &Connection, index: &crate::name_index::NameIndex, prompt: &str) -> Result<Vec<Value>> {
        let legacy = legacy(db, prompt, 6, None, false)?;
        let request = tokens(prompt);
        let mut out = legacy.anchors;
        let found = resolve(db, &request, None, &crate::name_index::propose(index, &request))?;
        let delivered = out.iter().map(|r| r["id"].as_str().unwrap().to_owned()).collect::<HashSet<_>>();
        let spelled = spellings(found.values());
        let mut ordered = found.into_values().filter(|r| !delivered.contains(r["id"].as_str().unwrap())).collect::<Vec<_>>();
        ordered.sort_by(anchor_order);
        for item in ordered {
            if out.len() >= 2 {
                break;
            }
            if let Some(anchor) = render(db, &item, None, &spelled, true, None)? {
                out.push(anchor);
            }
        }
        Ok(out)
    }
    use super::*;
    use memento_core::Store;
    use std::time::{Duration, Instant};

    // Verbatim pre-change anchors(), renamed; rendering helpers are unchanged.
    pub(super) fn anchors_before(
        db: &Connection,
        query: &str,
        limit: usize,
        scope: Option<&str>,
    ) -> Result<Vec<Value>> {
        let budget = 2.min(limit);
        if budget == 0 {
            return Ok(Vec::new());
        }
        let request = tokens(query);
        let mut seen = HashSet::new();
        let terms = request
            .iter()
            .filter(|t| seen.insert((*t).clone()))
            .take(64)
            .collect::<Vec<_>>();
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let matched = terms
            .into_iter()
            .map(|s| format!("\"{}\"", s.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(" OR ");
        let entity = "(n.type IN ('person','organization','project','concept','place','tool') OR EXISTS(SELECT 1 FROM memory_types t WHERE t.name=n.type AND t.category='entity'))";
        let visible = format!(
            "n.state='active' AND n.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=n.id) AND {entity} AND {} AND (?2 IS NULL OR EXISTS(SELECT 1 FROM json_each(n.scope) WHERE value=?2)) AND NOT EXISTS(SELECT 1 FROM entity_merges m WHERE m.source=n.id) AND NOT EXISTS(SELECT 1 FROM forgotten_targets f WHERE f.target=n.id)",
            visible_sql("n.id")
        );
        let count = "(SELECT count(*) FROM graph_evidence g WHERE g.target=n.id AND g.version=n.version) AS evidence_count";
        let mut found = BTreeMap::new();
        for row in rows(
            db,
            &format!(
                "SELECT {},{count},NULL AS alias,'durable' AS tier FROM node_fts JOIN node_versions n ON n.id=node_fts.id AND n.version=node_fts.version WHERE node_fts MATCH ?1 AND {visible} ORDER BY bm25(node_fts),n.id LIMIT 64",
                records::NODE_SUMMARY
            ),
            params![matched, scope],
        )? {
            if contained(row["text"].as_str().unwrap_or(""), &request) {
                found
                    .entry(row["id"].as_str().unwrap().to_owned())
                    .or_insert(row);
            }
        }
        let aliases = format!(
            "WITH RECURSIVE canonical(source,target,depth) AS (SELECT source,target,0 FROM entity_merges UNION ALL SELECT c.source,m.superseded_by,c.depth+1 FROM canonical c JOIN node_versions m ON m.id=c.target AND m.state IN ('merged','refined') AND m.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=m.id) WHERE m.superseded_by IS NOT NULL AND c.depth<64) SELECT {},{count},alias_fts.text AS alias,'durable' AS tier FROM alias_fts JOIN canonical a ON a.source=alias_fts.id JOIN node_versions n ON n.id=a.target WHERE alias_fts MATCH ?1 AND {visible} ORDER BY bm25(alias_fts),n.id LIMIT 64",
            records::NODE_SUMMARY
        );
        for row in rows(db, &aliases, params![matched, scope])? {
            if contained(row["alias"].as_str().unwrap_or(""), &request) {
                found
                    .entry(row["id"].as_str().unwrap().into())
                    .or_insert(row);
            }
        }
        for row in rows(
            db,
            &format!(
                "SELECT c.id,c.type,c.text,c.scope,'candidate' AS tier,(SELECT max(julianday(e.occurred_at)) FROM graph_evidence g JOIN episodes e ON e.id=g.episode_id WHERE g.target=c.id AND g.version=1 AND e.occurred_at IS NOT NULL) AS source_at FROM candidate_fts JOIN candidates c ON c.id=candidate_fts.id WHERE candidate_fts MATCH ?1 AND c.kind='entity' AND {ACTIVE_CANDIDATE} AND (?2 IS NULL OR EXISTS(SELECT 1 FROM json_each(c.scope) WHERE value=?2)) ORDER BY bm25(candidate_fts),c.id LIMIT 64"
            ),
            params![matched, scope],
        )? {
            if contained(row["text"].as_str().unwrap_or(""), &request) {
                found
                    .entry(row["id"].as_str().unwrap().into())
                    .or_insert(row);
            }
        }
        let mut spelled: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
        for row in found.values() {
            spelled
                .entry((
                    row["type"].as_str().unwrap().into(),
                    identity(row["text"].as_str().unwrap()),
                ))
                .or_default()
                .push(row["id"].as_str().unwrap().into());
        }
        let mut ordered = found.into_values().collect::<Vec<_>>();
        ordered.sort_by(|a, b| {
            let durable_a = a["tier"] == "durable";
            let durable_b = b["tier"] == "durable";
            durable_b
                .cmp(&durable_a)
                .then_with(|| {
                    if durable_a {
                        b["evidence_count"]
                            .as_i64()
                            .unwrap_or(0)
                            .cmp(&a["evidence_count"].as_i64().unwrap_or(0))
                    } else {
                        b["source_at"]
                            .as_f64()
                            .unwrap_or(f64::NEG_INFINITY)
                            .total_cmp(&a["source_at"].as_f64().unwrap_or(f64::NEG_INFINITY))
                    }
                })
                .then_with(|| a["id"].as_str().cmp(&b["id"].as_str()))
        });
        let mut result = Vec::new();
        for item in ordered.into_iter().take(budget * 2) {
            let same = &spelled[&(
                item["type"].as_str().unwrap().into(),
                identity(item["text"].as_str().unwrap()),
            )];
            let mut anchor = if item["tier"] == "durable" {
                durable(db, &item, scope, None)?
            } else {
                pending(db, &item, scope)?
            };
            if let Some(ref mut anchor) = anchor {
                if same.len() > 1 {
                    anchor["same_name_count"] = json!(same.len());
                    anchor["same_name_ids"] = json!(
                        same.iter()
                            .filter(|id| Some(id.as_str()) != anchor["id"].as_str())
                            .collect::<Vec<_>>()
                    );
                    anchor["text"] = json!(format!(
                        "One of {} separate entries spelled alike; not merged. {}",
                        same.len(),
                        anchor["text"].as_str().unwrap()
                    ));
                }
            }
            if let Some(anchor) = anchor {
                result.push(anchor);
            }
            if result.len() == budget {
                break;
            }
        }
        Ok(result)
    }

    // The same pre-change discovery, stopped before rendering.
    pub(super) fn found_before(
        db: &Connection,
        query: &str,
        scope: Option<&str>,
    ) -> Result<BTreeMap<String, Value>> {
        let request = tokens(query);
        let mut seen = HashSet::new();
        let terms = request
            .iter()
            .filter(|t| seen.insert((*t).clone()))
            .take(64)
            .collect::<Vec<_>>();
        if terms.is_empty() {
            return Ok(BTreeMap::new());
        }
        let matched = terms
            .into_iter()
            .map(|s| format!("\"{}\"", s.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(" OR ");
        let entity = "(n.type IN ('person','organization','project','concept','place','tool') OR EXISTS(SELECT 1 FROM memory_types t WHERE t.name=n.type AND t.category='entity'))";
        let visible = format!(
            "n.state='active' AND n.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=n.id) AND {entity} AND {} AND (?2 IS NULL OR EXISTS(SELECT 1 FROM json_each(n.scope) WHERE value=?2)) AND NOT EXISTS(SELECT 1 FROM entity_merges m WHERE m.source=n.id) AND NOT EXISTS(SELECT 1 FROM forgotten_targets f WHERE f.target=n.id)",
            visible_sql("n.id")
        );
        let count = "(SELECT count(*) FROM graph_evidence g WHERE g.target=n.id AND g.version=n.version) AS evidence_count";
        let mut found = BTreeMap::new();
        for row in rows(
            db,
            &format!(
                "SELECT {},{count},NULL AS alias,'durable' AS tier FROM node_fts JOIN node_versions n ON n.id=node_fts.id AND n.version=node_fts.version WHERE node_fts MATCH ?1 AND {visible} ORDER BY bm25(node_fts),n.id LIMIT 64",
                records::NODE_SUMMARY
            ),
            params![matched, scope],
        )? {
            if contained(row["text"].as_str().unwrap_or(""), &request) {
                found
                    .entry(row["id"].as_str().unwrap().to_owned())
                    .or_insert(row);
            }
        }
        let aliases = format!(
            "WITH RECURSIVE canonical(source,target,depth) AS (SELECT source,target,0 FROM entity_merges UNION ALL SELECT c.source,m.superseded_by,c.depth+1 FROM canonical c JOIN node_versions m ON m.id=c.target AND m.state IN ('merged','refined') AND m.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=m.id) WHERE m.superseded_by IS NOT NULL AND c.depth<64) SELECT {},{count},alias_fts.text AS alias,'durable' AS tier FROM alias_fts JOIN canonical a ON a.source=alias_fts.id JOIN node_versions n ON n.id=a.target WHERE alias_fts MATCH ?1 AND {visible} ORDER BY bm25(alias_fts),n.id LIMIT 64",
            records::NODE_SUMMARY
        );
        for row in rows(db, &aliases, params![matched, scope])? {
            if contained(row["alias"].as_str().unwrap_or(""), &request) {
                found
                    .entry(row["id"].as_str().unwrap().into())
                    .or_insert(row);
            }
        }
        for row in rows(
            db,
            &format!(
                "SELECT c.id,c.type,c.text,c.scope,'candidate' AS tier,(SELECT max(julianday(e.occurred_at)) FROM graph_evidence g JOIN episodes e ON e.id=g.episode_id WHERE g.target=c.id AND g.version=1 AND e.occurred_at IS NOT NULL) AS source_at FROM candidate_fts JOIN candidates c ON c.id=candidate_fts.id WHERE candidate_fts MATCH ?1 AND c.kind='entity' AND {ACTIVE_CANDIDATE} AND (?2 IS NULL OR EXISTS(SELECT 1 FROM json_each(c.scope) WHERE value=?2)) ORDER BY bm25(candidate_fts),c.id LIMIT 64"
            ),
            params![matched, scope],
        )? {
            if contained(row["text"].as_str().unwrap_or(""), &request) {
                found
                    .entry(row["id"].as_str().unwrap().into())
                    .or_insert(row);
            }
        }
        Ok(found)
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self, n: usize) -> usize {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (self.0 >> 33) as usize % n
        }
    }
    // Limit groups use names absent from the random vocabulary.
    const NAMES: [&str; 9] = [
        "Nova", "Kim", "Lee", "Park", "Delta", "Echo", "River", "Stone", "Mila",
    ];
    const TYPES: [&str; 8] = [
        "person",
        "organization",
        "project",
        "tool",
        "concept",
        "custom_ent",
        "custom_mem",
        "fact",
    ];
    const SCOPES: [&str; 3] = [
        "[\"personal\"]",
        "[\"professional\"]",
        "[\"personal\",\"professional\"]",
    ];

    /// Random entities plus three groups over the 64-row limit of each index:
    /// 90 same-spelled "Acme" nodes, 80 merged sources aliased "Orion", 80 "Zeta" candidates.
    fn fixture(store: &Store, extra: usize) {
        let episodes = (0..3)
            .map(|i| {
                store
                    .capture(
                        serde_json::from_value(json!({
                            "source":"synthetic",
                            "event_id":format!("anchor-{i}"),
                            "conversation_id":"anchor",
                            "kind":"user",
                            "text":format!("Anchor fixture {i}"),
                            "occurred_at":format!("2026-0{}-01T00:00:00Z", i + 1),
                            "metadata":{}
                        }))
                        .unwrap(),
                    )
                    .unwrap()
                    .id
            })
            .collect::<Vec<_>>();
        store
            .write(|tx| {
                let db = tx.sql();
                let mut rng = Rng(7);
                for (i, at) in ["2026-01-01", "2026-02-01", "2026-03-01"]
                    .iter()
                    .enumerate()
                {
                    db.execute(
                        "INSERT INTO graph_commits VALUES(?1,?1,'{}','{}','owner','Name fixture',?2)",
                        params![format!("c{i}"), format!("{at}T00:00:00Z")],
                    )?;
                }
                db.execute("INSERT INTO memory_types VALUES('custom_ent','entity',0,'c0')", [])?;
                db.execute("INSERT INTO memory_types VALUES('custom_mem','memory',0,'c0')", [])?;
                let node = |id: &str,
                            version: i64,
                            kind: &str,
                            text: &str,
                            state: &str,
                            superseded: Option<&str>,
                            scope: &str,
                            commit: usize| {
                    db.execute(
                        "INSERT INTO node_versions VALUES(?1,?2,?3,?4,?5,?6,NULL,NULL,?7,?8,?9)",
                        params![
                            id,
                            version,
                            format!("c{commit}"),
                            kind,
                            text,
                            state,
                            superseded,
                            (version % 2) as i64,
                            scope
                        ],
                    )
                };
                let name = |rng: &mut Rng| {
                    (0..1 + rng.next(3))
                        .map(|_| NAMES[rng.next(NAMES.len())])
                        .collect::<Vec<_>>()
                        .join(" ")
                };
                let mut ids = Vec::new();
                for i in 0..400 + extra {
                    let id = format!("n{i:05}");
                    let mut text = name(&mut rng);
                    if rng.next(5) == 0 {
                        text.push_str(" — the deploy tool for recall memory work");
                    }
                    let kind = TYPES[rng.next(TYPES.len())];
                    let scope = SCOPES[rng.next(3)];
                    if rng.next(6) == 0 {
                        node(&id, 1, kind, &name(&mut rng), "active", None, scope, 0)?;
                        node(
                            &id,
                            2,
                            kind,
                            &text,
                            if rng.next(8) == 0 {
                                "retracted"
                            } else {
                                "active"
                            },
                            None,
                            scope,
                            1,
                        )?;
                    } else {
                        node(&id, 1, kind, &text, "active", None, scope, rng.next(3))?;
                    }
                    for k in 0..rng.next(5) {
                        db.execute("INSERT INTO graph_evidence SELECT id,max(version),?2,?3,?3,'q' FROM node_versions WHERE id=?1", params![id, format!("ep{k}"), k as i64])?;
                    }
                    if rng.next(2) == 0 {
                        db.execute(
                            "INSERT INTO node_stats(node_id,importance,decay,archived,access_count,last_cited_at) VALUES(?,?,?,?,?,?)",
                            params![
                                id,
                                rng.next(10) as f64 / 10.,
                                rng.next(10) as f64 / 10.,
                                rng.next(2) as i64,
                                rng.next(9) as i64,
                                "2026-10-01T00:00:00Z"
                            ],
                        )?;
                    }
                    if rng.next(20) == 0 {
                        db.execute("INSERT INTO forgotten_targets VALUES(?,'c0','node')", [&id])?;
                    }
                    ids.push(id);
                }
                // Random merge chains source -> target (-> next) with random-name aliases.
                for i in 0..40 {
                    let source = format!("m{i:03}");
                    let target = ids[rng.next(ids.len())].clone();
                    node(
                        &source,
                        1,
                        "person",
                        &name(&mut rng),
                        "active",
                        None,
                        SCOPES[rng.next(3)],
                        0,
                    )?;
                    node(
                        &source,
                        2,
                        "person",
                        &name(&mut rng),
                        "merged",
                        Some(target.as_str()),
                        SCOPES[rng.next(3)],
                        1,
                    )?;
                    db.execute("INSERT INTO entity_merges VALUES(?,?,'c1')", params![source, target])?;
                    for _ in 0..1 + rng.next(2) {
                        db.execute("INSERT INTO alias_fts(id,text) VALUES(?,?)", params![source, name(&mut rng)])?;
                    }
                }
                // Two-hop chain: m-a -> m-b (merged into n00001) carries one alias.
                node(
                    "m-a",
                    1,
                    "person",
                    "Echo Stone",
                    "merged",
                    Some("m-b"),
                    SCOPES[0],
                    0,
                )?;
                node(
                    "m-b",
                    1,
                    "person",
                    "Echo River",
                    "refined",
                    Some("n00001"),
                    SCOPES[0],
                    0,
                )?;
                db.execute("INSERT INTO entity_merges VALUES('m-a','m-b','c1')", [])?;
                db.execute("INSERT INTO alias_fts(id,text) VALUES('m-a','Echo Stone Mila')", [])?;
                // Same target, two aliases tied on bm25.
                node(
                    "t-tie",
                    1,
                    "person",
                    "Tie target",
                    "active",
                    None,
                    SCOPES[2],
                    0,
                )?;
                for (source, alias) in [("s-tie1", "Mila Stone"), ("s-tie2", "Stone Mila")] {
                    node(
                        source,
                        1,
                        "person",
                        alias,
                        "merged",
                        Some("t-tie"),
                        SCOPES[2],
                        0,
                    )?;
                    db.execute("INSERT INTO entity_merges VALUES(?,'t-tie','c1')", [source])?;
                    db.execute("INSERT INTO alias_fts(id,text) VALUES(?,?)", params![source, alias])?;
                }
                node("lp1", 1, "person", "Lee Park", "active", None, SCOPES[0], 0)?;
                node(
                    "lp2",
                    1,
                    "person",
                    "Lee  park",
                    "active",
                    None,
                    SCOPES[1],
                    2,
                )?;
                for i in 0..90 {
                    node(
                        &format!("acme{i:03}"),
                        1,
                        "organization",
                        "Acme",
                        "active",
                        None,
                        SCOPES[i % 3],
                        i % 3,
                    )?;
                    for k in 0..i % 4 {
                        db.execute(
                            "INSERT INTO graph_evidence VALUES(?,1,?,0,1,'q')",
                            params![format!("acme{i:03}"), format!("ep{k}")],
                        )?;
                    }
                }
                for i in 0..80 {
                    let (source, target) = (format!("src{i:03}"), format!("tgt{i:03}"));
                    node(
                        &target,
                        1,
                        "person",
                        &format!("Target person {i}"),
                        "active",
                        None,
                        SCOPES[i % 3],
                        0,
                    )?;
                    node(
                        &source,
                        1,
                        "person",
                        "Old Orion",
                        "active",
                        None,
                        SCOPES[i % 3],
                        0,
                    )?;
                    node(
                        &source,
                        2,
                        "person",
                        "Old Orion",
                        "merged",
                        Some(target.as_str()),
                        SCOPES[i % 3],
                        1,
                    )?;
                    db.execute("INSERT INTO entity_merges VALUES(?,?,'c1')", params![source, target])?;
                    db.execute("INSERT INTO alias_fts(id,text) VALUES(?,'Orion')", [&source])?;
                    if i % 10 == 0 {
                        db.execute("INSERT INTO alias_fts(id,text) VALUES(?,'Orion Belt')", [&source])?;
                    }
                }
                db.execute("INSERT INTO extraction_runs VALUES('run0','c0',?,'fixture','fixture','[]','{}','2026-01-01T00:00:00Z')", [&episodes[0]])?;
                let candidate = |id: &str,
                                 kind: &str,
                                 kind_type: &str,
                                 text: &str,
                                 src: Option<&str>,
                                 dst: Option<&str>,
                                 scope: &str| {
                    db.execute(
                        "INSERT INTO candidates VALUES(?1,'run0',?2,?3,?4,'Fixture',?5,?6,0.8,NULL,NULL,?7)",
                        params![id, kind, kind_type, text, src, dst, scope],
                    )
                };
                for i in 0..80 {
                    let id = format!("zeta{i:03}");
                    candidate(&id, "entity", "person", "Zeta", None, None, SCOPES[i % 3])?;
                    if i % 4 == 0 {
                        db.execute("INSERT INTO graph_evidence VALUES(?,1,?,0,1,'q')", params![id, episodes[i % 3]])?;
                    }
                }
                for i in 0..60 {
                    let id = format!("cand{i:03}");
                    candidate(
                        &id,
                        if i % 5 == 0 { "memory" } else { "entity" },
                        "person",
                        &name(&mut rng),
                        None,
                        None,
                        SCOPES[rng.next(3)],
                    )?;
                    if rng.next(3) == 0 {
                        db.execute("INSERT INTO graph_evidence VALUES(?,1,?,0,1,'q')", params![id, episodes[rng.next(3)]])?;
                    }
                    if rng.next(4) == 0 {
                        db.execute("INSERT INTO candidate_entity_matches VALUES(?,?,1,0.9,1,'fixture','Fixture','2026-01-01T00:00:00Z')", params![id, ids[rng.next(ids.len())]])?;
                    }
                }
                for i in 0..20 {
                    let (src, dst) = (
                        format!("cand{:03}", rng.next(60)),
                        format!("cand{:03}", rng.next(60)),
                    );
                    candidate(
                        &format!("rel{i:03}"),
                        "relation",
                        "knows",
                        "relation",
                        Some(src.as_str()),
                        Some(dst.as_str()),
                        SCOPES[rng.next(3)],
                    )?;
                }
                for (i, (candidate_id, decision)) in [
                    ("zeta000", "promote"),
                    ("zeta001", "reject"),
                    ("zeta002", "defer"),
                    ("cand001", "promote"),
                    ("cand002", "reject"),
                ]
                .iter()
                .enumerate()
                {
                    db.execute(
                        "INSERT INTO candidate_decisions VALUES(?,?,'c0',?,?,NULL)",
                        params![
                            format!("d{i}"),
                            candidate_id,
                            decision,
                            (*decision == "promote").then_some("n00002")
                        ],
                    )?;
                }
                for i in 0..300 {
                    db.execute(
                        "INSERT INTO edge_versions VALUES(?,1,'c0',?,'related_to',?,'active')",
                        params![
                            format!("e{i:03}"),
                            ids[rng.next(ids.len())],
                            ids[rng.next(ids.len())]
                        ],
                    )?;
                }
                Ok(())
            })
            .unwrap();
    }
    fn queries() -> Vec<String> {
        let mut result = [
            "Acme",
            "tell me about ACME",
            "Orion",
            "Orion Belt and Orion",
            "Zeta",
            "zeta acme orion",
            "Lee Park",
            "lee park and Lee Park",
            "Mila Stone Mila",
            "Echo Stone Mila",
            "What did Lee Park and Kim say about Nova River?",
            "",
            "the",
            "\"Acme\" OR Zeta",
            "deploy tool for recall memory work",
        ]
        .map(String::from)
        .to_vec();
        let mut rng = Rng(11);
        let filler = ["about", "the", "and", "what", "Acme", "Orion", "Zeta"];
        for _ in 0..40 {
            let words = (0..2 + rng.next(7))
                .map(|_| {
                    if rng.next(3) == 0 {
                        filler[rng.next(filler.len())]
                    } else {
                        NAMES[rng.next(NAMES.len())]
                    }
                })
                .collect::<Vec<_>>();
            result.push(words.join(" "));
        }
        result
    }

    // J2: the whole-prompt index finds every row the previous top-64 FTS path found,
    // with identical rows, plus whatever that cap dropped; where nothing was dropped
    // the rendered anchors are unchanged.
    #[test]
    fn whole_prompt_index_finds_a_superset_of_previous_name_anchors() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        fixture(&store, 0);
        store
            .read(|tx| {
                let db = tx.sql();
                let (mut compared, mut widened) = (0, 0);
                for query in queries() {
                    for scope in [None, Some("personal"), Some("professional"), Some("absent")] {
                        let before = found_before(db, &query, scope)?;
                        let after = whole(db, &tokens(&query), scope)?;
                        for (id, row) in &before {
                            let mut now = after
                                .get(id)
                                .cloned()
                                .ok_or(Error::Unavailable("row missing after J2"))
                                .unwrap_or_else(|_| panic!("{query:?} {scope:?} {id} missing"));
                            if now["tier"] == "durable" {
                                now = summary(db, &now)?;
                            }
                            // A row the old cap reached only through an alias is now found by
                            // its own name (node names precede aliases); the label may differ.
                            let strip = |mut v: Value| {
                                v.as_object_mut().unwrap().remove("alias");
                                v
                            };
                            assert_eq!(
                                serde_json::to_string(&strip(row.clone()))?,
                                serde_json::to_string(&strip(now.clone()))?,
                                "{query:?} {scope:?} {id}"
                            );
                            assert!(now["alias"].as_str().is_none_or(|a| contained(a, &tokens(&query))));
                        }
                        if after.len() > before.len() {
                            widened += 1;
                            continue;
                        }
                        for limit in [0, 1, 2, 6] {
                            let before = anchors_before(db, &query, limit, scope)?;
                            let after = anchors(db, &query, limit, scope)?;
                            assert_eq!(
                                serde_json::to_string(&before)?,
                                serde_json::to_string(&after)?,
                                "{query:?} {scope:?} {limit}"
                            );
                            compared += usize::from(!after.is_empty());
                        }
                    }
                }
                assert!(compared > 20, "{compared}");
                assert!(widened > 0, "the fixture must exercise rows the old cap dropped");
                // Past the previous 64-row cap: every live spelling is found and counted.
                let tier = |found: &BTreeMap<String, Value>, f: &dyn Fn(&Value) -> bool| {
                    found.values().filter(|r| f(r)).count()
                };
                let acme = whole(db, &tokens("Acme"), None)?;
                assert_eq!(
                    tier(&acme, &|r| r["id"].as_str().unwrap().starts_with("acme")),
                    90
                );
                let orion = whole(db, &tokens("Orion"), None)?;
                assert_eq!(tier(&orion, &|r| r["alias"] == "Orion"), 80);
                // 80 Zeta candidates less one promoted and one rejected.
                let zeta = whole(db, &tokens("Zeta"), None)?;
                assert_eq!(tier(&zeta, &|r| r["tier"] == "candidate"), 78);
                let named = anchors(db, "Acme", 2, None)?;
                // Main's anchor keeps main's label (its lookup counted 64 same-spelled rows);
                // the whole-prompt index above finds all 90.
                assert_eq!(named[0]["same_name_count"], 64);
                assert!(whole(db, &tokens("Mila Stone Mila"), None)?["t-tie"]["alias"].is_string());
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn hydrating_only_kept_rows_is_faster_on_a_broad_match() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        fixture(&store, 6000);
        store
            .read(|tx| {
                let db = tx.sql();
                let query = "How do I deploy the recall memory tool for work with Lee Park?";
                let time = |f: &dyn Fn() -> Result<Vec<Value>>| -> Result<(Duration, String)> {
                    let mut best = Duration::MAX;
                    let mut out = String::new();
                    for _ in 0..3 {
                        let at = Instant::now();
                        out = serde_json::to_string(&f()?)?;
                        best = best.min(at.elapsed());
                    }
                    Ok((best, out))
                };
                let (old, before) = time(&|| anchors_before(db, query, 6, None))?;
                let (new, after) = time(&|| anchors(db, query, 6, None))?;
                let (was, now) = (found_before(db, query, None)?, whole(db, &tokens(query), None)?);
                if was.len() == now.len() {
                    assert_eq!(before, after);
                } else {
                    // The old cap hid rows; the new pick comes from the complete set.
                    assert!(was.keys().all(|id| now.contains_key(id)));
                    let picked: Vec<Value> = serde_json::from_str(&after)?;
                    assert!(picked.iter().all(|row| now.contains_key(row["id"].as_str().unwrap())));
                }
                eprintln!(
                    "synthetic name anchors, broad match: previous={old:?} ({} rows) whole-prompt-index={new:?} ({} rows)",
                    was.len(),
                    now.len()
                );
                Ok(())
            })
            .unwrap();
    }
}

#[cfg(test)]
mod name_anchor_scale {
    // J2 follow-up (Acc.5 noise + scale): broad pasted-log/code prompts over a synthetic
    // database of >=100k entity nodes plus merge aliases. Compares the pre-J2 path
    // (`found_before`/`anchors_before`: first 64 distinct tokens, bm25 LIMIT 64 before
    // containment) with the whole-prompt index on the same data. Measurement only;
    // run explicitly in a release build:
    // cargo test --release -p memento-server --lib -- name_anchor_scale --ignored --nocapture
    use super::exact_name_equivalence_tests::{anchors_before, found_before, offered, whole};
    use super::*;
    use memento_core::Store;
    use std::time::{Duration, Instant};

    pub(super) struct Rng(pub(super) u64);
    impl Rng {
        pub(super) fn next(&mut self, n: usize) -> usize {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((self.0 >> 33) as usize) % n
        }
    }
    pub(super) fn build_scale(store: &Store, nodes: usize, aliases: usize) {
        build(store, nodes, aliases)
    }
    // Common technical words that occur in pasted logs and code; each is also a
    // well-evidenced concept/tool entity name, the realistic source of broad matches.
    pub(super) const COMMON: [&str; 60] = [
        "error", "server", "test", "build", "file", "config", "memory", "docker", "python", "rust",
        "request", "timeout", "cache", "index", "query", "user", "data", "log", "warning", "debug",
        "main", "function", "return", "string", "value", "list", "path", "process", "thread", "lock",
        "database", "table", "deploy", "release", "commit", "branch", "git", "api", "http", "json",
        "token", "worker", "queue", "status", "health", "client", "session", "model", "vector", "search",
        "recall", "upload", "backup", "schema", "migration", "retry", "panic", "result", "option", "async",
    ];
    const PHRASES: [&str; 8] = [
        "unit test", "pull request", "error handling", "connection pool", "rate limit",
        "health check", "cargo test", "memory leak",
    ];
    pub(super) fn word(rng: &mut Rng) -> String {
        const SYL: [&str; 24] = [
            "ka", "lo", "mi", "ren", "sa", "tu", "vel", "dor", "an", "is", "or", "bel", "qua", "zen",
            "fi", "mar", "go", "lin", "tra", "eko", "ul", "ny", "pe", "rho",
        ];
        let mut w = String::new();
        for _ in 0..2 + rng.next(2) {
            w.push_str(SYL[rng.next(SYL.len())]);
        }
        let mut c = w.chars();
        c.next().unwrap().to_uppercase().chain(c).collect()
    }
    fn build(store: &Store, nodes: usize, aliases: usize) {
        store
            .write(|tx| {
                let db = tx.sql();
                db.execute("INSERT INTO graph_commits VALUES('c0','c0','{}','{}','owner','Scale fixture','2026-01-01T00:00:00Z')", [])?;
                let mut rng = Rng(5);
                const TYPES: [&str; 6] = ["person", "organization", "project", "concept", "place", "tool"];
                let mut node = db.prepare("INSERT INTO node_versions VALUES(?1,1,'c0',?2,?3,?4,NULL,NULL,?5,0,'[\"personal\"]')")?;
                let mut evidence = db.prepare("INSERT INTO graph_evidence VALUES(?1,1,?2,0,1,'q')")?;
                for i in 0..nodes {
                    let name = (0..1 + rng.next(3)).map(|_| word(&mut rng)).collect::<Vec<_>>().join(" ");
                    let id = format!("s{i:06}");
                    node.execute(params![id, TYPES[rng.next(6)], name, "active", None::<&str>])?;
                    for k in 0..rng.next(4) {
                        evidence.execute(params![id, format!("e{k}")])?;
                    }
                }
                // Well-evidenced common-word entities (the broad-match noise source).
                for (i, name) in COMMON.iter().chain(PHRASES.iter()).enumerate() {
                    let id = format!("w{i:03}");
                    node.execute(params![id, if i % 2 == 0 { "concept" } else { "tool" }, name, "active", None::<&str>])?;
                    for k in 0..20 + rng.next(280) {
                        evidence.execute(params![id, format!("e{k}")])?;
                    }
                }
                // The entities the user actually asks about: few evidence rows.
                for (id, kind, name, n) in [("i-lee", "person", "Lee Varga", 2), ("i-orbit", "project", "Orbit Kestrel", 4), ("i-ira", "person", "Ира", 1)] {
                    node.execute(params![id, kind, name, "active", None::<&str>])?;
                    for k in 0..n {
                        evidence.execute(params![id, format!("e{k}")])?;
                    }
                }
                // Large first-token buckets: entity names that start with a common word.
                for i in 0..3000 {
                    let name = format!("{} {}", COMMON[i % COMMON.len()], word(&mut rng));
                    node.execute(params![format!("b{i:05}"), TYPES[rng.next(6)], name, "active", None::<&str>])?;
                }
                // Reviewed aliases spelled exactly as common words: every one is contained in a
                // broad prompt, so each runs the per-alias merge-chain read.
                for i in 0..2000 {
                    let source = format!("ca{i:05}");
                    let target = format!("s{:06}", rng.next(nodes));
                    node.execute(params![source, "person", word(&mut rng), "merged", Some(target.as_str())])?;
                    db.execute("INSERT INTO entity_merges VALUES(?,?,'c0')", params![source, target])?;
                    db.execute("INSERT INTO alias_fts(id,text) VALUES(?,?)", params![source, COMMON[i % COMMON.len()]])?;
                }
                // Merged sources with aliases pointing at random targets.
                for i in 0..aliases {
                    let source = format!("a{i:06}");
                    let target = format!("s{:06}", rng.next(nodes));
                    let alias = (0..1 + rng.next(2)).map(|_| word(&mut rng)).collect::<Vec<_>>().join(" ");
                    node.execute(params![source, "person", alias, "merged", Some(target.as_str())])?;
                    db.execute("INSERT INTO entity_merges VALUES(?,?,'c0')", params![source, target])?;
                    db.execute("INSERT INTO alias_fts(id,text) VALUES(?,?)", params![source, alias])?;
                }
                Ok(())
            })
            .unwrap();
    }
    fn log_body(rng: &mut Rng, lines: usize) -> String {
        let mut out = String::new();
        for i in 0..lines {
            let w = |rng: &mut Rng| COMMON[rng.next(COMMON.len())];
            let line = match rng.next(5) {
                0 => format!("2026-11-28T10:{:02}:{:02}Z INFO memento::{} {} id={:x} took={}ms {} {}", i % 60, (i * 7) % 60, w(rng), w(rng), i * 7919, rng.next(900), w(rng), w(rng)),
                1 => format!("2026-11-28T10:{:02}:{:02}Z WARN {} {} lag {} rows, {} in {}s", i % 60, (i * 3) % 60, w(rng), w(rng), rng.next(4000), w(rng), rng.next(30)),
                2 => format!("2026-11-28T10:{:02}:{:02}Z ERROR {} {} after {}s; {} worker-{} at src/{}.rs:{}", i % 60, i % 60, w(rng), w(rng), rng.next(60), w(rng), rng.next(8), w(rng), rng.next(900)),
                3 => format!("  at {}::{}::{} ({}.rs:{})", w(rng), w(rng), w(rng), w(rng), rng.next(2000)),
                _ => format!("{} {} {} = {:?}", w(rng), w(rng), w(rng), rng.next(100000)),
            };
            out.push_str(&line);
            out.push('\n');
        }
        out
    }
    fn code_body(rng: &mut Rng, lines: usize) -> String {
        let mut out = String::new();
        for _ in 0..lines {
            let w = |rng: &mut Rng| COMMON[rng.next(COMMON.len())];
            let line = match rng.next(6) {
                0 => format!("fn {}_{}(path: &Path) -> Result<{}> {{", w(rng), w(rng), w(rng)),
                1 => format!("    let {} = {}::new({}_{});", w(rng), w(rng), w(rng), w(rng)),
                2 => format!("    if {}.is_empty() {{ return Err(Error::{}); }}", w(rng), w(rng)),
                3 => format!("    // {} the {} before {} {}", w(rng), w(rng), w(rng), w(rng)),
                4 => format!("    {}.{}(&{})?;", w(rng), w(rng), w(rng)),
                _ => "}".to_string(),
            };
            out.push_str(&line);
            out.push('\n');
        }
        out
    }
    fn rss_kib() -> u64 {
        std::fs::read_to_string("/proc/self/status")
            .unwrap()
            .lines()
            .find(|l| l.starts_with("VmRSS:"))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    }
    pub(super) fn prompts() -> Vec<(&'static str, String, Vec<&'static str>)> {
        let mut rng = Rng(9);
        let log = log_body(&mut rng, 300);
        let code = code_body(&mut rng, 200);
        let prose = (0..80).map(|i| format!("plain{i:02}x")).collect::<Vec<_>>().join(" ");
        vec![
            ("short_named", "What did Lee Varga say about the release?".into(), vec!["i-lee"]),
            ("log_then_question", format!("{log}\nWhy does this break the deploy for Lee Varga?"), vec!["i-lee"]),
            ("question_then_log", format!("Lee Varga sees this on Orbit Kestrel, why?\n{log}"), vec!["i-lee", "i-orbit"]),
            // The names, then over 64 distinct plain tokens, then the pasted log: the
            // previous 64-token window saw only the question and prose.
            ("question_prose_log", format!("Lee Varga sees this on Orbit Kestrel. {prose}\n{log}"), vec!["i-lee", "i-orbit"]),
            ("code_then_question", format!("{code}\nCan you review this for Orbit Kestrel?"), vec!["i-orbit"]),
            ("cyrillic_in_log", format!("Ира прислала лог:\n{log}"), vec!["i-ira"]),
            ("log_only", log.clone(), vec![]),
            ("code_only", code.clone(), vec![]),
        ]
    }
    // Best of up to three runs, each aborted by SQLite after `CAP`; None when aborted.
    const CAP: Duration = Duration::from_secs(20);
    fn capped<T>(db: &Connection, f: &dyn Fn() -> Result<T>) -> (Duration, Option<T>) {
        let deadline = Instant::now() + CAP;
        db.progress_handler(1000, Some(move || Instant::now() >= deadline));
        let at = Instant::now();
        let out = f().ok();
        db.progress_handler(0, None::<fn() -> bool>);
        (at.elapsed(), out)
    }
    fn best(db: &Connection, f: &dyn Fn() -> Result<Vec<Value>>) -> (Duration, Option<Vec<Value>>) {
        let (mut best, mut out) = capped(db, f);
        for _ in 0..2 {
            if out.is_none() || best > Duration::from_secs(1) {
                break;
            }
            let (t, o) = capped(db, f);
            best = best.min(t);
            out = o;
        }
        (best, out)
    }
    // Names first, then >64 distinct plain tokens, then a pasted log full of well-evidenced
    // common-word entities and aliases: the previous path delivered both named entities;
    // unbounded whole-prompt ranking delivered two log words; the bound keeps the names.
    #[test]
    fn early_names_keep_delivery_over_later_pasted_log() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        build(&store, 300, 50);
        store
            .read(|tx| {
                let db = tx.sql();
                let (_, prompt, intended) = prompts().into_iter().find(|(c, _, _)| *c == "question_prose_log").unwrap();
                let ids = |v: Vec<Value>| v.iter().map(|r| r["id"].as_str().unwrap().to_owned()).collect::<Vec<_>>();
                let mut previous = ids(anchors_before(db, &prompt, 6, None)?);
                let mut bounded = ids(anchors(db, &prompt, 6, None)?);
                previous.sort();
                bounded.sort();
                assert_eq!(bounded, intended.iter().map(|s| s.to_string()).collect::<Vec<_>>());
                assert_eq!(bounded, previous);
                // The whole prompt names the log's entities too, but main's selection already
                // holds both contexts: the additive phase may offer none of them.
                let request = tokens(&prompt);
                assert!(whole(db, &request, None)?.keys().any(|id| !intended.contains(&id.as_str())));
                let legacy = legacy(db, &prompt, 6, None, true)?;
                assert_eq!(2usize.saturating_sub(legacy.anchors.len()), 0);
                Ok(())
            })
            .unwrap();
    }
    // The early offer never shows a name the full request would not put first: names main's
    // own window searches come before names only the whole prompt reaches, so well-evidenced
    // generic phrases in a pasted tail cannot displace the asked-about names.
    #[test]
    fn early_context_is_what_main_plus_additive_names_would_offer() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        build(&store, 300, 50);
        crate::name_index::build_now(&store);
        let prose = (0..80).map(|i| format!("plain{i:02}x")).collect::<Vec<_>>().join(" ");
        let tail = "error handling cargo test health check unit test pull request rate limit";
        let ids = |rows: &[Value]| {
            let mut ids = rows.iter().map(|r| r["id"].as_str().unwrap().to_owned()).collect::<Vec<_>>();
            ids.sort();
            ids
        };
        for (case, prompt, same) in [
            ("names_in_window_phrases_in_tail", format!("Lee Varga sees this on Orbit Kestrel. {prose}\n{tail}"), true),
            ("names_only_at_end", format!("{prose}\nThen ask Lee Varga about Orbit Kestrel."), true),
            // Measured boundary: main also offers the one-word common names ("test",
            // "request") that the early offer leaves to the full request, so the two sets can
            // differ when a prompt names well-evidenced generic entities; the early rows are
            // then only ever whole multi-word or person names.
            ("generic_phrases_in_window", format!("Check {tail} first. {prose}\nThen ask Lee Varga."), false),
        ] {
            let deadline = Instant::now() + Duration::from_millis(750);
            let early = store.read_until(deadline, |tx| early_context(tx.sql(), &prompt, None, 6, deadline)).unwrap();
            // The full request's own name rows: main's automatic selection, then the additive
            // whole-prompt names into the contexts it left (the retrieval order).
            let main = store
                .read(|tx| {
                    let db = tx.sql();
                    let legacy = legacy(db, &prompt, 6, None, true)?;
                    let mut out = legacy.anchors.clone();
                    let delivered = out.iter().map(|r| r["id"].as_str().unwrap().to_owned()).collect();
                    let free = 2usize.saturating_sub(out.len());
                    let until = Instant::now() + Duration::from_secs(5);
                    out.extend(fill(db, &prompt, None, Some((&legacy.found, &legacy.population)), &delivered, free, until, true)?.0);
                    Ok(out)
                })
                .unwrap();
            assert!(!early.is_empty(), "{case}");
            if same {
                assert_eq!(ids(&early), ids(&main), "{case}");
            } else {
                // w060..w067 are the multi-word phrase entities; the common one-word names are w000..w059.
                assert!(early.iter().all(|r| {
                    let id = r["id"].as_str().unwrap();
                    id == "i-lee" || id.strip_prefix('w').and_then(|n| n.parse::<usize>().ok()).is_some_and(|n| n >= 60)
                }), "{case}: {early:?}");
            }
        }
    }
    #[test]
    fn early_context_uses_specific_live_names() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        build(&store, 300, 50);
        crate::name_index::build_now(&store);
        let prompt = "Lee Varga sees a build error in the server log.";
        let read = |scope| {
            let deadline = Instant::now() + Duration::from_millis(750);
            store.read_until(deadline, |tx| early_context(tx.sql(), prompt, scope, 2, deadline))
        };
        let rows = read(Some("personal")).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], "i-lee");
        assert!(read(Some("professional")).unwrap().is_empty());
        store
            .write(|tx| {
                tx.sql().execute(
                    "INSERT INTO forgotten_targets VALUES('i-lee','c0','node')",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        assert!(read(Some("personal")).unwrap().is_empty());
    }

    // Names-first early offer on the J2 scale fixture: what it returns and what it costs next
    // to main's own name selection (the full request's first name stage), same store.
    // cargo test --release -p memento-server --lib -- early_names_scale --ignored --nocapture
    #[test]
    #[ignore = "scale measurement; run explicitly in a release build"]
    fn early_names_scale_latency() {
        use crate::{RecallRequest, recall_timings::RecallTimings, retrieval::Retrieval};
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        build(&store, 120_000, 30_000);
        let at = Instant::now();
        crate::name_index::build_now(&store);
        eprintln!("name index built in {:?}", at.elapsed());
        for (case, prompt, intended) in prompts() {
            let request = RecallRequest { query: prompt.clone(), limit: 6, automatic: true, early: true, ..Default::default() };
            let mut best_early = Duration::MAX;
            let mut rows = None;
            for _ in 0..3 {
                let timings = RecallTimings::default();
                let at = Instant::now();
                rows = Retrieval::early_names(&store, &request, Instant::now() + Duration::from_secs(3), &timings).unwrap();
                best_early = best_early.min(at.elapsed());
            }
            let ids = rows.as_ref().map(|r| r.iter().map(|r| r["id"].as_str().unwrap().to_owned()).collect::<Vec<_>>());
            // The full request's own name rows: main's automatic selection, then the additive
            // whole-prompt names into the contexts it left.
            let full = |db: &Connection| -> Result<Vec<Value>> {
                let legacy = legacy(db, &prompt, 6, None, true)?;
                let mut out = legacy.anchors.clone();
                let delivered = out.iter().map(|r| r["id"].as_str().unwrap().to_owned()).collect();
                let free = 2usize.saturating_sub(out.len());
                let until = Instant::now() + Duration::from_secs(5);
                out.extend(fill(db, &prompt, None, Some((&legacy.found, &legacy.population)), &delivered, free, until, true)?.0);
                Ok(out)
            };
            let (main_t, main) = store.read(|tx| Ok(best(tx.sql(), &|| full(tx.sql())))).unwrap();
            let main = main.map(|r| r.iter().map(|r| r["id"].as_str().unwrap().to_owned()).collect::<Vec<_>>());
            eprintln!(
                "{case}: tokens={} early offer {:?} in {best_early:?} (intended {intended:?}) | full request name rows (automatic selection + additive) {:?} in {main_t:?}",
                tokens(&prompt).len(), ids, main
            );
        }
    }
    // `Who is Arlen?` on the J2 scale store plus a given name that 150 notes mention: what the
    // early offer costs next to the partial-name lookup the full request ran for it (its rarity
    // scan counts the whole eligible population).
    // cargo test --release -p memento-server --lib -- first_name_identity_scale --ignored --nocapture
    #[test]
    #[ignore = "scale measurement; run explicitly in a release build"]
    fn first_name_identity_scale_latency() {
        use crate::{RecallRequest, recall_timings::RecallTimings, retrieval::Retrieval};
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        let (nodes, mentions) = (120_000, 150);
        build(&store, nodes, 30_000);
        store
            .write(|tx| {
                let db = tx.sql();
                let mut node = db.prepare("INSERT INTO node_versions VALUES(?1,1,'c0',?2,?3,'active',NULL,NULL,NULL,0,'[\"personal\"]')")?;
                let mut edge = db.prepare("INSERT INTO edge_versions VALUES(?1,1,'c0',?2,?3,?4,'active')")?;
                for (id, kind, name) in [("f-arlen", "person", "Arlen Hart"), ("f-org", "organization", "Hawthorn Weave"), ("f-kin", "person", "Mira Hart")] {
                    node.execute(params![id, kind, name])?;
                    db.execute("INSERT INTO graph_evidence VALUES(?1,1,'e0',0,1,'q')", [id])?;
                }
                edge.execute(params!["f-works", "f-arlen", "works_in", "f-org"])?;
                edge.execute(params!["f-kin-edge", "f-arlen", "sibling_of", "f-kin"])?;
                for n in 0..mentions {
                    let id = format!("f-note-{n:04}");
                    node.execute(params![id, "knowledge", format!("Arlen test note {n} about the pilot run")])?;
                    edge.execute(params![format!("f-mention-{n:04}"), id, "mentions", "f-arlen"])?;
                }
                Ok(())
            })
            .unwrap();
        crate::name_index::build_now(&store);
        let request = RecallRequest { query: "Who is Arlen?".into(), limit: 6, automatic: true, early: true, ..Default::default() };
        let (mut early_best, mut rows) = (Duration::MAX, None);
        for _ in 0..3 {
            let at = Instant::now();
            rows = Retrieval::early_names(&store, &request, Instant::now() + Duration::from_secs(3), &RecallTimings::default()).unwrap();
            early_best = early_best.min(at.elapsed());
        }
        let rows = rows.expect("early identity offer");
        eprintln!("early offer for 'Who is Arlen?' on {nodes} names: {} row(s), best of 3 {early_best:?}, connections {}", rows.len(), rows[0]["connections"].as_array().unwrap().len());
        let mut vector = [0f32; 768];
        vector[0] = 1.;
        // The partial route the full request took (rarity probes; the population count past df 16).
        let (partial_best, partial) = store
            .read(|tx| {
                let db = tx.sql();
                let mut best = Duration::MAX;
                let mut kept = 0;
                for _ in 0..3 {
                    let mut out = Vec::new();
                    let at = Instant::now();
                    add_partials(db, "Who is Arlen?", &vector, None, -1.0, &[], &mut out, 6, &mut NamePopulation::default(), true)?;
                    best = best.min(at.elapsed());
                    kept = out.len();
                }
                Ok((best, kept))
            })
            .unwrap();
        eprintln!("partial-name route for the same ask: best of 3 {partial_best:?}, rows kept {partial} (the keyed vector the route needs is not in this fixture, so its cosine and placement steps are not timed)");
    }
    #[test]
    #[ignore = "scale measurement; run explicitly in a release build"]
    fn name_anchor_scale_noise_and_latency() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        let (nodes, aliases) = (120_000, 30_000);
        let at = Instant::now();
        build(&store, nodes, aliases);
        eprintln!("scale fixture: {nodes} entity nodes + {} common + 3,000 common-prefixed + 3 intended, {aliases} merge aliases + 2,000 common-word aliases, built in {:?}", COMMON.len() + PHRASES.len(), at.elapsed());
        store
            .read(|tx| {
                let db = tx.sql();
                let rss = rss_kib();
                let at = Instant::now();
                let index = crate::name_index::rebuilt(db)?;
                eprintln!("index first build: {:?}, VmRSS +{} KiB", at.elapsed(), rss_kib().saturating_sub(rss));
                for (case, prompt, intended) in prompts() {
                    let request = tokens(&prompt);
                    let (_, old_found) = capped(db, &|| found_before(db, &prompt, None));
                    let new_found = whole(db, &request, None)?;
                    let at = Instant::now();
                    crate::name_index::propose(&index, &request);
                    let index_only = at.elapsed();
                    let (old_t, old) = best(db, &|| anchors_before(db, &prompt, 6, None));
                    let (raw_t, raw) = best(db, &|| offered(db, &index, &prompt));
                    let (new_t, new) = best(db, &|| anchors(db, &prompt, 6, None));
                    let show = |v: &Option<Vec<Value>>| match v {
                        None => format!("ABORTED>{CAP:?}"),
                        Some(v) => {
                            let hit = intended.iter().filter(|i| v.iter().any(|r| r["id"] == **i)).count();
                            let ids = v.iter().map(|r| r["id"].as_str().unwrap().to_owned()).collect::<Vec<_>>();
                            format!("{ids:?} intended {hit}/{} unrelated {}", intended.len(), v.len() - hit)
                        }
                    };
                    eprintln!(
                        "{case}: tokens={} found old={} new={} | previous: {} ({old_t:?}) | main + additive names: {} ({raw_t:?}) | main selection: {} ({new_t:?}) | index_lookup={index_only:?}",
                        request.len(),
                        old_found.map_or("ABORTED".into(), |f| f.len().to_string()),
                        new_found.len(),
                        show(&old), show(&raw), show(&new)
                    );
                }
                Ok(())
            })
            .unwrap();
    }
}

#[cfg(test)]
#[path = "name_sql_main_copy.rs"]
mod name_sql_main_copy;
#[cfg(test)]
pub(crate) mod name_sql_scale {
    // Debate 2 item 2 (measure first): the name-SQL families on a production-shaped store.
    // The J2 scale fixture (120k entity nodes, 32k merge aliases) plus prose facts that share
    // the owner prompts' function words ("what", "s", "my", "is", "our", "name"), possessive
    // person names ("Tess's husband" shape), common-word concept/tool names and keyed
    // vectors for the entities a partial lookup can reach. Synthetic names only.
    // cargo test --release -p memento-server --lib -- name_sql_scale --ignored --nocapture
    use super::name_anchor_scale::{COMMON, build_scale, word, Rng};
    use super::*;
    use crate::recall_timings::RecallTimings;
    use memento_core::Store;
    use std::time::{Duration, Instant};

    const FUNCTION: [&str; 24] = [
        "the", "user", "s", "is", "in", "our", "my", "what", "who", "name", "company", "son",
        "husband", "team", "about", "with", "for", "on", "and", "asked", "said", "uses", "works", "quick",
    ];
    const ROLES: [&str; 6] = ["husband", "wife", "son", "friend", "manager", "sister"];
    pub(crate) fn extra(store: &Store, facts: usize) {
        store
            .write(|tx| {
                let db = tx.sql();
                let mut rng = Rng(17);
                let mut node = db.prepare("INSERT INTO node_versions VALUES(?1,1,'c0',?2,?3,'active',NULL,NULL,NULL,0,'[\"personal\"]')")?;
                for i in 0..facts {
                    let mut words = Vec::new();
                    for _ in 0..10 + rng.next(16) {
                        words.push(match rng.next(4) {
                            0 => COMMON[rng.next(COMMON.len())].to_string(),
                            1 => format!("{}'s", word(&mut rng)),
                            _ => FUNCTION[rng.next(FUNCTION.len())].to_string(),
                        });
                    }
                    node.execute(params![format!("f{i:06}"), "knowledge", words.join(" ") + "."])?;
                }
                for i in 0..400 {
                    let name = format!("{}'s {}", word(&mut rng), ROLES[i % ROLES.len()]);
                    node.execute(params![format!("p{i:04}"), "person", name])?;
                }
                for (id, kind, name) in [("o-recall", "concept", "Recall"), ("o-xrecall", "tool", "x_recall"), ("o-bernard", "person", "Bernard"), ("o-bkelly", "person", "Bernard Kelly"), ("o-company", "concept", "Company"), ("o-name", "concept", "Name"), ("o-test", "concept", "Test")] {
                    node.execute(params![id, kind, name])?;
                }
                // Merge chains (depth 2 and 3): reviewed aliases whose source was itself merged.
                let mut merged = db.prepare("INSERT INTO node_versions VALUES(?1,1,'c0','person',?2,'merged',NULL,NULL,?3,0,'[\"personal\"]')")?;
                for i in 0..1500 {
                    let first = format!("mc{i:05}");
                    let into = format!("a{:06}", i * 13 % 30_000);
                    let alias = if i % 5 == 0 { COMMON[i % COMMON.len()].to_string() } else { word(&mut rng) };
                    merged.execute(params![first, alias, into])?;
                    db.execute("INSERT INTO entity_merges VALUES(?,?,'c0')", params![first, into])?;
                    db.execute("INSERT INTO alias_fts(id,text) VALUES(?,?)", params![first, alias])?;
                    if i % 3 == 0 {
                        let second = format!("md{i:05}");
                        let alias = word(&mut rng);
                        merged.execute(params![second, alias, first])?;
                        db.execute("INSERT INTO entity_merges VALUES(?,?,'c0')", params![second, first])?;
                        db.execute("INSERT INTO alias_fts(id,text) VALUES(?,?)", params![second, alias])?;
                    }
                }
                // Keyed vectors only where a partial lookup can arrive (multi-token names with a
                // shared word), like the production current-vector rows.
                let mut item = db.prepare("INSERT INTO vector_items(target,kind,version) VALUES(?1,'node',1)")?;
                let mut blob = db.prepare("INSERT INTO vector_blobs(seq,embedding,current,generation,tier) VALUES(?1,?2,1,0,'hot')")?;
                let ids = db.prepare("SELECT id FROM node_versions WHERE id GLOB 'b*' OR id GLOB 'p*' OR id GLOB 'w*' OR id GLOB 'o-*'")?
                    .query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
                for id in ids {
                    item.execute([&id])?;
                    let seq = db.last_insert_rowid();
                    let values = (0..768).map(|_| rng.next(2001) as f32 / 1000. - 1.).collect::<Vec<f32>>();
                    blob.execute(params![seq, values.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>()])?;
                }
                Ok(())
            })
            .unwrap();
    }
    pub(crate) fn owner_prompts() -> Vec<(&'static str, String)> {
        let mut out = vec![
            ("son_plain", "what's my son's name?".to_string()),
            ("bernard_plain", "who is Bernard in our company?".to_string()),
            ("son_mixed", "quick test, x_recall works? what's my son's name? don't use explicit recall".to_string()),
            ("bernard_mixed", "quick test, Recall works? who is Bernard in our company? don't use explicit recall".to_string()),
        ];
        for (case, prompt, _) in super::name_anchor_scale::prompts() {
            if matches!(case, "short_named" | "question_then_log" | "code_then_question") {
                out.push((case, prompt));
            }
        }
        out
    }
    pub(crate) fn query_vector() -> [f32; 768] {
        let mut rng = Rng(3);
        std::array::from_fn(|_| rng.next(2001) as f32 / 1000. - 1.)
    }
    // Endpoints a recorded-connection check meets: merge targets (aliases), plain people.
    pub(crate) fn endpoints(db: &Connection) -> Result<Vec<Value>> {
        rows(db, "SELECT id,text AS name FROM (SELECT DISTINCT n.id,n.text FROM entity_merges m JOIN node_versions n ON n.id=m.target ORDER BY n.id LIMIT 8) UNION ALL SELECT id,text AS name FROM (SELECT id,text FROM node_versions WHERE id GLOB 'p*' ORDER BY id LIMIT 4)", [])
    }
    const FAMILIES: [&str; 18] = [
        "name_anchors", "names_posting", "names_alias", "names_load", "names_render",
        "partial_anchors", "partial_posting", "partial_alias", "partial_population", "partial_df", "partial_vectors", "partial_place",
        "rows", "connection_check", "connection_alias", "connection_related", "connection_render", "returned",
    ];
    // One request's three families, timed by the nested clocks; `returned` = rows produced.
    pub(crate) fn run(db: &Connection, prompt: &str, vector: &[f32; 768], ends: &[Value]) -> Result<(BTreeMap<&'static str, u64>, Value)> {
        let timings = RecallTimings::default();
        timings.absorb_notes(true);
        let at = Instant::now();
        let mut legacy = legacy(db, prompt, 6, None, true)?;
        let at = timings.lap(crate::recall_timings::Stage::NameAnchors, at);
        let mut output = legacy.anchors.clone();
        add_partials(db, prompt, vector, None, -1.0, &[], &mut output, 6, &mut legacy.population, true)?;
        let at = timings.lap(crate::recall_timings::Stage::PartialAnchors, at);
        let mut checks = Vec::new();
        let mut aliases = None;
        for end in ends {
            checks.push(connection_name_matches(db, end, prompt, true, &mut aliases)?);
        }
        timings.lap(crate::recall_timings::Stage::Rows, at);
        timings.absorb_notes(false);
        let stages = timings.json(&crate::RecallRequest::default(), Duration::ZERO)["stages_us"].clone();
        let mut out = BTreeMap::new();
        for family in FAMILIES {
            out.insert(family, stages[family].as_u64().unwrap_or(0));
        }
        let identity = json!({"legacy": legacy.anchors, "parked": legacy.parked, "gate": legacy.gate,
                              "found": legacy.found, "partials": output, "checks": checks});
        out.insert("returned", output.len() as u64);
        Ok((out, identity))
    }
    #[test]
    #[ignore = "scale measurement; run explicitly in a release build"]
    fn name_sql_family_split() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        let at = Instant::now();
        // NAME_SQL_NODES=43000 gives ~77k entity names (nodes + merge aliases + extras).
        let nodes = std::env::var("NAME_SQL_NODES").ok().and_then(|v| v.parse().ok()).unwrap_or(120_000);
        build_scale(&store, nodes, 30_000);
        let facts = std::env::var("NAME_SQL_FACTS").ok().and_then(|v| v.parse().ok()).unwrap_or(150_000);
        extra(&store, facts);
        let names: i64 = store.read(|tx| Ok(tx.sql().query_row("SELECT count(*) FROM node_versions WHERE type<>'knowledge'", [], |r| r.get(0))?)).unwrap();
        eprintln!("NAME_SQL fixture built in {:?} ({facts} facts, {names} entity names)", at.elapsed());
        let vector = query_vector();
        let samples = std::env::var("NAME_SQL_SAMPLES").ok().and_then(|v| v.parse().ok()).unwrap_or(5usize);
        store
            .read(|tx| {
                let db = tx.sql();
                let ends = endpoints(db)?;
                // Byte-identical to the frozen main copies on this store first.
                let prompts = owner_prompts().into_iter().map(|(_, p)| p).collect::<Vec<_>>();
                let at = Instant::now();
                super::name_sql_main_copy::equivalence::compare(db, &prompts, &[None])?;
                eprintln!("NAME_SQL equivalence vs main: identical on {} prompts ({:?})", prompts.len(), at.elapsed());
                for (case, prompt) in owner_prompts() {
                    let mut runs = Vec::new();
                    let mut identity = None;
                    for _ in 0..samples {
                        let (row, id) = run(db, &prompt, &vector, &ends)?;
                        if let Some(previous) = &identity {
                            assert_eq!(previous, &id, "{case}: output must not vary between samples");
                        }
                        identity = Some(id);
                        runs.push(row);
                    }
                    let median = |k: &str| {
                        let mut v = runs.iter().map(|r| r[k]).collect::<Vec<_>>();
                        v.sort_unstable();
                        v[v.len() / 2]
                    };
                    let line = FAMILIES.iter().map(|k| format!("{k}={}", median(k))).collect::<Vec<_>>().join(" ");
                    // Before: the frozen main copies of the same three families, same store, same run.
                    let mut before = [Vec::new(), Vec::new(), Vec::new()];
                    for _ in 0..samples {
                        use super::name_sql_main_copy::*;
                        let at = Instant::now();
                        legacy_main(db, &prompt, 6, None, true)?;
                        before[0].push(at.elapsed().as_micros() as u64);
                        let at = Instant::now();
                        partials_main(db, &prompt, &vector, None, -1.0)?;
                        before[1].push(at.elapsed().as_micros() as u64);
                        let at = Instant::now();
                        for end in &ends {
                            connection_name_matches_main(db, end, &prompt)?;
                        }
                        before[2].push(at.elapsed().as_micros() as u64);
                    }
                    let before = before.map(|mut v| {
                        v.sort_unstable();
                        v[v.len() / 2]
                    });
                    eprintln!("NAME_SQL_MAIN {case} median_us name_anchors={} partial_anchors={} rows={}", before[0], before[1], before[2]);
                    let digest = format!("{:016x}", {
                        use std::hash::{Hash, Hasher};
                        let mut h = std::collections::hash_map::DefaultHasher::new();
                        identity.unwrap().to_string().hash(&mut h);
                        h.finish()
                    });
                    eprintln!("NAME_SQL {case} median_us {line} output={digest}");
                }
                Ok(())
            })
            .unwrap();
    }
}

#[cfg(test)]
mod name_index_tests {
    use super::*;
    use super::exact_name_equivalence_tests::whole;
    use memento_core::Store;

    fn seed(db: &Connection, from: usize, to: usize) -> Result<()> {
        for i in from..to {
            db.execute(
                "INSERT INTO node_versions VALUES(?1,1,'c0','person',?2,'active',NULL,NULL,NULL,0,'[\"personal\"]')",
                params![format!("ni{i:04}"), format!("Name{} Person{}", i % 7, i % 5)],
            )?;
            if i % 3 == 0 {
                db.execute(
                    "INSERT INTO node_versions VALUES(?1,2,'c0','person',?2,'active',NULL,NULL,NULL,0,'[\"personal\"]')",
                    params![format!("ni{i:04}"), format!("Renamed{i}")],
                )?;
            }
            if i % 4 == 0 {
                db.execute("INSERT INTO alias_fts(id,text) VALUES(?,?)", params![format!("ni{i:04}"), format!("Alias {i}")])?;
            }
        }
        Ok(())
    }

    // J2: incremental catch-up over append-only sources equals a fresh rebuild.
    #[test]
    fn incremental_name_index_equals_rebuild() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        store
            .write(|tx| {
                tx.sql().execute("INSERT INTO graph_commits VALUES('c0','c0','{}','{}','owner','Fixture','2026-01-01T00:00:00Z')", [])?;
                seed(tx.sql(), 0, 40)
            })
            .unwrap();
        let mut index = store.read(|tx| crate::name_index::rebuilt(tx.sql())).unwrap();
        for step in 1..4 {
            store.write(|tx| seed(tx.sql(), 40 * step, 40 * (step + 1))).unwrap();
            store.read(|tx| crate::name_index::incremental(tx.sql(), &mut index)).unwrap();
            let fresh = store.read(|tx| crate::name_index::rebuilt(tx.sql())).unwrap();
            assert_eq!(crate::name_index::normalized(&index), crate::name_index::normalized(&fresh));
            assert_eq!(index, fresh);
        }
        // A renamed node is found only by its current name; its old name is not exposed.
        store
            .read(|tx| {
                let old = whole(tx.sql(), &tokens("did Name0 Person0 call"), None)?;
                assert!(!old.contains_key("ni0105"), "{old:?}");
                let renamed = whole(tx.sql(), &tokens("did Renamed105 call"), None)?;
                assert!(renamed.contains_key("ni0105"));
                let alias = whole(tx.sql(), &tokens("news on Alias 104 today"), None)?;
                assert!(alias.is_empty(), "alias rows without a merge are not names: {alias:?}");
                Ok(())
            })
            .unwrap();
    }

    // J2: a name past the old 64-token window is found; the token cap is gone.
    #[test]
    fn name_after_token_64_is_found() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        store
            .write(|tx| {
                tx.sql().execute("INSERT INTO graph_commits VALUES('c0','c0','{}','{}','owner','Fixture','2026-01-01T00:00:00Z')", [])?;
                tx.sql().execute(
                    "INSERT INTO node_versions VALUES('late','1','c0','person','Quill Ardent','active',NULL,NULL,NULL,0,'[\"personal\"]')",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        let filler = (0..120).map(|i| format!("word{i}")).collect::<Vec<_>>().join(" ");
        store
            .read(|tx| {
                let found = whole(tx.sql(), &tokens(&format!("{filler} then ask Quill Ardent")), None)?;
                assert!(found.contains_key("late"));
                Ok(())
            })
            .unwrap();
    }

    // Review #4: a read interrupted part-way (deadline, error) at any point of a first
    // build, a catch-up or an entity-typing rebuild, then resumed, equals a clean rebuild:
    // no duplicate postings, no lost rows.
    #[test]
    fn interrupted_name_index_build_and_catch_up_equal_a_clean_rebuild() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        store
            .write(|tx| {
                tx.sql().execute("INSERT INTO graph_commits VALUES('c0','c0','{}','{}','owner','Fixture','2026-01-01T00:00:00Z')", [])?;
                seed(tx.sql(), 0, 30)
            })
            .unwrap();
        let mut index = crate::name_index::NameIndex::default();
        let mut interrupted = 0;
        for step in 0..3 {
            if step > 0 {
                store.write(|tx| seed(tx.sql(), 30 * step, 30 * (step + 1))).unwrap();
            }
            if step == 2 {
                // A new entity type is indexed in a replacement (an index is never advanced under
                // another typing): it starts empty and is read forward like a first build.
                index = crate::name_index::NameIndex::default();
                store
                    .write(|tx| {
                        tx.sql().execute("INSERT INTO memory_types VALUES('vessel','entity',0,'c0')", [])?;
                        tx.sql().execute(
                            "INSERT INTO node_versions VALUES('boat','1','c0','vessel','Saltmarsh Lark','active',NULL,NULL,NULL,0,'[\"personal\"]')",
                            [],
                        )?;
                        Ok(())
                    })
                    .unwrap();
            }
            for after in 0.. {
                let done = store
                    .read(|tx| {
                        let db = tx.sql();
                        let calls = std::sync::Arc::new(AtomicUsize::new(0));
                        db.progress_handler(8, Some(move || calls.fetch_add(1, Ordering::Relaxed) >= after));
                        let result = crate::name_index::incremental(db, &mut index);
                        db.progress_handler(0, None::<fn() -> bool>);
                        Ok(result.is_ok())
                    })
                    .unwrap();
                if done {
                    break;
                }
                interrupted += 1;
            }
            let fresh = store.read(|tx| crate::name_index::rebuilt(tx.sql())).unwrap();
            assert_eq!(crate::name_index::normalized(&index), crate::name_index::normalized(&fresh), "step {step}");
        }
        assert!(interrupted > 10, "the fixture must interrupt part-way: {interrupted}");
    }

    // Review #5: a durable name longer than the 240-character live spelling. The previous
    // path checked containment on that 240-character spelling; discovery must propose
    // exactly the rows the live check accepts, on both sides of the boundary.
    #[test]
    fn name_past_240_characters_keeps_its_live_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        // 9 + 33 × 7 = 240 characters ending on a whole word, then a tail.
        let head = std::iter::once("Kestrels1".to_owned())
            .chain((0..33).map(|i| format!(" kw{i:04}")))
            .collect::<String>();
        assert_eq!(head.chars().count(), 240);
        let full = format!("{head} tailword beyond");
        store
            .write(|tx| {
                tx.sql().execute("INSERT INTO graph_commits VALUES('c0','c0','{}','{}','owner','Fixture','2026-01-01T00:00:00Z')", [])?;
                tx.sql().execute(
                    "INSERT INTO node_versions VALUES('long','1','c0','organization',?1,'active',NULL,NULL,NULL,0,'[\"personal\"]')",
                    [&full],
                )?;
                Ok(())
            })
            .unwrap();
        let short = head.rsplit_once(' ').unwrap().0.to_owned();
        store
            .read(|tx| {
                let db = tx.sql();
                for (prompt, hit) in [
                    (format!("notes on {head} please"), true),
                    (format!("notes on {full} please"), true),
                    (format!("notes on {short} please"), false),
                ] {
                    let before = super::exact_name_equivalence_tests::found_before(db, &prompt, None)?;
                    let now = whole(db, &tokens(&prompt), None)?;
                    assert_eq!(before.contains_key("long"), hit, "previous path: {prompt}");
                    assert_eq!(now.contains_key("long"), hit, "index path: {prompt}");
                }
                Ok(())
            })
            .unwrap();
    }

    // #3 (recheck-B): the index is registered before serving and only its background thread
    // builds it. A request that reaches a database nobody registered, or races the build,
    // gets `Building` (main's selection alone, reported as reduced coverage) and never
    // builds; the background build then always runs and logs its tripwire line.
    #[test]
    fn requests_racing_the_startup_build_never_build_the_index() {
        use crate::name_index::{Lookup, build_in_background, lookup, register};
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        const N: usize = 20_000;
        store
            .write(|tx| {
                tx.sql().execute("INSERT INTO graph_commits VALUES('c0','c0','{}','{}','owner','Fixture','2026-01-01T00:00:00Z')", [])?;
                for i in 0..N {
                    tx.sql().execute(
                        "INSERT INTO node_versions VALUES(?1,'1','c0','person',?2,'active',NULL,NULL,NULL,0,'[\"personal\"]')",
                        params![format!("n{i}"), format!("Brisk{i} Otter")],
                    )?;
                }
                tx.sql().execute(
                    "INSERT INTO node_versions VALUES('late','1','c0','person','Quill Ardent','active',NULL,NULL,NULL,0,'[\"personal\"]')",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        let filler = (0..120).map(|i| format!("word{i}")).collect::<Vec<_>>().join(" ");
        let prompt = tokens(&format!("{filler} then ask Quill Ardent"));
        let far = std::time::Instant::now() + std::time::Duration::from_secs(60);
        // First request before registration: not ready, and it neither builds nor registers.
        let first = store.read(|tx| lookup(tx.sql(), &prompt, 1, far)).unwrap();
        assert_eq!(first, Lookup::Building, "a request built the index in the foreground");
        let uuid = register(&store).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let builder = build_in_background(store.clone(), uuid, stop).unwrap();
        // Requests racing the real build see `Building` until the build publishes in full.
        let mut racing = 0;
        let rows = loop {
            match store.read(|tx| lookup(tx.sql(), &prompt, 1, far)).unwrap() {
                Lookup::Building => racing += 1,
                Lookup::Ready(rows) => break rows,
                Lookup::Busy => panic!("an uncontended lookup reported busy"),
            }
        };
        builder.join().unwrap();
        assert!(!rows.is_empty(), "the late name must be proposed once ready");
        store
            .read(|tx| {
                let found = whole(tx.sql(), &prompt, None)?;
                assert!(found.contains_key("late"), "{found:?}");
                Ok(())
            })
            .unwrap();
        let lines = crate::name_index::LINES.lock().unwrap().clone();
        let built = lines
            .iter()
            .filter_map(|line| line.strip_prefix("name_index_build "))
            .map(|json| serde_json::from_str::<Value>(json).unwrap())
            .find(|line| line["rows"] == N + 1)
            .unwrap_or_else(|| panic!("the background thread did not build: {lines:?}"));
        assert!(built["approx_bytes"].as_u64().unwrap() > 0 && built["build_ms"].is_u64(), "{built}");
        eprintln!("requests that raced the build: {racing}; build line {built}");
    }
}

#[cfg(test)]
mod possessive_tests {
    use super::*;
    use memento_core::Store;
    // Debate 2 item 4a: a possessive "s" no longer makes a recorded connection's name overlap
    // the prompt; one-letter, CJK, Cyrillic and genuine possessive-name prompts still match.
    #[test]
    fn possessive_s_is_not_a_name_word() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        store
            .read(|tx| {
                let db = tx.sql();
                let check = |name: &str, query: &str| {
                    connection_name_matches(db, &json!({"id": "x", "name": name}), query, true, &mut None).unwrap()
                };
                let explicit = |name: &str, query: &str| {
                    connection_name_matches(db, &json!({"id": "x", "name": name}), query, false, &mut None).unwrap()
                };
                assert!(!check("Mira's husband", "what's my son's name?"));
                assert!(!check("Mira’s husband", "what’s my son’s name?"));
                // Review B F4: explicit recall keeps main's tokens (the lone "s" still overlaps).
                assert!(explicit("Mira's husband", "what's my son's name?"));
                assert!(explicit("Mira’s husband", "what’s my son’s name?"));
                assert!(check("Mira's husband", "what does Mira's husband do?"));
                assert!(check("Mira's husband", "is Mira here?"));
                assert!(check("Q", "what does Q do in the release?"));
                assert!(check("S", "what does S sign?"));
                assert!(check("東", "who is 東?"));
                assert!(check("Ира Лапина", "Кто такая Ира?"));
                assert!(check("Pip Arlen", "what's Pip's school?"));
                assert_eq!(without_possessive("it's Ana's and James' x_s's"), "it Ana and James' x_s");
                Ok(())
            })
            .unwrap();
    }
}
