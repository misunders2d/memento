//! Where the one-time removal of excluded raw chunks stands, kept across restarts.
//!
//! Without it every restart read the whole history again for hours beside live recall.
//! A small file in the data directory, not a table: backups and exports leave it out, and
//! a missing, damaged or foreign file only means the passes start over.
use memento_core::{Result, Store};
use rusqlite::OptionalExtension;
use serde_json::{Value, json};
use std::path::PathBuf;

/// Rename when the exclusion rule changes, so the passes run once more.
const FILE: &str = "index-cleanup-v1.json";
/// Batches between saves; a restart repeats at most this many.
const SAVE_EVERY: u32 = 32;

/// Next vector seq and next chunk rowid; `None` once that pass is done.
pub struct Cleanup {
    pub vectors: Option<i64>,
    pub chunks: Option<i64>,
    unsaved: u32,
}
impl Cleanup {
    pub fn load(store: &Store) -> Self {
        let (vectors, chunks) = Self::saved(store).unwrap_or((Some(i64::MIN), Some(i64::MIN)));
        Self {
            vectors,
            chunks,
            unsaved: 0,
        }
    }
    fn saved(store: &Store) -> Option<(Option<i64>, Option<i64>)> {
        let saved: Value = serde_json::from_slice(&std::fs::read(path(store)).ok()?).ok()?;
        if saved["db_uuid"].as_str()? != uuid(store).ok()? {
            return None;
        }
        let vectors = match &saved["vectors"] {
            Value::String(done) if done == "done" => None,
            next => Some(next.as_i64()?),
        };
        // `VACUUM` renumbers chunk rowids but keeps their order, so the chunk is saved by id.
        let chunks = match (&saved["chunks_done"], saved["chunk"].as_str()) {
            (Value::Bool(true), _) => None,
            (_, Some(id)) => Some(
                store
                    .read(|tx| {
                        Ok(tx
                            .sql()
                            .query_row("SELECT rowid FROM episode_chunks WHERE id=?", [id], |r| {
                                r.get(0)
                            })
                            .optional()?)
                    })
                    .ok()?
                    .unwrap_or(i64::MIN),
            ),
            _ => Some(i64::MIN),
        };
        Some((vectors, chunks))
    }
    /// Counts one finished batch; saves now and then, and always when a pass ends.
    pub fn advanced(&mut self, store: &Store, pass_done: bool) {
        self.unsaved += 1;
        if !pass_done && self.unsaved < SAVE_EVERY {
            return;
        }
        self.unsaved = 0;
        if self.save(store).is_err() {
            eprintln!("Index cleanup position was not saved; a restart repeats it");
        }
    }
    fn save(&self, store: &Store) -> Result<()> {
        let chunk: Option<String> = match self.chunks {
            Some(next) if next > i64::MIN => store.read(|tx| {
                Ok(tx
                    .sql()
                    .query_row(
                        "SELECT id FROM episode_chunks WHERE rowid>=? ORDER BY rowid LIMIT 1",
                        [next],
                        |r| r.get(0),
                    )
                    .optional()?)
            })?,
            _ => None,
        };
        let saved = json!({
            "db_uuid": uuid(store)?,
            "vectors": self.vectors.map_or(json!("done"), |next| json!(next)),
            "chunk": chunk,
            "chunks_done": self.chunks.is_none(),
        });
        let (path, temporary) = (path(store), path(store).with_extension("tmp"));
        std::fs::write(&temporary, saved.to_string())?;
        std::fs::rename(temporary, path)?;
        Ok(())
    }
}
fn path(store: &Store) -> PathBuf {
    store.data_dir().join(FILE)
}
fn uuid(store: &Store) -> Result<String> {
    store.read(|tx| {
        Ok(tx.sql().query_row(
            "SELECT db_uuid FROM runtime_state WHERE singleton=1",
            [],
            |r| r.get(0),
        )?)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;

    #[test]
    fn position_survives_a_restart_and_renumbered_chunks_but_not_another_database() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        let at = |store: &Store| {
            let cleanup = Cleanup::load(store);
            (cleanup.vectors, cleanup.chunks)
        };
        let start = Some(i64::MIN);
        assert_eq!(at(&store), (start, start));
        store
            .write(|tx| {
                for (rowid, id) in [(10, "a"), (20, "b"), (30, "c")] {
                    tx.sql().execute(
                        "INSERT INTO episode_chunks(rowid,id,episode_id,start,end) VALUES(?,?,'e',?,?)",
                        params![rowid, id, rowid, rowid],
                    )?;
                }
                Ok(())
            })
            .unwrap();
        // Saved only once enough batches passed, or when a pass ends.
        let mut cleanup = Cleanup::load(&store);
        cleanup.vectors = Some(512);
        cleanup.advanced(&store, false);
        assert_eq!(at(&store), (start, start));
        (1..SAVE_EVERY).for_each(|_| cleanup.advanced(&store, false));
        assert_eq!(at(&store), (Some(512), start));
        (cleanup.vectors, cleanup.chunks) = (None, Some(11));
        cleanup.advanced(&store, true);
        assert_eq!(at(&store), (None, Some(20)));
        // Compaction renumbers: the same chunk is found under its new rowid.
        store
            .write(|tx| {
                tx.sql().execute_batch(
                    "DROP TRIGGER episode_chunks_no_UPDATE;
                    UPDATE episode_chunks SET rowid=2 WHERE id='b';",
                )?;
                Ok(())
            })
            .unwrap();
        assert_eq!(at(&store), (None, Some(2)));
        cleanup.chunks = None;
        cleanup.advanced(&store, true);
        assert_eq!(at(&store), (None, None));
        // Another database's file, or a damaged one, starts over.
        let other = Store::open(dir.path().join("other")).unwrap();
        std::fs::copy(path(&store), path(&other)).unwrap();
        assert_eq!(at(&other), (start, start));
        std::fs::write(path(&store), "{").unwrap();
        assert_eq!(at(&store), (start, start));
    }
}
