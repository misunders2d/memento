//! What was said, beside what was remembered. Most messages never become a memory, and a
//! memory rarely keeps the words, so an explicit recall also looks at the messages
//! themselves: at the nearest ones in the vector archive, and at those holding every word of
//! the question. The word index is written by the capture transaction, so a message is found
//! by its words as soon as it is stored, whatever waits in the vector index.
use super::*;
use crate::indexing::ASIDE;

/// The longest wait for the nearest messages; they are searched for beside the work on memories.
pub(super) const GLANCE: Duration = Duration::from_secs(3);
/// The longest archive search for a question no memory answers, with the wait for its turn. What
/// a slow disk has not given by then is reported as `archive_incomplete`.
pub(super) const ARCHIVE_WAIT: Duration = Duration::from_millis(6500);
/// Its share while other such questions are under way.
pub(super) const ARCHIVE_SHARE: Duration = Duration::from_millis(2500);
/// The longest search for messages holding every word. It runs beside everything else from the
/// start of the recall, so it is seldom waited for.
const WORDS: Duration = Duration::from_secs(3);
/// The same inside a cut, where everything else waits for it.
const WORDS_INSIDE: Duration = Duration::from_secs(1);
/// Newest messages holding every word that are looked at.
const READ: usize = 1000;
/// Passages of one chat this close are about the same thing: the first one said it.
const REPEAT: f64 = 0.02;
/// Words around a message's best place that count as one place.
const SLACK: usize = 8;
/// A message less near than this is not about the question.
const NEAR: f64 = 0.75;

/// The words of a message with their character positions.
fn positions(text: &str) -> Vec<(usize, String)> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut start = 0;
    for (at, c) in text.chars().chain(std::iter::once(' ')).enumerate() {
        if c != '_' && c.is_alphanumeric() {
            if word.is_empty() {
                start = at;
            }
            word.extend(c.to_lowercase());
        } else if !word.is_empty() {
            words.push((start, std::mem::take(&mut word)));
        }
    }
    words
}
/// Where all these words stand within a few words of each other.
fn place(text: &str, asked: &HashSet<&str>, width: usize) -> Option<usize> {
    let words = positions(text);
    let hits: Vec<(usize, usize, &str)> = words
        .iter()
        .enumerate()
        .filter(|(_, (_, word))| asked.contains(word.as_str()))
        .map(|(n, (at, word))| (n, *at, word.as_str()))
        .collect();
    let mut count = HashMap::<&str, usize>::new();
    let mut end = 0;
    for first in &hits {
        while end < hits.len() && hits[end].0 - first.0 < width {
            *count.entry(hits[end].2).or_default() += 1;
            end += 1;
        }
        if count.len() == asked.len() {
            return Some(first.1);
        }
        let seen = count.get_mut(first.2).unwrap();
        *seen -= 1;
        if *seen == 0 {
            count.remove(first.2);
        }
    }
    None
}
/// Whether the question can be a name alone.
pub(super) fn short_name(query: &str) -> bool {
    positions(query).len() <= NAME_WORDS
}
fn chat(row: &Value) -> [&Value; 2] {
    [&row["source"], &row["conversation_id"]]
}
/// Whether this message is the question itself, captured a moment ago: not its own answer.
/// A row holds a short passage, so the stored text is compared.
pub(super) fn just_asked(tx: &ReadTxn<'_>, query: &str, row: &Value) -> Result<bool> {
    let recent = row["created_at"]
        .as_str()
        .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
        .is_some_and(|at| Utc::now().signed_duration_since(at) < chrono::Duration::minutes(15));
    let Some(episode) = row["episode_id"].as_str().filter(|_| recent) else { return Ok(false) };
    Ok(tx.original_text(episode)?.is_some_and(|text| words(&text) == words(query)))
}
/// Messages holding every word of a question: which, where in the text, and whether nobody
/// said it.
#[derive(Default)]
pub(super) struct Said {
    found: Vec<(String, usize, bool)>,
    /// Whether the search reached its end.
    whole: bool,
}
impl Said {
    /// Searches in its own snapshot, beside the rest of the recall. The rows only name messages:
    /// the cut reads each one's state live, so one forgotten in between is dropped there.
    pub(super) fn ahead(store: &Store, request: &RecallRequest, deadline: Instant) -> Self {
        let mut said = Self::default();
        let until = deadline.min(Instant::now() + WORDS);
        let query = words(&request.query);
        let searched = store.read_until(until, |tx| {
            Retrieval::messages_with_words(tx.sql(), &query, until, request.limit, &mut said.found)
        });
        // A search that ran out of time between two rows ends without an error.
        said.whole = searched.is_ok() && Instant::now() < until;
        said
    }
}
fn words(text: &str) -> Vec<String> {
    positions(text).into_iter().map(|(_, word)| word).collect()
}
impl Retrieval {
    /// Whether this recall also looks at the messages: an explicit question of two or more
    /// words, without a filter that raw messages cannot answer.
    pub(super) fn asks_messages(request: &RecallRequest, period: bool) -> bool {
        !request.automatic && request.scope.is_none() && !period && request.effort != "cheap"
            && unicode::name_tokens(&request.query).len() >= 2
    }
    /// Messages answering the query, at most one per conversation, and how many of the first
    /// ones hold a whole short name. Nearest and exact ones take turns otherwise: either
    /// search alone can miss, the nearest ones a message that waits for its vector.
    pub(super) fn messages(
        inputs: &PassInputs<'_, '_, '_>,
        near: Vec<SearchHit>,
        ahead: Option<Said>,
    ) -> Result<(Vec<Value>, usize)> {
        let PassInputs { tx, db, request, limit, deadline, timings, .. } = *inputs;
        if !Self::asks_messages(request, inputs.period.is_some()) {
            return Ok((Vec::new(), 0));
        }
        let said = match ahead {
            Some(said) => said,
            None => {
                let now = Instant::now();
                let soft = now + (deadline.saturating_duration_since(now) / 3).min(WORDS_INSIDE);
                let (query, mut found) = (words(&request.query), Vec::new());
                let searched =
                    bounded(db, soft, deadline, || Self::messages_with_words(db, &query, soft, limit, &mut found));
                let whole = searched.is_ok() && Instant::now() < soft;
                match searched {
                    Err(error) if soft_bound(&error) && Instant::now() < deadline => {}
                    searched => searched?,
                }
                Said { found, whole }
            }
        };
        if !said.whole {
            timings.archive_incomplete("deadline");
        }
        let mut exact = Vec::new();
        let mut exact_aside = HashSet::new();
        for (id, at, aside) in said.found {
            let Some(historical) = Self::raw_fallback_state(tx, &id)? else { continue };
            if let Some(mut row) = records::passage_at(tx, &id, at, historical)? {
                records::merge(&mut row, json!({"score":TEXT_FLOOR+0.25,"cosine":null,"match":"keyword"}));
                if aside {
                    exact_aside.insert(id);
                }
                exact.push(row);
            }
        }
        let mut nearest = Vec::new();
        for hit in near.into_iter().filter(|hit| f64::from(hit.cosine) >= NEAR) {
            let found: Option<(String, i64, bool)> = db
                .query_row(
                    &format!(
                        "SELECT e.id,e.seq,{ASIDE} FROM episode_chunks x JOIN episodes e ON e.id=x.episode_id WHERE x.id=?"
                    ),
                    [&hit.target],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let Some((episode, seq, mut aside)) = found else { continue };
            let Some(historical) = Self::raw_fallback_state(tx, &episode)? else { continue };
            let Some(mut row) = hydrate(tx, &hit, historical)? else { continue };
            if just_asked(tx, &request.query, &row)? {
                continue;
            }
            let is_aside = |whole: &Value| exact_aside.contains(whole["episode_id"].as_str().unwrap_or(""));
            if !aside {
                // Something said that is near counts more than a summary holding the words.
                exact.retain(|whole| chat(whole) != chat(&row) || !is_aside(whole));
            }
            // The message of this chat that holds the words is shown at this place.
            if let Some(whole) = exact.iter_mut().find(|whole| chat(whole) == chat(&row)) {
                aside = is_aside(whole);
                if whole["episode_id"] == row["episode_id"] {
                    records::merge(whole, json!({"score":hit.cosine+0.25,"cosine":hit.cosine,"match":"hybrid"}));
                }
                row = whole.clone();
            } else {
                records::merge(&mut row, json!({"score":hit.cosine,"cosine":hit.cosine,"match":"semantic"}));
            }
            nearest.push((aside, seq, f64::from(hit.cosine), row));
        }
        // One message for each chat: none of `ASIDE` if anything else was found, and the first of
        // those about equally near.
        let mut chats: Vec<(bool, i64, f64, Value)> = Vec::new();
        for (aside, seq, cosine, row) in nearest {
            match chats.iter_mut().find(|best| chat(&best.3) == chat(&row)) {
                None => chats.push((aside, seq, cosine, row)),
                Some(best) if best.0 && !aside => *best = (aside, seq, cosine, row),
                Some(best) if best.0 == aside && seq < best.1 && cosine >= best.2 - REPEAT => (best.1, best.3) = (seq, row),
                Some(_) => {}
            }
        }
        let lead = if short_name(&request.query) { exact.len() } else { 0 };
        let mut turns = exact.split_off(lead).into_iter();
        let mut rows = exact;
        for (.., row) in chats {
            rows.push(row);
            rows.extend(turns.next());
        }
        rows.extend(turns);
        let (mut conversations, mut texts) = (HashSet::new(), HashSet::new());
        rows.retain(|row| {
            let words = positions(row["text"].as_str().unwrap_or("")).into_iter().map(|(_, word)| word);
            let start = words.take(40).collect::<Vec<_>>().join(" ");
            !start.is_empty()
                && conversations.insert(chat(row).map(Value::to_string))
                && texts.insert(start)
        });
        rows.truncate(limit);
        let lead = lead.min(rows.len());
        Ok((rows, lead))
    }
    /// Chats with a message holding every word in one place, newest first, and of each chat the
    /// message that said it first: a long chat repeats it in replies, thinking and summaries. Tool calls
    /// are no messages.
    fn messages_with_words(
        db: &rusqlite::Connection,
        query: &[String],
        until: Instant,
        limit: usize,
        found: &mut Vec<(String, usize, bool)>,
    ) -> Result<()> {
        let asked: HashSet<&str> = query.iter().map(String::as_str).collect();
        let width = query.len() * 2 + SLACK;
        // The index checks that the words stand together. Reading the text of every message
        // that has a sentence's common words somewhere took longer than the search may.
        let words = asked.iter().map(|word| format!("\"{word}\"")).collect::<Vec<_>>().join(" ");
        let words = format!("NEAR({words}, {width})");
        let holding = format!(
            "FROM episodes_fts CROSS JOIN episodes e ON e.seq=episodes_fts.rowid WHERE episodes_fts MATCH ?1 \
             AND e.kind IN('user','assistant') AND {RAW_FALLBACK}"
        );
        // Where the words stand in a message, and whether nobody said it. The question itself,
        // captured a moment ago, is not its answer.
        let mut text = db.prepare_cached(&format!(
            "SELECT e.text,julianday('now')-julianday(e.captured_at)<0.01,{ASIDE} FROM episodes e WHERE e.seq=?"
        ))?;
        let mut at = |seq: i64| -> Result<Option<(usize, bool)>> {
            let (text, recent, aside): (String, bool, bool) =
                text.query_row([seq], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            if recent && positions(&text).into_iter().map(|(_, word)| word).eq(query.iter().cloned()) {
                return Ok(None);
            }
            Ok(place(&text, &asked, width).map(|at| (at, aside)))
        };
        let mut newest = db.prepare_cached(&format!(
            "SELECT e.seq,e.id,e.source,e.conversation_id {holding} ORDER BY episodes_fts.rowid DESC LIMIT {READ}"
        ))?;
        let mut rows = newest.query([&words])?;
        let mut chats = Vec::<(String, String, i64)>::new();
        // Older rows of the chats found, with the place of the chat.
        let mut older = Vec::<(usize, i64, String)>::new();
        let (mut read, mut all) = (0, false);
        while found.len() < limit && Instant::now() < until {
            let Some(row) = rows.next()? else {
                all = read < READ;
                break;
            };
            read += 1;
            let (seq, id, source, conversation): (i64, String, String, String) =
                (row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?);
            if let Some(chat) = chats.iter().position(|chat| chat.0 == source && chat.1 == conversation) {
                older.push((chat, seq, id));
            } else if let Some((at, aside)) = at(seq)? {
                found.push((id, at, aside));
                chats.push((source, conversation, seq));
            }
        }
        if all {
            let mut first = vec![false; found.len()];
            for (chat, seq, id) in older.into_iter().rev() {
                if !first[chat] && let Some((at, false)) = at(seq)? {
                    (found[chat], first[chat]) = ((id, at, false), true);
                }
            }
            return Ok(());
        }
        // Words so common that the search above stopped early are soon found from the start of
        // a chat as well. Rare ones are not, but then it did not stop early.
        let mut first = db.prepare_cached(&format!(
            "SELECT e.seq,e.id {holding} AND e.source=?2 AND e.conversation_id=?3 AND episodes_fts.rowid<?4 \
             AND episodes_fts.rowid>=(SELECT min(seq) FROM episodes WHERE source=?2 AND conversation_id=?3) \
             ORDER BY episodes_fts.rowid"
        ))?;
        for ((source, conversation, seq), found) in chats.into_iter().zip(found) {
            let mut rows = first.query(params![words, source, conversation, seq])?;
            while let Some(row) = rows.next()? {
                if let Some((at, false)) = at(row.get(0)?)? {
                    *found = (row.get(1)?, at, false);
                    break;
                }
            }
        }
        Ok(())
    }
    /// How many of the last places a full result keeps for messages: a memory answers a
    /// question better than the words around it, so the first ones stay.
    pub(super) fn message_places(limit: usize, found: usize) -> usize {
        found.min(limit.div_ceil(3)).min(limit.saturating_sub(1))
    }
    /// Whole-name messages, then memories, the other messages, and last the older passages the
    /// archive search placed among the memories. A memory shown speaks for the message it came
    /// from; a place that becomes free this way goes to the next memory.
    pub(super) fn beside_messages(
        memories: Vec<Value>,
        first: Vec<Value>,
        rest: Vec<Value>,
        older: Vec<Value>,
        limit: usize,
        mut shown: usize,
    ) -> Vec<Value> {
        loop {
            let mut output = first.clone();
            let memories_shown = &memories[..shown.min(memories.len())];
            output.extend_from_slice(memories_shown);
            let cited = |row: &Value| {
                memories_shown.iter().filter(|old| old["category"] != "entity_context").any(|old| {
                    old["evidence"].as_array().is_some_and(|e| e.iter().any(|e| e["episode_id"] == row["episode_id"]))
                })
            };
            output.extend(rest.iter().filter(|row| !cited(row)).cloned());
            for row in &older {
                if output.iter().all(|old| old["episode_id"] != row["episode_id"]) {
                    output.push(row.clone());
                }
            }
            if output.len() >= limit || shown >= memories.len() {
                output.truncate(limit);
                return output;
            }
            shown += limit - output.len();
        }
    }
}
