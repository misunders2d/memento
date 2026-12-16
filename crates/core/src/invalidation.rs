//! Explicit equivalents of the former ann.py dependency selectors. No invalidation triggers.
//! Call before destructive joins vanish and after moved/replaced associations as applicable.
use crate::{EventFence, Result, WriteTxn};
fn targets(ids: &str) -> String {
    // Every extracted window and changed target passes here under the writer.
    // Start at the affected parents, then probe their segment vectors by ID.
    // Otherwise SQLite can walk every media vector for each unrelated update.
    format!(
        "SELECT i.seq FROM vector_items i WHERE i.target IN({ids}) UNION SELECT i.seq FROM \
        segments s CROSS JOIN vector_items i ON s.id=i.target WHERE i.kind='segment' AND s.node_id \
        IN({ids})"
    )
}
fn sha(expression: &str) -> String {
    targets(&format!(
        "SELECT node_id FROM captured_media WHERE sha256={expression} UNION SELECT node_id FROM \
        media_files WHERE sha256={expression}"
    ))
}

fn episodes(ids: &str) -> String {
    format!(
        "SELECT i.seq FROM vector_items i JOIN episode_chunks x ON x.id=i.target WHERE \
            i.kind='episode' AND x.episode_id IN({ids}) UNION {} UNION SELECT i.seq FROM vector_items i \
            JOIN candidates c ON c.id=i.target JOIN extraction_runs r ON r.id=c.run_id WHERE \
            i.kind='candidate' AND r.episode_id IN({ids}) UNION {}",
        targets(&format!(
            "SELECT target FROM graph_evidence WHERE episode_id IN({ids})"
        )),
        targets(&format!(
            "SELECT cm.node_id FROM captured_media cm JOIN captured_media_refs r ON r.sha256=cm.sha256 \
            WHERE r.episode_id IN({ids})"
        ))
    )
}
impl WriteTxn<'_, '_> {
    pub fn touch_target(&self, id: &str) -> Result<Vec<EventFence>> {
        self.touch_selected(&targets("SELECT ?1"), [id])
    }
    pub fn touch_episode(&self, id: &str) -> Result<Vec<EventFence>> {
        self.touch_selected(&episodes("SELECT ?1"), [id])
    }
    pub fn touch_source(&self, source: &str, event_id: &str) -> Result<Vec<EventFence>> {
        self.touch_selected(
            &episodes("SELECT id FROM episodes WHERE source=?1 AND event_id=?2"),
            [source, event_id],
        )
    }
    pub fn touch_media(&self, sha256: &str) -> Result<Vec<EventFence>> {
        self.touch_selected(&sha("?1"), [sha256])
    }
    pub fn touch_type(&self, name: &str) -> Result<Vec<EventFence>> {
        self.touch_selected(&targets("SELECT id FROM node_versions WHERE type=?1 UNION SELECT id FROM candidates WHERE type=?1"), [name])
    }
    pub fn touch_conversation(
        &self,
        source: &str,
        conversation_id: &str,
    ) -> Result<Vec<EventFence>> {
        // Raw storage is independent of parking. Parking still changes eligibility;
        // both-tier events remove any old Hot point and refresh the Cold payload.
        self.sql().execute("UPDATE vector_blobs SET tier='cold' WHERE seq IN(SELECT i.seq FROM vector_items i JOIN \
            episode_chunks x ON x.id=i.target JOIN episodes e ON e.id=x.episode_id WHERE \
            i.kind='episode' AND e.source=?1 AND e.conversation_id=?2)", [source, conversation_id])?;
        self.touch_selected(
            &episodes("SELECT id FROM episodes WHERE source=?1 AND conversation_id=?2"),
            [source, conversation_id],
        )
    }
    pub fn touch_run(&self, id: &str) -> Result<Vec<EventFence>> {
        self.touch_selected(&targets("SELECT id FROM candidates WHERE run_id=?1"), [id])
    }
    pub fn touch_segment(&self, id: &str) -> Result<Vec<EventFence>> {
        self.touch_selected(
            &targets("SELECT ?1 UNION SELECT node_id FROM segments WHERE id=?1"),
            [id],
        )
    }
    pub fn touch_forgotten_target(&self, id: &str) -> Result<Vec<EventFence>> {
        self.touch_selected(
            &format!("{} UNION {}", targets("SELECT ?1"), targets("SELECT node_id FROM captured_media WHERE sha256 IN(SELECT sha256 FROM media_files WHERE \
                node_id=?1)")),
            [id],
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::StatementStatus;

    #[test]
    fn target_and_run_only_visit_their_own_media_vectors() {
        let temp = tempfile::tempdir().unwrap();
        let store = crate::Store::open(temp.path().join("data")).unwrap();
        store.write(|tx| {
            tx.sql().execute_batch(
                "INSERT INTO segments VALUES('part','parent','text','abc','sha',NULL,NULL,NULL,NULL,NULL,'sha');
                 INSERT INTO candidates VALUES('parent','run','memory','knowledge','abc','',NULL,NULL,1,NULL,NULL,'[]');
                 INSERT INTO vector_items VALUES(1,'parent','node',1),(2,'part','segment',1),
                    (3,'part','segment',2),(4,'part','node',1);
                 WITH RECURSIVE k(i) AS (VALUES(5) UNION ALL SELECT i+1 FROM k WHERE i<10000)
                 INSERT INTO vector_items SELECT i,'other-'||i,'segment',1 FROM k;"
            )?;
            for (selector, key) in [
                ("SELECT ?1", "parent"),
                ("SELECT id FROM candidates WHERE run_id=?1", "run"),
            ] {
                let mut query = tx.sql().prepare(&targets(selector))?;
                let rows = query.query_map([key], |r| r.get::<_, i64>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                assert_eq!(rows, [1, 2, 3]);
                assert!(query.get_status(StatementStatus::VmStep) < 1000);
            }
            assert_eq!(tx.touch_target("parent")?.len(), 6);
            assert_eq!(tx.touch_run("run")?.len(), 6);
            assert!(tx.touch_target("missing")?.is_empty());
            Ok(())
        }).unwrap();
    }
}
