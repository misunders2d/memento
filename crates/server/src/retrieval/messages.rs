//! What was said, beside what was remembered. Most messages never become a memory, and a
//! memory rarely keeps the words, so an explicit recall also looks at the messages
//! themselves. The word index is written by the capture transaction: a message is found
//! here as soon as it is stored, whatever waits in extraction or in the vector index.
use super::*;

/// Newest uses of one word read from the word index.
const USES: usize = 20_000;
/// Rarest words of the query whose uses are read.
const WORDS: usize = 6;
/// Index entries looked up; most are raw copies of a message found beside it.
const LOOKED_UP: usize = 1_500;
/// Message bodies read.
const READ: usize = 200;
/// Passages given to the scorer.
const SCORED: usize = 2 * MAX_CANDIDATES;
/// The longest wait for the nearest messages in the vector archive; they are searched for
/// beside the work on memories.
pub(super) const GLANCE: Duration = Duration::from_secs(4);
/// Words around a message's best place that count as one place.
const SLACK: usize = 8;
/// The search ends here or after a third of the time left, whichever is first.
const BUDGET: Duration = Duration::from_millis(2500);
/// Of that, for the messages that contain every word.
const EVERY_WORD: Duration = Duration::from_millis(1000);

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
/// Query words the index knows, each with its weight (rarer is heavier), rarest first.
fn weights(db: &rusqlite::Connection, query: &[String]) -> Result<Vec<(String, f64)>> {
    let newest: i64 = db.query_row("SELECT coalesce(max(seq),0) FROM episodes", [], |r| r.get(0))?;
    let mut found = Vec::new();
    for word in query {
        if found.iter().any(|(known, _)| known == word) {
            continue;
        }
        let uses = uses(db, word, 1000)?;
        let (Some(first), Some(last)) = (uses.first(), uses.last()) else { continue };
        let span = if uses.len() < 1000 { newest } else { first - last };
        found.push((word.clone(), (span.max(1) as f64 / uses.len() as f64).ln().max(0.) + 0.1));
    }
    found.sort_by(|a, b| b.1.total_cmp(&a.1));
    Ok(found)
}
fn uses(db: &rusqlite::Connection, word: &str, limit: usize) -> Result<Vec<i64>> {
    let mut sql = db.prepare_cached(
        "SELECT rowid FROM episodes_fts WHERE episodes_fts MATCH ? ORDER BY rowid DESC LIMIT ?",
    )?;
    let rows = sql.query_map(params![format!("\"{word}\""), limit as i64], |r| r.get(0))?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}
struct Message {
    id: String,
    conversation: (String, String),
    /// Weight of the query words found together, and of query pairs that stand side by side.
    score: f64,
    /// Every known query word stands in one place.
    whole: bool,
    at: usize,
}
/// The best place of a message: where most query weight stands within a few words.
fn place(text: &str, query: &[String], weights: &HashMap<&str, f64>) -> (f64, bool, usize) {
    let words = positions(text);
    let hits: Vec<(usize, usize, &str)> = words
        .iter()
        .enumerate()
        .filter(|(_, (_, word))| weights.contains_key(word.as_str()))
        .map(|(n, (at, word))| (n, *at, word.as_str()))
        .collect();
    let width = query.len() * 2 + SLACK;
    let mut best = (0., false, 0);
    let mut count = HashMap::<&str, usize>::new();
    let (mut sum, mut end) = (0., 0);
    for (first, hit) in hits.iter().enumerate() {
        while end < hits.len() && hits[end].0 - hit.0 < width {
            let seen = count.entry(hits[end].2).or_default();
            sum += if *seen == 0 { weights[hits[end].2] } else { 0. };
            *seen += 1;
            end += 1;
        }
        let pairs: f64 = hits[first..end]
            .windows(2)
            .filter(|w| w[1].0 == w[0].0 + 1 && query.windows(2).any(|q| q[0] == w[0].2 && q[1] == w[1].2))
            .map(|w| weights[w[0].2].min(weights[w[1].2]))
            .sum();
        if sum + pairs > best.0 {
            best = (sum + pairs, count.values().filter(|n| **n > 0).count() == weights.len(), hit.1);
        }
        let seen = count.get_mut(hit.2).unwrap();
        *seen -= 1;
        sum -= if *seen == 0 { weights[hit.2] } else { 0. };
    }
    best
}
impl Retrieval {
    /// Whether this recall also looks at the messages: an explicit question of two or more
    /// words, without a filter that raw messages cannot answer.
    pub(super) fn asks_messages(request: &RecallRequest, period: bool) -> bool {
        !request.automatic && request.scope.is_none() && !period && request.effort != "cheap"
            && unicode::name_tokens(&request.query).len() >= 2
    }
    /// Messages answering the query, best first, at most one per conversation. True beside
    /// one that holds every query word in one place.
    pub(super) fn messages(inputs: &PassInputs<'_, '_, '_>, near: Vec<SearchHit>) -> Result<Vec<(Value, bool)>> {
        let PassInputs { tx, db, request, limit, deadline, score, timings, .. } = *inputs;
        if !Self::asks_messages(request, inputs.period.is_some()) {
            return Ok(Vec::new());
        }
        let started = Instant::now();
        let soft = started + (deadline.saturating_duration_since(started) / 3).min(BUDGET);
        let mut found = Vec::new();
        let searched = bounded(db, soft, deadline, || Self::messages_by_words(inputs, soft, &mut found));
        match searched {
            Err(error) if soft_bound(&error) && Instant::now() < deadline => {
                timings.archive_incomplete("deadline");
            }
            searched => searched?,
        }
        let mut rows = Vec::new();
        for (id, at, whole) in found {
            let Some(historical) = Self::raw_fallback_state(tx, &id)? else { continue };
            if let Some(mut row) = records::passage_at(tx, &id, at, historical)? {
                records::merge(&mut row, json!({"score":TEXT_FLOOR+0.25,"cosine":null,"match":"keyword"}));
                rows.push((row, whole));
            }
        }
        rows.truncate(MAX_CANDIDATES);
        for hit in near.into_iter().filter(|hit| f64::from(hit.cosine) >= TEXT_FLOOR) {
            let episode: Option<String> = db
                .query_row("SELECT episode_id FROM episode_chunks WHERE id=?", [&hit.target], |r| r.get(0))
                .optional()?;
            let Some(episode) = episode else { continue };
            let Some(historical) = Self::raw_fallback_state(tx, &episode)? else { continue };
            let Some(mut row) = hydrate(tx, &hit, historical)? else { continue };
            let near = json!({"score":f64::from(hit.cosine)+0.25,"cosine":hit.cosine,"match":"hybrid"});
            match rows.iter_mut().find(|(old, _)| old["episode_id"] == row["episode_id"]) {
                Some((old, _)) if old["cosine"].is_null() => records::merge(old, near),
                Some(_) => {}
                None => {
                    records::merge(&mut row, near);
                    records::merge(&mut row, json!({"score":hit.cosine,"match":"semantic"}));
                    rows.push((row, false));
                }
            }
        }
        rows.retain(|(row, _)| row["text"].as_str().is_some_and(|text| !text.trim().is_empty()));
        let mut ranked = Vec::new();
        for batch in rows.chunks(MAX_CANDIDATES) {
            let texts: Vec<&str> = batch.iter().map(|(row, _)| row["text"].as_str().unwrap_or("")).collect();
            let logits = match score {
                Some(score) => score(&texts, deadline)?,
                None => vec![0.; texts.len()],
            };
            if logits.len() != texts.len() || logits.iter().any(|v| !v.is_finite()) {
                return Err(invalid_logits());
            }
            for ((row, whole), logit) in batch.iter().zip(logits) {
                // The words themselves are the answer to a question that quotes them.
                if *whole || f64::from(logit) >= SEMANTIC_TEXT_LOGIT_FLOOR {
                    ranked.push((row.clone(), *whole, logit));
                }
            }
        }
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.2.total_cmp(&a.2)));
        let mut conversations = HashSet::new();
        ranked.retain(|(row, ..)| {
            conversations.insert((row["source"].to_string(), row["conversation_id"].to_string()))
        });
        ranked.truncate(limit);
        Ok(ranked.into_iter().map(|(row, whole, _)| (row, whole)).collect())
    }
    /// (episode, position, whole) of the messages with the most query weight in one place.
    fn messages_by_words(
        inputs: &PassInputs<'_, '_, '_>,
        until: Instant,
        found: &mut Vec<(String, usize, bool)>,
    ) -> Result<()> {
        let PassInputs { db, request, deadline, .. } = *inputs;
        let query: Vec<String> = positions(&request.query).into_iter().map(|(_, word)| word).collect();
        let words = weights(db, &query)?;
        if words.is_empty() {
            return Ok(());
        }
        let mut order = Vec::new();
        let every = Instant::now() + EVERY_WORD;
        let all = bounded(db, every.min(until), deadline, || {
            let mut sql = db.prepare_cached(&format!(
                "SELECT e.seq FROM episodes_fts CROSS JOIN episodes e ON e.seq=episodes_fts.rowid \
                 WHERE episodes_fts MATCH ? AND e.kind IN('user','assistant') AND {RAW_FALLBACK} \
                 ORDER BY episodes_fts.rowid DESC LIMIT {}",
                READ / 2
            ))?;
            let query = words.iter().map(|(word, _)| format!("\"{word}\"")).collect::<Vec<_>>().join(" ");
            let mut rows = sql.query([query])?;
            while let Some(row) = rows.next()? {
                order.push(row.get::<_, i64>(0)?);
            }
            Ok(())
        });
        match all {
            Err(error) if soft_bound(&error) => {}
            all => all?,
        }
        // `bounded` restored the outer limit; this search keeps its own.
        db.progress_handler(1000, Some(move || Instant::now() >= until));
        let mut weight = HashMap::<i64, f64>::new();
        for (word, heavy) in words.iter().take(WORDS) {
            for seq in uses(db, word, USES)? {
                *weight.entry(seq).or_default() += heavy;
            }
        }
        let mut heavy: Vec<(i64, f64)> = weight.into_iter().collect();
        heavy.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
        order.extend(heavy.into_iter().take(LOOKED_UP).map(|(seq, _)| seq));
        let mut seen = HashSet::new();
        order.retain(|seq| seen.insert(*seq));
        let known: HashMap<&str, f64> = words.iter().map(|(word, heavy)| (word.as_str(), *heavy)).collect();
        let asked = query.join(" ");
        let mut sql = db.prepare_cached(&format!(
            "SELECT e.id,e.source,e.conversation_id,e.text FROM episodes e WHERE e.seq=? AND \
             e.kind IN('user','assistant') AND {RAW_FALLBACK}"
        ))?;
        let mut messages = Vec::new();
        let mut texts = HashSet::new();
        for seq in order {
            if messages.len() >= READ || Instant::now() >= until {
                break;
            }
            let row = sql
                .query_row([seq], |r| {
                    Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?, r.get::<_, String>(3)?))
                })
                .optional()?;
            let Some((id, source, conversation, text)) = row else { continue };
            // The question itself, just captured, is not its answer; nor is a second copy.
            let said = positions(&text).into_iter().take(80).map(|(_, w)| w).collect::<Vec<_>>().join(" ");
            if said == asked || !texts.insert(said) {
                continue;
            }
            let (score, whole, at) = place(&text, &query, &known);
            messages.push(Message { id, conversation: (source, conversation), score, whole, at });
        }
        messages.sort_by(|a, b| b.whole.cmp(&a.whole).then_with(|| b.score.total_cmp(&a.score)));
        let mut conversations = HashSet::new();
        messages.retain(|message| conversations.insert(message.conversation.clone()));
        found.extend(messages.into_iter().take(SCORED).map(|m| (m.id, m.at, m.whole)));
        Ok(())
    }
    /// How many of the last places a full result keeps for messages: a memory answers a
    /// question better than the words around it, so the first ones stay.
    pub(super) fn message_places(limit: usize, found: usize) -> usize {
        found.min(limit / 3)
    }
}
