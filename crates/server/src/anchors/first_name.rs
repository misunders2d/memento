//! Narrow given-name identity ask (`Who is Arlen?`, bare `Arlen`): one canonical person with
//! their current recorded connections, from the name index's first-token bucket and the live
//! rules the exact-name rows use, without the partial lookup's rarity scan.
//!
//! A first-name match is only a name match: never a stored alias, never a merge, and never
//! confident while anything else could answer to the name. The offer stays one row or none;
//! on none the ordinary routes run unchanged.
use super::connections::query_filler;
use super::{ACTIVE_CANDIDATE, durable, live_nodes, name_head, quoted, summary, tokens, visible_node};
use crate::records::rows;
use memento_core::{Error, Result};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::time::Instant;

/// How many entity, alias or candidate rows carrying the token one probe reads. A probe that
/// fills it cannot show the name is unshared, so it ends the offer.
const PROBE: usize = 65;
/// The prefix every first-name row text starts with.
pub const LABEL: &str = "First-name match";

/// The only word of a narrow identity ask: the bare word, or the word after `who is` / `who
/// was` / `who's` / `tell me about` / `what do you know about` / `do you know`. English frames
/// only; any other sentence names nobody here.
fn given_name(query: &str) -> Option<String> {
    let words = tokens(query);
    let frames: [&[&str]; 7] = [
        &[],
        &["who", "is"],
        &["who", "was"],
        &["who", "s"],
        &["tell", "me", "about"],
        &["what", "do", "you", "know", "about"],
        &["do", "you", "know"],
    ];
    let word = frames.iter().find_map(|frame| {
        let rest = words.get(frame.len()..)?;
        (words.iter().zip(frame.iter()).all(|(word, part)| word == part) && rest.len() == 1).then(|| &rest[0])
    })?;
    (word.chars().count() >= 2 && !word.chars().all(|c| c.is_ascii_digit()) && !query_filler(word)).then(|| word.clone())
}

/// The single current person whose given name is the whole ask, as the row the exact-name
/// route would render for them (labelled a first-name match), or `None`.
pub fn identity(db: &Connection, query: &str, scope: Option<&str>, until: Instant) -> Result<Option<Value>> {
    let Some(word) = given_name(query) else { return Ok(None) };
    let expired = || (Instant::now() >= until).then_some(Error::Unavailable(memento_core::store::READ_DEADLINE));
    // Proposals; a name index that is not ready, or no name starting with the word, ends it.
    let crate::name_index::Lookup::Ready(proposed) = crate::name_index::first_token(db, &word, until)? else {
        return Ok(None);
    };
    let versions = proposed
        .iter()
        .filter(|(kind, _)| *kind == crate::name_index::Kind::Node)
        .map(|(_, rowid)| *rowid)
        .collect::<Vec<_>>();
    if versions.is_empty() {
        return Ok(None);
    }
    // Live, in this scope: whoever still starts with the word. Exactly one, a person of two or
    // more name words, of a type that is not sensitive.
    let bearers = live_nodes(db, &serde_json::to_string(&versions)?, scope)?
        .into_iter()
        .filter(|row| tokens(name_head(row["text"].as_str().unwrap_or(""))).first() == Some(&word))
        .collect::<Vec<_>>();
    let [person] = bearers.as_slice() else { return Ok(None) };
    if person["type"] != "person" || tokens(name_head(person["text"].as_str().unwrap_or(""))).len() < 2 {
        return Ok(None);
    }
    if db.query_row(
        "SELECT EXISTS(SELECT 1 FROM memory_types WHERE name=?1 AND sensitive=1)",
        [person["type"].as_str()],
        |r| r.get::<_, bool>(0),
    )? {
        return Ok(None);
    }
    if let Some(error) = expired() {
        return Err(error);
    }
    // Nothing else answers to the word, in any position of any visible name: no other entity
    // (namesake, other type, surname), no reviewed alias, no pending or parked candidate. A
    // probe that fills its read cannot prove it, so it declines too.
    let id = person["id"].as_str().unwrap_or("");
    let matched = quoted(&word);
    let shared = |texts: Vec<Value>, key: &str| {
        texts.len() >= PROBE
            || texts.iter().any(|row| tokens(name_head(row[key].as_str().unwrap_or(""))).contains(&word))
    };
    let entities = rows(
        db,
        &format!(
            "SELECT substr(n.text,1,240) AS text FROM node_fts JOIN node_versions n ON n.id=node_fts.id AND n.version=node_fts.version WHERE node_fts MATCH ?1 AND {} AND n.id<>?3 LIMIT {PROBE}",
            visible_node()
        ),
        params![matched, scope, id],
    )?;
    if shared(entities, "text") {
        return Ok(None);
    }
    let aliases = rows(
        db,
        &format!(
            "WITH RECURSIVE canonical(source,target,depth) AS (SELECT source,target,0 FROM entity_merges WHERE source IN (SELECT id FROM alias_fts WHERE alias_fts MATCH ?1) UNION ALL SELECT c.source,m.superseded_by,c.depth+1 FROM canonical c JOIN node_versions m ON m.id=c.target AND m.state IN ('merged','refined') AND m.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=m.id) WHERE m.superseded_by IS NOT NULL AND c.depth<64) SELECT alias_fts.text AS alias FROM alias_fts JOIN canonical a ON a.source=alias_fts.id JOIN node_versions n ON n.id=a.target WHERE alias_fts MATCH ?1 AND {} LIMIT {PROBE}",
            visible_node()
        ),
        params![matched, scope],
    )?;
    if shared(aliases, "alias") {
        return Ok(None);
    }
    let candidates = rows(
        db,
        &format!(
            "SELECT c.text AS text FROM candidate_fts JOIN candidates c ON c.id=candidate_fts.id WHERE candidate_fts MATCH ?1 AND c.kind='entity' AND {ACTIVE_CANDIDATE} AND (?2 IS NULL OR EXISTS(SELECT 1 FROM json_each(c.scope) WHERE value=?2)) LIMIT {PROBE}"
        ),
        params![matched, scope],
    )?;
    if shared(candidates, "text") {
        return Ok(None);
    }
    if let Some(error) = expired() {
        return Err(error);
    }
    // The exact-name renderer, with the query-aware connection selector the full request uses.
    let Some(mut row) = durable(db, &summary(db, person)?, scope, Some(&tokens(query)))? else {
        return Ok(None);
    };
    row["match"] = json!("partial_entity_name");
    row["score"] = Value::Null;
    row["text"] = json!(format!(
        "{LABEL} \"{word}\" (not a stored alias or merge): {}",
        row["text"].as_str().unwrap_or("")
    ));
    Ok(Some(row))
}

/// The full request's placement of the identity row: after the exact-name contexts already
/// leading the result, inside the two-context budget and the limit. A row already delivered
/// for this entity (for instance as a recorded connection of a retained fact) stays as it is.
pub fn place(output: &mut Vec<Value>, row: Value, limit: usize) {
    let contexts = output.iter().filter(|r| r["category"] == "entity_context").count();
    if contexts >= 2 || output.iter().any(|r| r["id"] == row["id"] && r["category"] == "entity_context") {
        return;
    }
    let lead = output.iter().take_while(|r| r["category"] == "entity_context").count();
    output.insert(lead, row);
    output.truncate(limit);
}

#[cfg(test)]
mod tests {
    use super::given_name;

    #[test]
    fn only_a_bare_word_or_a_who_is_frame_is_an_identity_ask() {
        for (ask, word) in [
            ("Arlen", Some("arlen")),
            ("  arlen?! ", Some("arlen")),
            ("Who is Arlen?", Some("arlen")),
            ("who was Arlen", Some("arlen")),
            ("Who's Arlen?", Some("arlen")),
            ("Tell me about Arlen.", Some("arlen")),
            ("What do you know about Arlen?", Some("arlen")),
            ("Do you know Arlen", Some("arlen")),
            ("What do you know about Arlen and Mira", None),
            ("Who is Arlen Hart?", None),
            ("Who is Arlen's manager", None),
            ("Arlen's", None),
            ("Arlen asked", None),
            ("who is", None),
            ("who", None),
            ("A", None),
            ("42", None),
            ("", None),
            ("What did Arlen say", None),
        ] {
            assert_eq!(given_name(ask).as_deref(), word, "{ask:?}");
        }
    }
}
