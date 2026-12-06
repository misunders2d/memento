//! Query-aware attachments for automatic durable entity context.
use super::{contained, name_head, tokens};
use crate::records::rows;
use memento_ann::eligibility::{automatic_content, legacy_only, visible_sql};
use memento_core::Result;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

// Keep broad predicates from consuming the windows for recorded, specific links.
// Each range is an ordered walk of (src, rel) or (dst, rel), bounded before hydration.
const GENERIC: [&str; 3] = ["associated_with", "mentions", "related_to"];
static CANDIDATES: LazyLock<String> = LazyLock::new(|| {
    let mut windows = Vec::new();
    const SKIP_FOR_SPECIFIC: [&str; 4] = [GENERIC[0], GENERIC[1], GENERIC[2], "supersedes"];
    for (origin, endpoint, direction) in [("src", "dst", "out"), ("dst", "src", "in")] {
        let mut lower = None;
        for upper in SKIP_FOR_SPECIFIC.into_iter().map(Some).chain([None]) {
            let mut range = String::new();
            if let Some(lower) = lower {
                range.push_str(&format!(" AND e.rel>'{lower}'"));
            }
            if let Some(upper) = upper {
                range.push_str(&format!(" AND e.rel<'{upper}'"));
            }
            let scan = |predicate: &str, order: &str, limit| {
                format!(
                    "SELECT * FROM (SELECT e.id,e.version,e.{endpoint} AS target,e.rel,\
                     '{direction}' AS direction FROM edge_versions e INDEXED BY edge_{origin} \
                     WHERE e.{origin}=?2{predicate} ORDER BY e.rel {order},e.rowid {order} LIMIT {limit})"
                )
            };
            windows.push(scan(&range, "ASC", 16));
            if let Some(upper) = upper.filter(|rel| GENERIC.contains(rel)) {
                let predicate = format!(" AND e.rel='{upper}'");
                windows.push(scan(&predicate, "ASC", 16));
                windows.push(scan(&predicate, "DESC", 16));
            }
            lower = upper;
        }
    }
    format!(
        "WITH nearby AS MATERIALIZED ({}) \
         SELECT n.id,n.version,n.type,substr(n.text,1,480) AS one_line,\
         coalesce(s.importance,0.5) AS importance,\
         (n.type IN ('person','organization','project','concept','place','tool') \
           OR t.category='entity') IS TRUE AS entity,\
         a.rel AS relation,a.direction,a.id AS edge_id \
         FROM nearby a CROSS JOIN node_versions n ON n.id=a.target \
           AND n.version=(SELECT max(v.version) FROM node_versions v WHERE v.id=a.target) \
         LEFT JOIN node_stats s ON s.node_id=n.id LEFT JOIN memory_types t ON t.name=n.type \
         WHERE a.target<>?2 AND n.state='active' AND coalesce(t.sensitive,0)=0 \
           AND EXISTS(SELECT 1 FROM edge_versions e WHERE e.id=a.id AND e.version=a.version \
             AND e.state='active' AND e.version=(SELECT max(v.version) FROM edge_versions v WHERE v.id=a.id)) \
           AND NOT EXISTS(SELECT 1 FROM entity_merges e WHERE e.source=n.id) \
           AND NOT EXISTS(SELECT 1 FROM forgotten_targets f WHERE f.target=n.id OR f.target=a.id) \
           AND {} AND (?1 IS NULL OR EXISTS(SELECT 1 FROM json_each(n.scope) WHERE value=?1))",
        windows.join(" UNION ALL "),
        visible_sql("n.id"),
    )
});

struct Candidate {
    row: Value,
    matched: HashSet<String>,
    entity: bool,
    rank: (bool, usize, u8),
}

pub(super) fn append(
    db: &Connection,
    item: &Value,
    scope: Option<&str>,
    request: &[String],
    picked: &mut Vec<Value>,
) -> Result<()> {
    let id = item["id"].as_str().unwrap();
    let name = tokens(name_head(item["text"].as_str().unwrap()));
    let alias = tokens(name_head(item["alias"].as_str().unwrap_or("")));
    let terms: HashSet<_> = request
        .iter()
        .filter(|term| !name.contains(term) && !alias.contains(term) && !query_filler(term))
        .map(String::as_str)
        .collect();

    let mut candidates = Vec::new();
    let mut frequencies = HashMap::<String, usize>::new();
    let mut counted = HashSet::new();
    let mut edges = HashSet::new();
    for row in rows(db, &CANDIDATES, params![scope, id])? {
        let endpoint = row["id"].as_str().unwrap();
        if !edges.insert(row["edge_id"].as_str().unwrap().to_owned())
            || picked.iter().any(|selected| selected["id"] == endpoint)
        {
            continue;
        }
        let entity = row["entity"] == 1;
        let text = row["one_line"].as_str().unwrap();
        let kind = row["type"].as_str().unwrap();
        let low_signal =
            !entity && (!automatic_content(text) || matches!(kind, "media" | "experience"));
        let words = tokens(text);
        let relation = row["relation"].as_str().unwrap();
        let specific = !GENERIC.contains(&relation);
        let matched: HashSet<_> = words
            .iter()
            .cloned()
            .chain(tokens(relation))
            .filter(|term| terms.contains(term.as_str()))
            .collect();
        for term in &matched {
            if counted.insert((endpoint.to_owned(), term.clone())) {
                *frequencies.entry(term.clone()).or_default() += 1;
            }
        }
        let subject = (!name.is_empty() && words.starts_with(&name))
            || (!alias.is_empty() && words.starts_with(&alias));
        let head = name_head(text);
        let named = entity
            && tokens(head)
                .iter()
                .any(|word| terms.contains(word.as_str()))
            && contained(head, request);
        let structure = match (specific, entity, subject, low_signal) {
            (true, true, _, _) => 5,
            (true, false, _, false) => 4,
            (false, false, true, false) => 3,
            (false, true, _, _) => 2,
            (_, _, _, false) => 1,
            _ => 0,
        };
        candidates.push(Candidate {
            row,
            matched,
            entity,
            rank: (named, 0, structure),
        });
    }

    // Query terms and whole neighbor names precede predicate specificity.
    // Importance breaks ties between equally relevant records.
    for candidate in &mut candidates {
        candidate.rank.1 = candidate
            .matched
            .iter()
            .map(|term| 16 / frequencies[term].min(16))
            .sum();
    }
    let importance = |row: &Value| row["importance"].as_f64().unwrap_or(0.5);
    candidates.sort_by(|a, b| {
        b.rank
            .cmp(&a.rank)
            .then_with(|| importance(&b.row).total_cmp(&importance(&a.row)))
            .then_with(|| a.row["id"].as_str().cmp(&b.row["id"].as_str()))
            .then_with(|| (b.row["direction"] == "out").cmp(&(a.row["direction"] == "out")))
            .then_with(|| a.row["relation"].as_str().cmp(&b.row["relation"].as_str()))
            .then_with(|| a.row["edge_id"].as_str().cmp(&b.row["edge_id"].as_str()))
    });

    let mut seen = HashSet::new();
    for mut candidate in candidates {
        if picked.len() == 5 {
            break;
        }
        let row = &mut candidate.row;
        let endpoint = row["id"].as_str().unwrap();
        if !seen.insert(endpoint.to_owned())
            || legacy_only(db, endpoint, row["version"].as_i64().unwrap())?
        {
            continue;
        }
        let text = row["one_line"].as_str().unwrap();
        row["one_line"] = if candidate.entity {
            json!(text.chars().take(160).collect::<String>())
        } else {
            json!(preview(text, &candidate.matched))
        };
        picked.push(candidate.row);
    }
    Ok(())
}

pub(super) fn query_filler(term: &str) -> bool {
    matches!(
        term,
        "a" | "about"
            | "an"
            | "and"
            | "are"
            | "at"
            | "by"
            | "can"
            | "did"
            | "do"
            | "does"
            | "for"
            | "from"
            | "how"
            | "in"
            | "is"
            | "it"
            | "me"
            | "of"
            | "on"
            | "or"
            | "tell"
            | "that"
            | "the"
            | "this"
            | "to"
            | "was"
            | "were"
            | "what"
            | "when"
            | "where"
            | "which"
            | "who"
            | "with"
    )
}

// If only a later part of the assertion matches, start the rendered excerpt there.
fn preview(text: &str, matched: &HashSet<String>) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let prefix = text.chars().take(60).collect::<String>();
    if !matched.is_empty() && !tokens(&prefix).iter().any(|word| matched.contains(word)) {
        let mut start = 0;
        for word in text.split(' ') {
            if start >= prefix.len() && tokens(word).iter().any(|token| matched.contains(token)) {
                let excerpt = text[start..].chars().take(159).collect::<String>();
                return format!("…{excerpt}");
            }
            start += word.len() + 1;
        }
    }
    text.chars().take(160).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use memento_core::Store;
    use rusqlite::StatementStatus;

    #[test]
    fn shortlist_work_is_bounded_on_a_large_mentions_hub() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(root.path().join("data")).unwrap();
        let add_mentions = |start, end| {
            store.write(|tx| {
                tx.sql().execute(
                    "WITH RECURSIVE edges(i) AS (SELECT ?1 UNION ALL SELECT i+1 FROM edges WHERE i<?2)
                     INSERT INTO edge_versions
                     SELECT 'mention-'||i,1,'fixture','note','mentions','hub','active' FROM edges",
                    params![start, end],
                )?;
                Ok(())
            }).unwrap();
        };
        store.write(|tx| {
            let db = tx.sql();
            db.execute(
                "INSERT INTO node_versions VALUES
                   ('note',1,'fixture','knowledge','One synthetic note','active',NULL,NULL,NULL,0,'[]'),
                   ('tool',1,'fixture','tool','Fixture tool','active',NULL,NULL,NULL,0,'[]')",
                [],
            )?;
            db.execute(
                "INSERT INTO edge_versions VALUES('specific',1,'fixture','hub','uses','tool','active')",
                [],
            )?;
            Ok(())
        }).unwrap();
        let measure = || {
            store
                .read(|tx| {
                    let mut statement = tx.sql().prepare(&CANDIDATES)?;
                    let mut cursor = statement.query(params![Option::<&str>::None, "hub"])?;
                    let mut count = 0;
                    let mut specific = false;
                    while let Some(row) = cursor.next()? {
                        count += 1;
                        specific |= row.get::<_, String>("edge_id")? == "specific";
                    }
                    drop(cursor);
                    Ok((
                        count,
                        specific,
                        statement.get_status(StatementStatus::VmStep),
                    ))
                })
                .unwrap()
        };

        add_mentions(1, 200);
        let small = measure();
        add_mentions(201, 5000);
        let large = measure();
        assert_eq!((small.0, small.1), (33, true));
        assert_eq!((large.0, large.1), (33, true));
        assert!(
            large.2 <= small.2 + 200,
            "SQLite VM steps grew from {} to {}",
            small.2,
            large.2
        );
    }
}
