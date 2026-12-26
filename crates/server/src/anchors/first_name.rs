//! Narrow given-name identity ask (`Who is Arlen?`, bare `Arlen`): one canonical person with
//! their current recorded connections, from the name index and the live rules the exact-name
//! rows use, without the partial lookup's rarity scan.
//!
//! A first-name match is only a name match: never a stored alias, never a merge, and never
//! offered while anything else could answer to the name. It is one row or none; on none the
//! ordinary routes run unchanged. Three requirements make it a hit, early and full alike:
//! - complete collision evidence: every indexed spelling of the word anywhere in any entity
//!   name, reviewed alias or pending entity candidate (the name index's collision tokens, which
//!   fold case, accents and decomposed forms), resolved live, names this one person and nobody
//!   else; a posting list too wide to read, or an index not ready, is not evidence and declines;
//! - a useful recorded connection on the rendered row (the same rule the early pass applies);
//! - for a bare word or topic frame (`tell me about`), a word that is not common in the store's
//!   ordinary facts: at most `RARE` raw full-text postings, read under the caller's bound.
use super::connections::query_filler;
use super::{
    ACTIVE_CANDIDATE, durable, drop_parked_connections, has_recorded_connection, live_nodes, name_head, quoted, summary,
    tokens, visible_node,
};
use crate::records::rows;
use memento_core::{Error, Result};
use memento_domain::unicode::collision_tokens;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::time::Instant;

/// Raw full-text postings of the word a bare or topic ask tolerates before it counts as a
/// common word (the partial route's own floor). Every version of every record counts, so it
/// only ever declines more.
const RARE: i64 = 16;
// Test seams, per thread (recall runs on its caller's thread): probes that reached the
// lookup, and a stall that makes the probe overrun its own bound.
#[cfg(test)]
thread_local! {
    pub(crate) static PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static STALL: std::cell::Cell<std::time::Duration> = const { std::cell::Cell::new(std::time::Duration::ZERO) };
}
/// The prefix every first-name row text starts with.
pub const LABEL: &str = "First-name match";

/// The one word of a narrow identity ask and how explicit the ask is.
#[derive(Debug, PartialEq)]
pub struct Ask {
    pub word: String,
    /// `who is` / `who was` / `who's` (and the typo `why is`): a question about a person. A bare
    /// word or a topic frame can as well be ordinary prose or a common word.
    pub explicit: bool,
}
/// The one current person a narrow ask names, and whether the ask was explicit.
pub struct FirstName {
    pub row: Value,
    pub explicit: bool,
}

/// The only word of a narrow identity ask: the bare word, or the word after `who is` / `who
/// was` / `who's` / `why is` (a who typo with no predicate) / `tell me about` / `what do you
/// know about` / `do you know`. English frames only; any other sentence names nobody here.
fn given_name(query: &str) -> Option<Ask> {
    let words = tokens(query);
    let frames: [(&[&str], bool); 8] = [
        (&[], false),
        (&["who", "is"], true),
        (&["who", "was"], true),
        (&["who", "s"], true),
        (&["why", "is"], true),
        (&["tell", "me", "about"], false),
        (&["what", "do", "you", "know", "about"], false),
        (&["do", "you", "know"], false),
    ];
    let (word, explicit) = frames.iter().find_map(|(frame, explicit)| {
        let rest = words.get(frame.len()..)?;
        (words.iter().zip(frame.iter()).all(|(word, part)| word == part) && rest.len() == 1)
            .then(|| (&rest[0], *explicit))
    })?;
    (word.chars().count() >= 2 && !word.chars().all(|c| c.is_ascii_digit()) && !query_filler(word))
        .then(|| Ask { word: word.clone(), explicit })
}

/// Whether `query` is a narrow identity ask, and if so whether it is explicit (`who is ...`). A
/// parse of the text alone: callers gate on it before any database or index work.
pub fn ask_is_explicit(query: &str) -> Option<bool> {
    given_name(query).map(|ask| ask.explicit)
}

/// Pick one short identity question for the provisional offer. The full search still
/// receives the original prompt, including any other requests in it.
fn early_question(query: &str) -> Option<&str> {
    if ask_is_explicit(query) == Some(true) {
        return Some(query);
    }
    // Only recognize standalone sentences outside quoted text and code.
    // Quoted text in a separate sentence (such as a sender header) does not
    // suppress a later, unquoted question.
    let mut closing = None;
    let mut question = None;
    for sentence in query.split_inclusive(['.', '?', '!', '\n']).map(str::trim) {
        let mut quoted = closing.is_some();
        for mark in sentence.chars().filter(|mark| matches!(mark, '"' | '`' | '“' | '”' | '«' | '»')) {
            quoted = true;
            closing = match closing {
                Some(end) if end == mark => None,
                Some(end) => Some(end),
                None => Some(match mark {
                    '“' => '”',
                    '«' => '»',
                    end => end,
                }),
            };
        }
        if !quoted && sentence.ends_with('?') && ask_is_explicit(sentence) == Some(true) {
            if question.replace(sentence).is_some() {
                return None;
            }
        }
    }
    question
}

/// Rowids of one source kind among the proposed rows, as the JSON array the live reads take.
fn rowids(proposed: &[(crate::name_index::Kind, i64)], kind: crate::name_index::Kind) -> String {
    json!(proposed.iter().filter(|(k, _)| *k == kind).map(|(_, rowid)| *rowid).collect::<Vec<_>>()).to_string()
}

/// The single current person whose given name is the whole ask, as the row the exact-name
/// route would render for them (labelled a first-name match), or `None`.
pub fn identity(db: &Connection, query: &str, scope: Option<&str>, until: Instant) -> Result<Option<FirstName>> {
    resolve_identity(db, query, scope, until, false)
}

pub fn early_identity(
    db: &Connection,
    query: &str,
    scope: Option<&str>,
    until: Instant,
) -> Result<Option<Value>> {
    let Some(question) = early_question(query) else { return Ok(None) };
    Ok(resolve_identity(db, question, scope, until, true)?.map(|found| found.row))
}

fn resolve_identity(
    db: &Connection,
    query: &str,
    scope: Option<&str>,
    until: Instant,
    early: bool,
) -> Result<Option<FirstName>> {
    use crate::name_index::Kind;
    let Some(ask) = given_name(query) else { return Ok(None) };
    #[cfg(test)]
    {
        PROBES.with(|probes| probes.set(probes.get() + 1));
        std::thread::sleep(STALL.with(std::cell::Cell::get));
    }
    let expired = || (Instant::now() >= until).then_some(Error::Unavailable(memento_core::store::READ_DEADLINE));
    // The same tokenizer the index spelled every name with.
    let keys = collision_tokens(&ask.word);
    let [key] = keys.as_slice() else { return Ok(None) };
    let Some(proposed) = crate::name_index::token_rows(db, key, until)? else { return Ok(None) };
    if proposed.is_empty() {
        return Ok(None);
    }
    let spells = |text: &str| collision_tokens(text).contains(key);
    // Entities: every current visible one that spells the word, in any position, gloss included.
    let entities = live_nodes(db, &rowids(&proposed, Kind::Node), scope, super::ranks::Reads::default().count())?
        .into_iter()
        .filter(|row| spells(row["text"].as_str().unwrap_or("")))
        .collect::<Vec<_>>();
    let head = |row: &Value| tokens(name_head(row["text"].as_str().unwrap_or("")));
    let starts_with_name = |row: &Value| {
        row["type"] == "person" && head(row).first() == Some(&ask.word)
    };
    let (person, ambiguous) = match entities.as_slice() {
        [person] => (person, false),
        _ if early => {
            // A surname or gloss can make the name ambiguous. Offer the named
            // person's own evidence only when the first-name pair is bounded.
            let mut named = entities.iter().filter(|row| starts_with_name(row));
            let (Some(a), Some(b), None) = (named.next(), named.next(), named.next()) else {
                return Ok(None);
            };
            match (head(a).len() == 1, head(b).len() == 1) {
                (true, false) => (b, true),
                (false, true) => (a, true),
                _ => return Ok(None),
            }
        }
        _ => return Ok(None),
    };
    if !ambiguous {
        // Reviewed aliases: each resolved to its canonical live identity; the person's own alias
        // is not a rival and any other identity, however many aliases it has, is.
        let aliases = rows(
            db,
            &format!(
                "WITH RECURSIVE canonical(source,target,depth) AS (SELECT source,target,0 FROM entity_merges WHERE source IN (SELECT id FROM alias_fts WHERE rowid IN (SELECT value FROM json_each(?1))) UNION ALL SELECT c.source,m.superseded_by,c.depth+1 FROM canonical c JOIN node_versions m ON m.id=c.target AND m.state IN ('merged','refined') AND m.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=c.target) WHERE m.superseded_by IS NOT NULL AND c.depth<64) SELECT n.id AS target,alias_fts.text AS alias FROM alias_fts JOIN canonical a ON a.source=alias_fts.id JOIN node_versions n ON n.id=a.target AND n.version=(SELECT max(v.version) FROM node_versions v WHERE v.id=a.target) WHERE alias_fts.rowid IN (SELECT value FROM json_each(?1)) AND {}",
                visible_node()
            ),
            params![rowids(&proposed, Kind::Alias), scope],
        )?;
        let rivals = aliases
            .iter()
            .filter(|row| spells(row["alias"].as_str().unwrap_or("")))
            .filter_map(|row| row["target"].as_str())
            .filter(|target| !entities.iter().any(|row| row["id"].as_str() == Some(*target)))
            .collect::<BTreeSet<_>>();
        if !rivals.is_empty() {
            return Ok(None);
        }
        // Pending or parked entity candidates in this scope: identities not yet decided.
        let candidates = rows(
            db,
            &format!(
                "SELECT c.text AS text FROM candidates c WHERE c.rowid IN (SELECT value FROM json_each(?1)) AND c.kind='entity' AND {ACTIVE_CANDIDATE} AND (?2 IS NULL OR EXISTS(SELECT 1 FROM json_each(c.scope) WHERE value=?2))"
            ),
            params![rowids(&proposed, Kind::Candidate), scope],
        )?;
        if candidates.iter().any(|row| spells(row["text"].as_str().unwrap_or(""))) {
            return Ok(None);
        }
    }
    // Explicit questions can use the exact one-word name in the early offer.
    // The full search has its own exact-name ranking and uses this probe for partial names.
    let name = head(person);
    let exact = name.len() == 1;
    if !starts_with_name(person) || (exact && !early) {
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
    // A bare word or topic frame may be a common word of ordinary facts, which no entity name
    // shows. A capped full-text read of the word alone (no join, no filter): stops at the cap,
    // and an interrupt at the caller's bound ends the offer.
    if !ask.explicit
        && db.query_row(
            "SELECT count(*) FROM (SELECT 1 FROM node_fts WHERE node_fts MATCH ?1 LIMIT ?2)",
            params![quoted(&ask.word), RARE + 1],
            |r| r.get::<_, i64>(0),
        )? > RARE
    {
        return Ok(None);
    }
    // The exact-name renderer, with the query-aware connection selector the full request uses;
    // a useful recorded connection is part of being a hit, as on the early pass.
    let Some(mut row) = durable(db, &summary(db, person)?, scope, Some(&tokens(query)))? else {
        return Ok(None);
    };
    drop_parked_connections(db, &mut row)?;
    if row["historical"] == true || !has_recorded_connection(&row) {
        return Ok(None);
    }
    if let Some(error) = expired() {
        return Err(error);
    }
    row["score"] = Value::Null;
    if ambiguous {
        let Some((id, evidence)) = linked_identity_fact(&row, &name) else { return Ok(None) };
        row["text"] = json!(format!(
            "Possible match for \"{}\". Separate stored entries share this name. \
             [memory:{id}] {evidence}",
            ask.word
        ));
        row["match"] = json!("partial_entity_name");
    } else if !exact {
        row["match"] = json!("partial_entity_name");
        row["text"] = json!(format!(
            "{LABEL} \"{}\" (not a stored alias or merge): {}",
            ask.word,
            row["text"].as_str().unwrap_or("")
        ));
    }
    Ok(Some(FirstName { row, explicit: ask.explicit }))
}

// A linked fact can distinguish a longer name from a separate one-word entry.
// Only use a complete first sentence whose subject is the longer name.
fn linked_identity_fact<'a>(row: &'a Value, name: &[String]) -> Option<(&'a str, &'a str)> {
    row["connections"].as_array()?.iter().find_map(|connection| {
        if connection["basis"] != "edge" || connection["direction"] != "in"
            || connection["type"] != "knowledge"
        {
            return None;
        }
        let text = connection["text"].as_str()?;
        let assertion = text
            .strip_prefix("Source ")
            .and_then(|rest| rest.split_once(": "))
            .map_or(text, |(_, body)| body);
        let end = if let Some((sentence, _)) = assertion.split_once(". ") {
            sentence.len() + 1
        } else if assertion.ends_with('.') {
            assertion.len()
        } else {
            return None;
        };
        let sentence = &assertion[..end];
        if sentence.len() > 200
            || !memento_ann::eligibility::automatic_content(sentence)
            || !tokens(sentence).starts_with(name)
        {
            return None;
        }
        Some((connection["id"].as_str()?, sentence))
    })
}

/// The full request's placement of the identity row, true when the row is now delivered. `facts`
/// are the retained, live facts of the result (`records::meaningful`: no raw, reference, media or
/// historical row, no entity); only they are a lead fact. The row takes one of the two context
/// slots and sits after the first retained fact and the rows connected to it, so the lead fact
/// stays first and nothing at or past `limit` is reached; without a retained fact it goes ahead
/// of whatever else the result holds (raw, media, parked rows) after the leading contexts. A bare
/// or topic ask only ever fills a slot the result left free, while an explicit identity ask may
/// take the place of the last row as a corroborated partial name does. A row already delivered for
/// this entity (for instance as a recorded connection of a retained fact) stays as it is.
pub fn place(output: &mut Vec<Value>, found: FirstName, limit: usize, facts: &[Value]) -> bool {
    let FirstName { row, explicit } = found;
    if output.iter().any(|r| r["id"] == row["id"] && r["category"] == "entity_context") {
        return true;
    }
    let contexts = output.iter().filter(|r| r["category"] == "entity_context").count();
    if contexts >= 2.min(limit) || (!explicit && output.len() >= limit) {
        return false;
    }
    let lead = output
        .iter()
        .position(|r| r["category"] != "entity_context" && facts.iter().any(|fact| fact["id"] == r["id"]));
    let mut index = match lead {
        // Past the contexts the lead fact itself brought (its recorded connections).
        Some(fact) => {
            let mut index = fact + 1;
            while index < output.len() && output[index]["basis_memory_id"] == output[fact]["id"] {
                index += 1;
            }
            index
        }
        None => output.iter().take_while(|r| r["category"] == "entity_context").count(),
    };
    index = index.min(output.len());
    if index >= limit {
        return false;
    }
    output.insert(index, row);
    output.truncate(limit);
    true
}

#[cfg(test)]
mod tests {
    use super::{Ask, FirstName, given_name, place};
    use serde_json::{Value, json};

    fn row(id: &str, category: &str) -> Value {
        json!({"id": id, "category": category})
    }
    fn found(explicit: bool) -> FirstName {
        FirstName { row: row("person", "entity_context"), explicit }
    }
    // The retained facts among the rows of a test result: every `fact`-category row.
    fn retained(output: &[Value]) -> Vec<Value> {
        output.iter().filter(|r| r["category"] == "fact").cloned().collect()
    }
    fn placed(output: &mut Vec<Value>, explicit: bool, limit: usize) -> bool {
        let facts = retained(output);
        place(output, found(explicit), limit, &facts)
    }
    fn ids(output: &[Value]) -> Vec<&str> {
        output.iter().filter_map(|r| r["id"].as_str()).collect()
    }

    #[test]
    fn placement_never_pushes_out_the_lead_fact_and_a_bare_ask_only_fills_a_free_slot() {
        // limit 1: the lead fact keeps the only slot for either kind of ask.
        for explicit in [false, true] {
            let mut output = vec![row("fact", "fact")];
            assert!(!placed(&mut output, explicit, 1));
            assert_eq!(ids(&output), ["fact"]);
        }
        // Nothing retained at limit 1: the person takes the slot.
        let mut output = Vec::new();
        assert!(placed(&mut output, false, 1));
        assert_eq!(ids(&output), ["person"]);
        // A free slot: after the lead fact, before the rest.
        let mut output = vec![row("fact", "fact"), row("other", "fact")];
        assert!(placed(&mut output, false, 3));
        assert_eq!(ids(&output), ["fact", "person", "other"]);
        // A full result: a bare ask leaves it alone, an explicit identity ask replaces the last row.
        let mut output = vec![row("fact", "fact"), row("other", "fact")];
        assert!(!placed(&mut output, false, 2));
        assert_eq!(ids(&output), ["fact", "other"]);
        assert!(placed(&mut output, true, 2));
        assert_eq!(ids(&output), ["fact", "person"]);
        // The lead fact's own connection rows stay with it.
        let mut with_basis = row("ctx", "entity_context");
        with_basis["basis_memory_id"] = json!("fact");
        let mut output = vec![row("fact", "fact"), with_basis, row("fact2", "fact")];
        assert!(placed(&mut output, false, 4));
        assert_eq!(ids(&output), ["fact", "ctx", "person", "fact2"]);
        // The same entity already delivered as a context stays as it is; two contexts are the
        // whole budget.
        let mut output = vec![row("person", "entity_context"), row("fact", "fact")];
        assert!(placed(&mut output, true, 6));
        assert_eq!(ids(&output), ["person", "fact"]);
        let mut output = vec![row("a", "entity_context"), row("b", "entity_context"), row("fact", "fact")];
        assert!(!placed(&mut output, true, 6));
        assert_eq!(ids(&output), ["a", "b", "fact"]);
    }

    #[test]
    fn only_a_retained_fact_is_a_lead_fact_and_decoy_rows_never_keep_the_slot() {
        let decoy = |id: &str, category: &str| row(id, category);
        // Raw, media and historical rows are not facts: at limit 1 an explicit ask takes the slot.
        for category in ["raw", "media_reference", "memory"] {
            let mut output = vec![decoy("decoy", category)];
            assert!(placed(&mut output, true, 1), "{category}");
            assert_eq!(ids(&output), ["person"], "{category}");
            // A bare or topic ask never displaces anything.
            let mut output = vec![decoy("decoy", category)];
            assert!(!placed(&mut output, false, 1), "{category}");
            assert_eq!(ids(&output), ["decoy"], "{category}");
        }
        // A decoy ahead of the real lead fact: the person goes after the fact (and its basis row),
        // never between a decoy and the fact it pushes out of the limit.
        let mut output = vec![decoy("decoy", "raw"), row("fact", "fact"), decoy("tail", "raw")];
        assert!(placed(&mut output, true, 3));
        assert_eq!(ids(&output), ["decoy", "fact", "person"]);
        let mut output = vec![decoy("decoy", "raw"), row("fact", "fact")];
        assert!(!placed(&mut output, true, 2));
        assert_eq!(ids(&output), ["decoy", "fact"]);
        // No retained fact: the person goes after the leading contexts, ahead of decoys.
        let mut output = vec![row("ctx", "entity_context"), decoy("decoy", "raw"), decoy("media", "media_reference")];
        assert!(placed(&mut output, true, 3));
        assert_eq!(ids(&output), ["ctx", "person", "decoy"]);
    }

    #[test]
    fn only_a_bare_word_or_a_narrow_identity_frame_is_an_identity_ask() {
        let ask = |word: &str, explicit| Some(Ask { word: word.into(), explicit });
        for (text, expected) in [
            ("Arlen", ask("arlen", false)),
            ("  arlen?! ", ask("arlen", false)),
            ("Who is Arlen?", ask("arlen", true)),
            ("who was Arlen", ask("arlen", true)),
            ("Who's Arlen?", ask("arlen", true)),
            ("Why is Arlen?", ask("arlen", true)),
            ("Tell me about Arlen.", ask("arlen", false)),
            ("What do you know about Arlen?", ask("arlen", false)),
            ("Do you know Arlen", ask("arlen", false)),
            ("What do you know about Arlen and Mira", None),
            ("Why is Arlen late", None),
            ("Who is Arlen Hart?", None),
            ("Who is Arlen's manager", None),
            ("Arlen's", None),
            ("Arlen asked", None),
            ("who is", None),
            ("why is", None),
            ("who", None),
            ("A", None),
            ("42", None),
            ("", None),
            ("What did Arlen say", None),
        ] {
            assert_eq!(given_name(text), expected, "{text:?}");
            assert_eq!(super::ask_is_explicit(text), expected.map(|ask| ask.explicit), "{text:?}");
        }
    }
}
