//! Explicit raw recall only. SQLite streams the existing word index in capture
//! order. Verify a literal in the original text before it can consume a slot.
use super::{RecallRequest, RecallTimings};
use memento_core::{Error, Result, Store, store::READ_DEADLINE, utc_time};
use rusqlite::params;
use serde_json::{Value, json, value::RawValue};
use std::{
    sync::LazyLock,
    time::{Duration, Instant},
};

pub(super) fn enabled() -> bool {
    static ENABLED: LazyLock<bool> =
        LazyLock::new(|| std::env::var("MEMENTO_RAW_TOOL_SEARCH").is_ok_and(|v| v == "1"));
    *ENABLED
}

const SQL: &str = "SELECT e.id,e.source,e.event_id,e.conversation_id,e.kind,e.occurred_at,e.captured_at, \
    CASE WHEN NOT ?5 THEN substr(snippet(episodes_fts,0,'','','…',32),1,512) \
         WHEN e.raw_frame IS NULL AND e.text_runs IS NULL THEN e.text END \
    FROM episodes_fts CROSS JOIN episodes e ON e.seq=episodes_fts.rowid \
    WHERE episodes_fts MATCH ?1 AND (?2 IS NULL OR e.source=?2) \
    AND (?3 IS NULL OR julianday(coalesce(e.occurred_at,e.captured_at))>=julianday(?3)) \
    AND (NOT ?4 OR e.kind='tool' OR (e.kind='assistant' AND json_extract(e.metadata,'$.evidence_eligible')=0)) \
    AND NOT EXISTS(SELECT 1 FROM forgotten_sources f WHERE f.source=e.source AND f.event_id=e.event_id) \
    ORDER BY episodes_fts.rowid DESC";
const TIMEOUT: &str = "Raw search timed out. Use a longer phrase or a later since.";

fn quoted(text: &str) -> String {
    format!("\"{}\"", text.replace('"', "\"\""))
}

// Look in the stored spelling and in the two JSON layers used by native
// clients (tool arguments can themselves be a serialized JSON object).
fn spellings(phrase: &str) -> Vec<String> {
    let mut forms = vec![phrase.to_owned()];
    for _ in 0..2 {
        let quoted = json!(forms.last().unwrap()).to_string();
        let escaped = &quoted[1..quoted.len() - 1];
        if escaped == forms.last().unwrap() {
            break;
        }
        forms.push(escaped.to_owned());
    }
    forms
}

fn phrase_query(forms: &[String]) -> String {
    let mut terms = Vec::new();
    // The second JSON layer only doubles separators for the word index.
    for form in forms.iter().take(2) {
        terms.push(quoted(form));
        // The tokenizer joins the n or t of an escaped newline or tab to
        // the following word. These extra hits still need a literal check.
        if form.starts_with(char::is_alphanumeric) {
            terms.push(quoted(&format!("n{form}")));
            terms.push(quoted(&format!("t{form}")));
        }
    }
    terms.join(" OR ")
}

fn excerpt(text: &str, forms: &[String]) -> Option<String> {
    let pos = forms.iter().find_map(|needle| {
        text.match_indices(needle).find_map(|(at, _)| {
            let prefix = &text[..at];
            let suffix = &text[at + needle.len()..];
            let start = !needle.starts_with(char::is_alphanumeric)
                || !prefix.ends_with(char::is_alphanumeric)
                || prefix.ends_with("\\n")
                || prefix.ends_with("\\t");
            let end = !needle.ends_with(char::is_alphanumeric)
                || !suffix.starts_with(char::is_alphanumeric);
            (start && end).then_some(at)
        })
    })?;
    let from = text[..pos].char_indices().rev().nth(63).map_or(0, |p| p.0);
    Some(text[from..].chars().take(512).collect())
}

fn command(text: &str, forms: &[String]) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Block<'a> {
        #[serde(default, rename = "type")]
        tag: String,
        #[serde(borrow)]
        tool_calls: Option<&'a RawValue>,
    }
    let check = |raw: &RawValue| {
        let block: Block<'_> = serde_json::from_str(raw.get()).ok()?;
        if let Some(calls) = block.tool_calls {
            return excerpt(calls.get(), forms);
        }
        match block.tag.as_str() {
            "tool_use" | "toolCall" | "tool_call" | "function_call" | "custom_tool_call"
            | "server_tool_use" => excerpt(raw.get(), forms),
            _ => None,
        }
    };
    if text.trim_start().starts_with('[') {
        serde_json::from_str::<Vec<&RawValue>>(text)
            .ok()?
            .into_iter()
            .find_map(check)
    } else {
        check(serde_json::from_str(text).ok()?)
    }
}

pub(super) fn search(
    store: &Store,
    request: &RecallRequest,
    deadline: Instant,
    timings: &RecallTimings,
) -> Result<Vec<Value>> {
    let query = request.query.trim();
    let tools = query.strip_prefix("tools:").map(str::trim);
    let raw = tools.unwrap_or(query);
    let phrase = raw
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .filter(|s| tools.is_some() || !s.contains('"'));
    if tools.is_some() && phrase.is_none() {
        return Err(Error::Validation(
            "Use tools:\"exact phrase\" with whole words",
        ));
    }
    if !raw.chars().any(char::is_alphanumeric) {
        return Err(Error::Validation("Raw search needs at least one word"));
    }
    let forms = phrase.map(spellings);
    let matched = match &forms {
        Some(forms) => phrase_query(forms),
        None => raw
            .split_whitespace()
            .filter(|s| s.chars().any(char::is_alphanumeric))
            .map(quoted)
            .collect::<Vec<_>>()
            .join(" "),
    };
    let since = request.since.as_deref().map(utc_time).transpose()?;
    let deadline = deadline.min(Instant::now() + Duration::from_secs(5));
    let mut result = Vec::new();
    let scan = store.read_until(deadline, |tx| {
        let mut q = tx.sql().prepare_cached(SQL)?;
        let mut rows = q.query(params![
            matched, request.source, since, tools.is_some(), forms.is_some()
        ])?;
        while result.len() < request.limit {
            if Instant::now() >= deadline {
                return Err(Error::Unavailable(READ_DEADLINE));
            }
            let Some(r) = rows.next()? else { break };
            let id: String = r.get(0)?;
            let kind: String = r.get(4)?;
            let (snippet, how) = if let Some(forms) = &forms {
                let text = match r.get::<_, Option<String>>(7)? {
                    Some(text) => text,
                    None => tx.original_text(&id)?.ok_or(Error::Unavailable("Original episode missing"))?,
                };
                let hit = if tools.is_some() && kind == "assistant" {
                    command(&text, forms)
                } else {
                    excerpt(&text, forms)
                };
                let Some(hit) = hit else { continue };
                (hit, "exact")
            } else {
                (r.get::<_, String>(7)?, "keyword")
            };
            result.push(json!({
                "id": id, "source": r.get::<_, String>(1)?, "event_id": r.get::<_, String>(2)?,
                "conversation_id": r.get::<_, String>(3)?, "kind": kind,
                "occurred_at": r.get::<_, Option<String>>(5)?, "captured_at": r.get::<_, String>(6)?,
                "excerpt": snippet, "match": how
            }));
        }
        Ok(())
    });
    finish(scan, result, timings)
}

fn finish(scan: Result<()>, result: Vec<Value>, timings: &RecallTimings) -> Result<Vec<Value>> {
    match scan {
        Err(Error::Unavailable(READ_DEADLINE)) => {
            if result.is_empty() {
                return Err(Error::Unavailable(TIMEOUT));
            }
            timings.incomplete("raw_incomplete", "deadline");
        }
        other => other?,
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newest_first_streams_and_deadline_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        store
            .read(|tx| {
                let mut q = tx.sql().prepare(&format!("EXPLAIN QUERY PLAN {SQL}"))?;
                let mut rows = q.query(params![
                    phrase_query(&spellings("lookup")),
                    None::<String>,
                    None::<String>,
                    true,
                    true
                ])?;
                while let Some(row) = rows.next()? {
                    let plan: String = row.get(3)?;
                    assert!(!plan.contains("TEMP B-TREE"), "{plan}");
                }
                Ok(())
            })
            .unwrap();
        let request = serde_json::from_value(json!({"q":"tools:\"lookup\""})).unwrap();
        assert!(matches!(
            search(&store, &request, Instant::now(), &RecallTimings::default()),
            Err(Error::Unavailable(TIMEOUT))
        ));
        let timings = RecallTimings::default();
        let found = vec![json!({"id":"verified"})];
        let scan = Err(Error::Unavailable(READ_DEADLINE));
        assert_eq!(finish(scan, found.clone(), &timings).unwrap(), found);
        assert_eq!(timings.status(), "raw_incomplete");
        assert_eq!(timings.incomplete_class(), Some("deadline"));
    }
}
