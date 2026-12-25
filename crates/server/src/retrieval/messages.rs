//! What was said, beside what was remembered. Most messages never become a memory, and a
//! memory rarely keeps the words, so an explicit recall also looks at the messages
//! themselves: at the nearest ones in the vector archive, and at those holding every word of
//! the question. The word index is written by the capture transaction, so a message is found
//! by its words as soon as it is stored, whatever waits in the vector index.
use super::*;

/// The longest wait for the nearest messages; they are searched for beside the work on memories.
pub(super) const GLANCE: Duration = Duration::from_secs(3);
/// The longest search for messages holding every word.
const WORDS: Duration = Duration::from_millis(1000);
/// Newest messages holding every word that are read.
const READ: usize = 100;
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
/// Whether this message is the question itself, captured a moment ago: not its own answer.
/// A row holds a short passage, so the stored text is compared.
pub(super) fn just_asked(tx: &ReadTxn<'_>, query: &str, row: &Value) -> Result<bool> {
    let recent = row["created_at"]
        .as_str()
        .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
        .is_some_and(|at| Utc::now().signed_duration_since(at) < chrono::Duration::minutes(15));
    let Some(episode) = row["episode_id"].as_str().filter(|_| recent) else { return Ok(false) };
    let words = |text: &str| positions(text).into_iter().map(|(_, word)| word).collect::<Vec<_>>();
    Ok(tx.original_text(episode)?.is_some_and(|text| words(&text) == words(query)))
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
    pub(super) fn messages(inputs: &PassInputs<'_, '_, '_>, near: Vec<SearchHit>) -> Result<(Vec<Value>, usize)> {
        let PassInputs { tx, db, request, limit, deadline, timings, .. } = *inputs;
        if !Self::asks_messages(request, inputs.period.is_some()) {
            return Ok((Vec::new(), 0));
        }
        let query: Vec<String> = positions(&request.query).into_iter().map(|(_, word)| word).collect();
        let now = Instant::now();
        let soft = now + (deadline.saturating_duration_since(now) / 3).min(WORDS);
        let mut said = Vec::new();
        match bounded(db, soft, deadline, || Self::messages_with_words(inputs, &query, soft, limit, &mut said)) {
            Err(error) if soft_bound(&error) && Instant::now() < deadline => timings.archive_incomplete("deadline"),
            searched => searched?,
        }
        let mut exact = Vec::new();
        for (id, at) in said {
            let Some(historical) = Self::raw_fallback_state(tx, &id)? else { continue };
            if let Some(mut row) = records::passage_at(tx, &id, at, historical)? {
                records::merge(&mut row, json!({"score":TEXT_FLOOR+0.25,"cosine":null,"match":"keyword"}));
                exact.push(row);
            }
        }
        let mut nearest = Vec::new();
        for hit in near.into_iter().filter(|hit| f64::from(hit.cosine) >= NEAR) {
            let episode: Option<String> = db
                .query_row("SELECT episode_id FROM episode_chunks WHERE id=?", [&hit.target], |r| r.get(0))
                .optional()?;
            let Some(episode) = episode else { continue };
            // Found both ways: shown once, at the place that holds the words.
            if let Some(row) = exact.iter_mut().find(|row| row["episode_id"] == episode) {
                records::merge(row, json!({"score":hit.cosine+0.25,"cosine":hit.cosine,"match":"hybrid"}));
                nearest.push(row.clone());
                continue;
            }
            let Some(historical) = Self::raw_fallback_state(tx, &episode)? else { continue };
            let Some(mut row) = hydrate(tx, &hit, historical)? else { continue };
            if just_asked(tx, &request.query, &row)? {
                continue;
            }
            records::merge(&mut row, json!({"score":hit.cosine,"cosine":hit.cosine,"match":"semantic"}));
            nearest.push(row);
        }
        let lead = if query.len() <= NAME_WORDS { exact.len() } else { 0 };
        let mut turns = exact.split_off(lead).into_iter();
        let mut rows = exact;
        for row in nearest {
            rows.push(row);
            rows.extend(turns.next());
        }
        rows.extend(turns);
        let (mut conversations, mut texts) = (HashSet::new(), HashSet::new());
        rows.retain(|row| {
            let words = positions(row["text"].as_str().unwrap_or("")).into_iter().map(|(_, word)| word);
            let start = words.take(40).collect::<Vec<_>>().join(" ");
            !start.is_empty()
                && conversations.insert((row["source"].to_string(), row["conversation_id"].to_string()))
                && texts.insert(start)
        });
        rows.truncate(limit);
        let lead = lead.min(rows.len());
        Ok((rows, lead))
    }
    /// The newest messages holding every word in one place, one per conversation.
    fn messages_with_words(
        inputs: &PassInputs<'_, '_, '_>,
        query: &[String],
        until: Instant,
        limit: usize,
        found: &mut Vec<(String, usize)>,
    ) -> Result<()> {
        let db = inputs.db;
        let asked: HashSet<&str> = query.iter().map(String::as_str).collect();
        // The question itself, captured a moment ago, is not its answer.
        let mut sql = db.prepare_cached(&format!(
            "SELECT e.id,e.source,e.conversation_id,e.text,julianday('now')-julianday(e.captured_at)<0.01 \
             FROM episodes_fts CROSS JOIN episodes e ON e.seq=episodes_fts.rowid \
             WHERE episodes_fts MATCH ? AND e.kind IN('user','assistant') AND {RAW_FALLBACK} \
             ORDER BY episodes_fts.rowid DESC LIMIT {READ}"
        ))?;
        let words = asked.iter().map(|word| format!("\"{word}\"")).collect::<Vec<_>>().join(" ");
        let mut rows = sql.query([words])?;
        let mut conversations = HashSet::new();
        while let Some(row) = rows.next()? {
            if found.len() >= limit || Instant::now() >= until {
                break;
            }
            let text: String = row.get(3)?;
            if row.get(4)? && positions(&text).into_iter().map(|(_, word)| word).eq(query.iter().cloned()) {
                continue;
            }
            let Some(at) = place(&text, &asked, query.len() * 2 + SLACK) else { continue };
            if conversations.insert((row.get::<_, String>(1)?, row.get::<_, String>(2)?)) {
                found.push((row.get(0)?, at));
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
