//! Read piece metadata before any vector bytes. Dropping an entire page
//! must still advance the rebuild cursor. No new authoritative rows.
use super::{BATCH, ReadTxn, Result, speech::Speech};
use rusqlite::{OptionalExtension, params};
use std::collections::{BTreeSet, HashMap};

#[derive(Default)]
pub(super) struct Reader {
    last: Option<(String, Speech)>,
    first: HashMap<String, String>,
}
impl Reader {
    pub(super) fn page(
        &mut self,
        tx: &ReadTxn<'_>,
        after: Option<i64>,
    ) -> Result<(BTreeSet<i64>, Option<i64>)> {
        let mut ids = BTreeSet::new();
        let lower = match after {
            None => i64::MIN,
            Some(i64::MAX) => return Ok((ids, None)),
            Some(n) => n + 1,
        };
        let mut page = tx.sql().prepare_cached(
            "SELECT seq,kind,target FROM vector_items WHERE seq>=? ORDER BY seq LIMIT ?",
        )?;
        let mut rows = page.query(params![lower, BATCH])?;
        let mut last = None;
        while let Some(row) = rows.next()? {
            let seq = row.get::<_, i64>(0)?;
            last = Some(seq);
            if row.get::<_, String>(1)? != "episode" || self.keep(tx, &row.get::<_, String>(2)?)? {
                ids.insert(seq);
            }
        }
        Ok((ids, last))
    }

    pub(super) fn keep(&mut self, tx: &ReadTxn<'_>, target: &str) -> Result<bool> {
        let Some((id, start, end)) = tx
            .sql()
            .prepare_cached(
                "SELECT episode_id,start,end FROM episode_chunks WHERE id=? AND start<end",
            )?
            .query_row([target], |r| {
                Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()?
        else {
            return Ok(false);
        };
        if self.last.as_ref().is_none_or(|(last, _)| last != &id) {
            let kind = tx
                .sql()
                .prepare_cached(
                    "SELECT kind FROM episodes WHERE id=? AND kind IN ('user','assistant') AND \
                 coalesce(json_extract(metadata,'$.extraction_mode'),'message')='message' AND \
                 coalesce(json_extract(metadata,'$.evidence_eligible'),1)<>0",
                )?
                .query_row([&id], |r| r.get::<_, String>(0))
                .optional()?;
            let mut speech = Speech::default();
            if let Some(kind) = kind {
                let text = tx.original_text(&id)?.ok_or_else(super::unavailable)?;
                speech = Speech::new(&kind, &text);
                speech.unique(tx, &id, &mut self.first)?;
            }
            self.last = Some((id, speech));
        }
        Ok(self
            .last
            .as_ref()
            .unwrap()
            .1
            .keep(start, end, super::speech::STRICT))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{F32Blob, ModelSignature, Pool, Projection, Store, Tier};
    use memento_core::{VectorKind, VectorWrite};
    use std::{sync::atomic::AtomicBool, time::Duration};

    fn insert(store: &Store, seq: i64, text: &str, part: &str) -> Result<()> {
        store.write(|tx| {
            let id = seq.to_string();
            let chunk = format!("part-{seq}");
            let start = text[..text.find(part).unwrap()].chars().count();
            tx.sql().execute("INSERT INTO episodes(seq,id,source,event_id,conversation_id,kind,text,metadata,captured_at)
                VALUES (?1,?2,'test',?2,'c','assistant',?3,'{}','2026-01-01')", params![seq,id,text])?;
            tx.sql().execute("INSERT INTO episode_chunks VALUES(?,?,?,?)", params![chunk,id,start,start+part.chars().count()])?;
            tx.put_vector(&VectorWrite{seq, target:chunk,kind:VectorKind::Episode,version:1,current:true,tier:Tier::Cold,
                embedding:F32Blob::from_values(&[1.;768])?})?;
            Ok(())
        })
    }

    fn ids(index: &Projection) -> Result<Vec<i64>> {
        index.snapshot(false, true, |_, view| {
            let mut ids = view
                .search(
                    Tier::Cold,
                    &[1.; 768],
                    20,
                    "episode",
                    Pool::RawFallback,
                    None,
                    None,
                )?
                .into_iter()
                .map(|p| p.seq)
                .collect::<Vec<_>>();
            ids.sort();
            Ok(ids)
        })
    }

    #[test]
    fn a_page_with_no_dialogue_advances_to_the_first_complete_peer_copy() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data"))?;
        let peer = "Peer: part one";
        let first = format!(
            "## Conversation shared with you\n[message {}; author key ff] {peer}",
            "a".repeat(32)
        );
        let complete = format!(
            "{first}\n[message {}; author key aa] Peer: end",
            "b".repeat(32)
        );
        store.write(|tx| {
            tx.sql().execute("WITH RECURSIVE ids(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM ids WHERE n<?1)
                INSERT INTO episodes(seq,id,source,event_id,conversation_id,kind,text,metadata,captured_at)
                SELECT n,n,'test',n,'c','assistant',?2,'{}','2026-01-01' FROM ids",params![BATCH,first])?;
            tx.sql().execute("INSERT INTO episode_chunks SELECT 'x'||id,id,0,1 FROM episodes", [])?;
            tx.sql().execute("INSERT INTO vector_items SELECT rowid,id,'episode',1 FROM episode_chunks", [])?;
            Ok(())
        })?;
        insert(&store, BATCH as i64 + 1, &complete, peer)?;
        insert(&store, BATCH as i64 + 2, &complete, peer)?;
        store.read(|tx| {
            let mut reader = Reader::default();
            let (ids, at) = reader.page(tx, None)?;
            assert!(ids.is_empty());
            assert_eq!(at, Some(BATCH as i64));
            let (ids, _) = reader.page(tx, at)?;
            assert_eq!(ids, BTreeSet::from([BATCH as i64 + 1]));
            Ok(())
        })
    }

    #[test]
    fn filtered_rebuild_follow_restart_and_rollback_use_the_same_stored_vectors() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data"))?;
        let open =
            |enabled| Projection::open_with(store.clone(), ModelSignature::pinned(), enabled);
        let stop = AtomicBool::new(false);
        let plain = "ready";
        let review = r#"{"risk_level":"low","outcome":"allow"}"#;
        let peer = "Peer: check the order";
        let first = format!(
            "## Conversation shared with you\n[message {}; author key ff] {peer}",
            "a".repeat(32)
        );
        let complete = format!(
            "{first}\n[message {}; author key aa] Peer: end",
            "b".repeat(32)
        );
        let old = open(false)?;
        insert(&store, 1, plain, plain)?;
        insert(&store, 2, review, review)?;
        insert(&store, 3, &first, peer)?;
        insert(&store, 4, &complete, peer)?;
        old.rebuild(Tier::Cold, &stop)?;
        assert_eq!(ids(&old)?, [1, 2, 3, 4]);
        drop(old);
        let trial = open(true)?;
        trial.rebuild(Tier::Cold, &stop)?;
        assert_eq!(ids(&trial)?, [1, 4]);
        insert(&store, 5, &complete, peer)?;
        insert(&store, 6, review, review)?;
        insert(&store, 7, plain, plain)?;
        assert!(trial.synchronize(Tier::Cold)?);
        assert_eq!(ids(&trial)?, [1, 4, 7]);
        assert!(!trial.due(Tier::Cold, Duration::from_secs(3600))?);
        drop(trial);
        let again = open(true)?;
        assert!(again.synchronize(Tier::Cold)?);
        assert_eq!(ids(&again)?, [1, 4, 7]);
        store.write(|tx| {
            tx.sql().execute(
                "INSERT INTO forgotten_sources VALUES('test','4','part-4','c')",
                [],
            )?;
            tx.touch_source("test", "4")?;
            Ok(())
        })?;
        assert!(again.synchronize(Tier::Cold)?);
        assert_eq!(ids(&again)?, [1, 7]);
        drop(again);
        let original = open(false)?;
        assert!(original.synchronize(Tier::Cold)?);
        assert_eq!(ids(&original)?, [1, 2, 3, 5, 6, 7]);
        assert_eq!(
            store.read(|tx| Ok(tx.sql().query_row(
                "SELECT count(*) FROM vector_blobs",
                [],
                |r| r.get::<_, i64>(0)
            )?))?,
            7
        );
        Ok(())
    }
}
