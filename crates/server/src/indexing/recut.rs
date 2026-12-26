//! Optional one-shot repair of listed, previously missed dialogue spans.
use super::*;
use memento_core::ReadTxn;
use std::{collections::BTreeMap, path::Path};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    episode_id: String,
    start: usize,
    end: usize,
}

impl Entry {
    fn check(&self, tx: &ReadTxn<'_>) -> Result<(String, Option<String>)> {
        let id = &self.episode_id;
        let (eligible, forgotten, prepared): (bool, bool, bool) = tx.sql().query_row(
            "SELECT kind='user' AND coalesce(json_extract(metadata,'$.extraction_mode'),'message')='message' AND \
             coalesce(json_extract(metadata,'$.evidence_eligible'),1)<>0, EXISTS(SELECT 1 FROM forgotten_sources f \
             WHERE f.source=e.source AND f.event_id=e.event_id), EXISTS(SELECT 1 FROM episode_chunks x \
             WHERE x.episode_id=e.id) FROM episodes e WHERE id=?", [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?.ok_or(Error::Validation("missing"))?;
        if !eligible { return Err(Error::Validation("ineligible")); }
        if forgotten { return Err(Error::Validation("forgotten")); }
        // A first chunk here would make prepare() skip the rest of the message.
        if !prepared { return Err(Error::Validation("unprepared")); }
        let text = tx.original_text(id)?.ok_or(Error::Validation("missing"))?;
        let mut speech = speech::Speech::new("user", &text);
        let matches = |s: &speech::Span| (s.start, s.end) == (self.start, self.end);
        let peer = speech.spans.iter().find(|s| matches(s)).ok_or(Error::Validation("span"))?.peer.clone();
        if let Some(peer) = &peer {
            speech.unique_checked(tx, id, peer)?;
            if !speech.spans.iter().any(matches) { return Err(Error::Validation("owner")); }
        }
        Ok((CharSpan { start: self.start, end: self.end }.slice(&text)?, peer))
    }

    fn piece(&self, db: &Connection, start: usize, end: usize) -> Result<Option<(String, bool)>> {
        Ok(db.query_row("SELECT x.id,coalesce(b.current,0) FROM episode_chunks x LEFT JOIN vector_items i \
            ON i.target=x.id AND i.kind='episode' AND i.version=1 LEFT JOIN vector_blobs b ON b.seq=i.seq \
            WHERE x.episode_id=? AND x.start=? AND x.end=?", params![self.episode_id, start, end],
            |r| Ok((r.get(0)?, r.get(1)?))).optional()?)
    }
}

impl Indexer {
    pub(crate) fn recut(&self) {
        if let Some(path) = std::env::var_os("MEMENTO_RECUT_LIST") {
            eprintln!("recut {}", self.recut_file(Path::new(&path)));
        }
    }

    fn recut_file(&self, path: &Path) -> Value {
        let (mut entries, mut added, mut done) = (0usize, 0usize, 0usize);
        let mut skipped = BTreeMap::<_, usize>::new();
        if let Ok(meta) = path.symlink_metadata() && meta.is_file() && meta.len() <= 4 * 1024 * 1024
            && let Ok(bytes) = std::fs::read(path) {
            for line in bytes.split_inclusive(|&b| b == b'\n') {
                if self.stop.load(Ordering::Acquire) { break; }
                entries += 1;
                let result = serde_json::from_slice::<Entry>(line).ok().filter(|_| line.trim_ascii().starts_with(b"{"))
                    .ok_or(Error::Validation("line"))
                    .and_then(|entry| self.recut_entry(entry));
                match result {
                    Ok(0) => done += 1,
                    Ok(n) => added += n,
                    Err(Error::Validation(reason)) => *skipped.entry(reason).or_default() += 1,
                    Err(_) => *skipped.entry("error").or_default() += 1,
                }
            }
        } else {
            skipped.insert("file", 1);
        }
        json!({"entries":entries, "added_pieces":added, "done":done, "skipped":skipped})
    }

    fn recut_entry(&self, entry: Entry) -> Result<usize> {
        let id = &entry.episode_id;
        let (part, _) = self.store.read(|tx| entry.check(tx))?;
        let mut pieces = Vec::new();
        for (start, end) in self.model.chunks(&part)? {
            let (left, right) = (entry.start + start, entry.start + end);
            if self.store.read(|tx| entry.piece(tx.sql(), left, right))?.is_some_and(|(_, current)| current) { continue; }
            let vector = self.model.encode(&CharSpan { start, end }.slice(&part)?)?;
            let norm = vector.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>().sqrt();
            if !norm.is_finite() || (norm - 1.).abs() > 0.001 { return Err(Error::Validation("vector")); }
            pieces.push((left, right, vector));
        }
        if pieces.is_empty() { return Ok(0); }
        self.store.write(|tx| {
            let (actual, peer) = entry.check(&tx.read_view()?)?;
            if actual != part { return Err(Error::Validation("changed")); }
            // Replay old decisions too: a new ordinary piece can displace a fallback.
            let mut old = tx.sql().prepare("SELECT i.seq FROM (SELECT ?1 AS id UNION SELECT e.id FROM episodes_fts \
                JOIN episodes e ON e.seq=episodes_fts.rowid WHERE episodes_fts MATCH ?2) a \
                CROSS JOIN episode_chunks x ON x.episode_id=a.id CROSS JOIN vector_items i ON i.target=x.id \
                AND i.kind='episode' AND i.version=1")?;
            let mut added = 0;
            for (start, end, vector) in pieces {
                let chunk = match entry.piece(tx.sql(), start, end)? {
                    Some((_, true)) => continue,
                    Some((chunk, false)) => chunk,
                    None => {
                        let chunk = format!("e_{}", &raw::sha256(format!("{id}:{start}:{end}").as_bytes())[..32]);
                        tx.sql().execute("INSERT INTO episode_chunks VALUES(?,?,?,?)", params![chunk, id, start, end])?;
                        chunk
                    }
                };
                if added == 0 {
                    for seq in old.query_map(params![id, format!("\"{}\"", peer.as_deref().unwrap_or(""))], |r| r.get(0))? {
                        tx.touch_vector(seq?, Tier::Cold)?;
                    }
                }
                Self::commit_index_tx(tx, &json!({"id":chunk,"kind":"episode","version":1}), &vector, &[])?;
                if !matches!(entry.piece(tx.sql(), start, end)?, Some((_, true))) {
                    return Err(Error::Validation("inactive"));
                }
                added += 1;
            }
            Ok(added)
        })
    }
}

#[cfg(test)]
mod tests;
