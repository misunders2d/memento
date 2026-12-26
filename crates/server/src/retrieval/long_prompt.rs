//! What automatic recall searches for when a prompt is long. The encoder and the passage
//! scorer read every token of the query and the keyword search every word, so a page of
//! instructions costs several times the three seconds a client waits. The search gets the
//! sentences whose words are distinctive in the stored memories, in their order. Not the two
//! ends: agents open and close with standing instructions, and the subject is in between.
use super::{Instant, ReadTxn, RecallRequest, Result, Store, check, follows_up, params, unicode};
use std::{
    collections::{HashMap, HashSet},
    sync::LazyLock,
};

/// EmbeddingGemma tokens. A prompt of at most this many is searched as it is.
const LONG_PROMPT_TOKENS: usize = 128;
/// A word in this many memories does not tell one subject from another.
const COMMON: i64 = 5000;
/// Longer pieces without a sentence end (pasted code, tables) are cut at a space.
const PIECE_CHARS: usize = 200;

/// The prompt without what the harness put around it: T3 Code's sender line, AgentNet's
/// heading and the rules that follow the question, and long machine identifiers. The question
/// ends only where AgentNet's own text begins: it can have headings of its own.
fn said(prompt: &str) -> String {
    static SENDER: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"^\s*\[T3 Code: [^\]\n]*\]\s*").unwrap());
    static ASKED: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?s)^\s*## (?:Question|Task) from [^\n]*\n(.*?)\n\n(?:Optional private runtime metadata|You are the agent of |## (?:AgentNet chat and tools|Explicit queued follow-up|Explicit human clarification continuation|Results of the agents you asked)\n)").unwrap()
    });
    static IDS: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"[\w%:.\-]*(?:\b[0-9a-f]{12,}|[0-9a-f]{8}-[0-9a-f]{4}-)[\w%:.\-]*").unwrap()
    });
    let body = SENDER.replace(prompt, "");
    let body = ASKED.captures(&body).and_then(|found| found.get(1)).map_or(&*body, |asked| asked.as_str());
    let text = IDS.replace_all(body, "");
    if text.trim().is_empty() { prompt.to_owned() } else { text.trim().to_owned() }
}
fn pieces(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    for line in text.lines() {
        let (mut start, mut space, mut length, mut ended) = (0, None, 0, false);
        for (at, c) in line.char_indices() {
            if c.is_whitespace() {
                if ended {
                    out.push(&line[start..at]);
                    (start, space, length) = (at, None, 0);
                } else {
                    space = Some(at);
                }
            } else if length >= PIECE_CHARS {
                let cut = space.unwrap_or(at);
                out.push(&line[start..cut]);
                (start, space, length) = (cut, None, line[cut..at].chars().count());
            }
            ended = matches!(c, '.' | '!' | '?' | ';' | ':');
            length += 1;
        }
        out.push(&line[start..]);
    }
    out.into_iter().map(str::trim).filter(|piece| !piece.is_empty()).collect()
}
/// The request a long automatic prompt is searched with; `None`: search it as it is. What the
/// harness added is taken off for good. If the rest is still long, names are looked up in all
/// of it, and the text and keyword searches get its distinctive part.
pub(super) fn shorten(
    store: &Store,
    request: &RecallRequest,
    tokens: &dyn Fn(&str) -> Result<usize>,
    deadline: Instant,
) -> Result<Option<RecallRequest>> {
    if !request.automatic || request.early {
        return Ok(None);
    }
    let short = shorten_query(store, request, tokens, deadline)?;
    let asked = short.as_ref().unwrap_or(request);
    if !follows_up(asked.searched(), &asked.context) || tokens(&asked.context)? <= LONG_PROMPT_TOKENS {
        return Ok(short);
    }
    // The message before a follow-up is searched with it, so it is shortened the same way.
    let mut context = said(&asked.context);
    if tokens(&context)? > LONG_PROMPT_TOKENS {
        context = store.read_until(deadline, |tx| distinctive(tx, &context, tokens, deadline))?.0;
    }
    Ok(Some(RecallRequest { context, ..asked.clone() }))
}
fn shorten_query(
    store: &Store,
    request: &RecallRequest,
    tokens: &dyn Fn(&str) -> Result<usize>,
    deadline: Instant,
) -> Result<Option<RecallRequest>> {
    if tokens(&request.query)? <= LONG_PROMPT_TOKENS {
        return Ok(None);
    }
    let query = said(&request.query);
    let searched = if tokens(&query)? <= LONG_PROMPT_TOKENS {
        None
    } else {
        Some(store.read_until(deadline, |tx| distinctive(tx, &query, tokens, deadline))?)
    };
    Ok(Some(RecallRequest { query, searched, ..request.clone() }))
}
/// The pieces of `text` that say most about its subject, and their distinctive words for the
/// keyword search: a common word costs it most and tells least.
fn distinctive(
    tx: &ReadTxn<'_>,
    text: &str,
    tokens: &dyn Fn(&str) -> Result<usize>,
    deadline: Instant,
) -> Result<(String, String)> {
    let mut count = tx.sql().prepare_cached(
        "SELECT count(*) FROM (SELECT 1 FROM node_fts WHERE node_fts MATCH ?1 LIMIT ?2)",
    )?;
    let mut known = HashMap::<String, f64>::new();
    let mut open = Vec::new();
    for piece in pieces(text) {
        let words: HashSet<String> = unicode::name_tokens(piece).into_iter().collect();
        for word in &words {
            if !known.contains_key(word) {
                check(deadline)?;
                let found: i64 = count.query_row(params![format!("\"{word}\""), COMMON], |row| row.get(0))?;
                // A word no memory holds finds nothing.
                known.insert(word.clone(), if found == 0 { 0. } else { (COMMON as f64 / found as f64).ln() });
            }
        }
        open.push((piece, words, tokens(piece)?));
    }
    let (mut left, mut seen, mut kept) = (LONG_PROMPT_TOKENS, HashSet::<&str>::new(), Vec::new());
    loop {
        // Every token of a piece costs the same time, so its new words count per token. The
        // constant keeps a lone rare word from beating a sentence.
        let best = (0..open.len())
            .filter(|at| open[*at].2 <= left && !kept.contains(at))
            .map(|at| {
                let new = open[at].1.iter().filter(|word| !seen.contains(word.as_str()));
                (new.map(|word| known[word]).sum::<f64>() / (open[at].2 as f64 + 8.), at)
            })
            .max_by(|a, b| a.0.total_cmp(&b.0).then(b.1.cmp(&a.1)));
        // Nothing left that the store knows; if it knew nothing at all, the opening pieces.
        let Some((_, at)) = best.filter(|(worth, _)| *worth > 0. || known.values().all(|worth| *worth == 0.)) else {
            break;
        };
        kept.push(at);
        left -= open[at].2;
        seen.extend(open[at].1.iter().map(String::as_str));
    }
    kept.sort_unstable();
    let mut words: Vec<_> = seen.into_iter().filter(|word| known[*word] > 0.).collect();
    words.sort_unstable();
    let text = if kept.is_empty() {
        // No piece fits (dense symbols): a character is at most four tokens.
        text.chars().take(LONG_PROMPT_TOKENS / 4).collect()
    } else {
        kept.into_iter().map(|at| open[at].0).collect::<Vec<_>>().join("\n")
    };
    Ok((text, words.join(" ")))
}
