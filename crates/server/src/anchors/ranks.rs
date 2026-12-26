//! Scratch for one read snapshot. Both the exact and partial name queries must
//! exclude forgotten runs before applying their posting limit.
use super::*;
use memento_ann::eligibility::UNDECIDED_CANDIDATE;
use rusqlite::ToSql;
use std::cell::OnceCell;

pub(super) struct Reads {
    pub(super) enabled: bool,
    snapshot: OnceCell<Option<Snapshot>>,
}
impl Default for Reads {
    fn default() -> Self {
        Self {
            enabled: std::env::var("MEMENTO_FAST_NAME_READS").is_ok_and(|v| v == "1"),
            snapshot: OnceCell::new(),
        }
    }
}

struct Snapshot {
    runs: String,
    // The period index ignores forgotten evidence. Name ordering historically
    // includes it. Also use the original query for evidence newer than the mark.
    original: Option<HashSet<String>>,
}
impl Snapshot {
    fn load(db: &Connection) -> Result<Option<Self>> {
        // A large forget or a date backlog must not turn a lookup into a full scan.
        let mut gone = db.prepare_cached(
            "WITH gone AS MATERIALIZED (SELECT DISTINCT e.id FROM forgotten_sources f CROSS JOIN episodes e \
             ON e.source=f.source AND e.event_id=f.event_id LIMIT 513) \
             SELECT 0,id FROM gone UNION ALL \
             SELECT 1,r.id FROM gone CROSS JOIN extraction_runs r ON r.episode_id=gone.id UNION ALL \
             SELECT 2,g.target FROM gone CROSS JOIN graph_evidence g ON g.episode_id=gone.id LIMIT 5001",
        )?;
        let mut forgotten = gone.query([])?;
        let mut runs = Vec::new();
        let mut original = HashSet::new();
        let mut episodes = 0;
        let mut n = 0;
        while let Some(row) = forgotten.next()? {
            n += 1;
            match row.get::<_, i64>(0)? {
                0 => episodes += 1,
                1 => runs.push(row.get::<_, String>(1)?),
                _ => {
                    original.insert(row.get::<_, String>(1)?);
                }
            }
            if episodes > 512 || n > 5000 {
                return Ok(None);
            }
        }
        let have_dates: bool = db.query_row(
            "SELECT count(*)=2 FROM sqlite_schema WHERE type='table' AND name IN ('memory_dates_marks_v1','memory_dates_v1')",
            [], |r| r.get(0)
        )?;
        let mark = if have_dates {
            db.query_row(
                "SELECT mark FROM memory_dates_marks_v1 WHERE feed='evidence' \
                 AND mark <= (SELECT coalesce(max(rowid),0) FROM graph_evidence)",
                [],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
        } else {
            None
        };
        let mut usable = false;
        if let Some(mark) = mark {
            let mut q =
                db.prepare_cached("SELECT target FROM graph_evidence WHERE rowid>? LIMIT 5001")?;
            let mut count = 0;
            for id in q.query_map([mark], |r| r.get::<_, String>(0))? {
                original.insert(id?);
                count += 1;
            }
            usable = count <= 5000;
        }
        Ok(Some(Self {
            runs: serde_json::to_string(&runs)?,
            original: usable.then_some(original),
        }))
    }
}

const COUNT: &str = "(SELECT count(*) FROM graph_evidence g WHERE g.target=n.id AND g.version=n.version) AS evidence_count";
const DATE: &str = "(SELECT max(julianday(e.occurred_at)) FROM graph_evidence g JOIN episodes e ON e.id=g.episode_id WHERE g.target=c.id AND g.version=1 AND e.occurred_at IS NOT NULL) AS source_at";
impl Reads {
    fn snapshot(&self, db: &Connection) -> Result<Option<&Snapshot>> {
        if !self.enabled {
            return Ok(None);
        }
        if self.snapshot.get().is_none() {
            let _ = self.snapshot.set(Snapshot::load(db)?);
        }
        Ok(self.snapshot.get().and_then(Option::as_ref))
    }
    pub(super) fn candidates(
        &self,
        db: &Connection,
        args: &[&dyn ToSql],
        sql: impl FnOnce(&str) -> String,
    ) -> Result<Vec<Value>> {
        let Some(snapshot) = self.snapshot(db)? else {
            return rows(db, &sql(ACTIVE_CANDIDATE), args);
        };
        if snapshot.runs == "[]" {
            return rows(db, &sql(UNDECIDED_CANDIDATE), args);
        }
        let mut params = args.to_vec();
        params.push(&snapshot.runs);
        let active = format!(
            "{UNDECIDED_CANDIDATE} AND c.run_id NOT IN (SELECT value FROM json_each(?{}))",
            params.len()
        );
        rows(db, &sql(&active), params.as_slice())
    }
    // Keep column positions, including those moved by ordered-map removal.
    pub(super) fn count(&self) -> &'static str {
        if self.enabled {
            "NULL AS evidence_count"
        } else {
            COUNT
        }
    }
    pub(super) fn date(&self) -> &'static str {
        if self.enabled {
            "NULL AS source_at"
        } else {
            DATE
        }
    }
    /// Read ranking keys for surviving rows only. The full rows are also reused
    /// in the additive pass, where a previously unopposed name can have a rival.
    pub(super) fn rank(&self, db: &Connection, item: &mut Value) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }
        let id = item["id"].as_str().unwrap();
        if item["tier"] == "durable" {
            let n: i64 = db
                .prepare_cached("SELECT count(*) FROM graph_evidence WHERE target=? AND version=?")?
                .query_row(params![id, item["version"].as_i64()], |r| r.get(0))?;
            item["evidence_count"] = json!(n);
        } else {
            let cached = self
                .snapshot(db)?
                .and_then(|s| s.original.as_ref())
                .is_some_and(|ids| !ids.contains(id));
            let date: Option<f64> = if cached {
                db.prepare_cached(
                    "SELECT latest FROM memory_dates_v1 WHERE id=? AND kind=1 LIMIT 1",
                )?
                .query_row([id], |r| r.get(0))
                .optional()?
            } else {
                None
            };
            let date = match date {
                Some(date) => Some(date),
                None => db.prepare_cached("SELECT max(julianday(e.occurred_at)) FROM graph_evidence g JOIN episodes e ON e.id=g.episode_id WHERE g.target=? AND g.version=1 AND e.occurred_at IS NOT NULL")?
                    .query_row([id], |r| r.get(0))?,
            };
            item["source_at"] = json!(date);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rare_word_does_not_admit_an_instruction_as_a_second_match() -> Result<()> {
        let (_dir, store, live) = population_store(&[]);
        store.write(|tx| {
            let db = tx.sql();
            db.execute_batch(
                "INSERT INTO episodes(seq,id,source,event_id,conversation_id,kind,text,metadata,captured_at)
                 VALUES (2,'legacy','native:fixture:codex','e','c','developer','rule','{}','2026-01-01');
                 INSERT INTO node_versions VALUES
                    ('one',1,'c0','project','Meadow East','active',NULL,NULL,NULL,0,'[]'),
                    ('two',1,'c0','project','Meadow West','active',NULL,NULL,NULL,0,'[]');
                 INSERT INTO vector_items(target,kind,version) SELECT id,'node',1 FROM node_versions;",
            )?;
            let vector = 1f32.to_le_bytes().repeat(768);
            db.execute("INSERT INTO vector_blobs(seq,embedding,current,generation,tier) SELECT seq,?,1,0,'hot' FROM vector_items", [vector])?;
            db.execute("INSERT INTO graph_evidence VALUES ('one',1,?,0,1,'P'),('two',1,'legacy',0,1,'r')", [&live])?;
            Ok(())
        })?;
        store.read(|tx| {
            for enabled in [false, true] {
                let mut population = NamePopulation::default();
                population.reads.enabled = enabled;
                let found = partials(
                    tx.sql(),
                    "meadow",
                    &[1.; 768],
                    None,
                    0.,
                    &mut population,
                    false,
                )?;
                assert_eq!(found.len(), 1);
                assert_eq!(found[0].item["id"], "one");
                assert_eq!(found[0].item["evidence_count"], 1);
            }
            Ok(())
        })
    }

    #[test]
    fn stale_missing_and_forgotten_dates_keep_the_original_order() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let store = memento_core::Store::open(dir.path().join("data"))?;
        store.write(|tx| {
            tx.sql().execute_batch(
                "INSERT INTO episodes(seq,id,source,event_id,conversation_id,kind,text,occurred_at,metadata,captured_at)
                 VALUES (1,'a','test','a','c','user','one','2026-01-01','{}','2026-01-01'),
                        (2,'b','test','b','c','user','two','2026-02-01','{}','2026-02-01'),
                        (3,'c','test','c','c','user','three','2026-03-01','{}','2026-03-01');
                 INSERT INTO extraction_runs VALUES ('live','x','a','v','fixture','[]','{}','2026-01-01'),
                                                    ('gone','x','b','v','fixture','[]','{}','2026-02-01');
                 INSERT INTO forgotten_sources VALUES ('test','b','hidden','x');
                 INSERT INTO candidates SELECT column1,column2,'entity','project','Meadow','fixture',
                     NULL,NULL,1,NULL,NULL,'[]' FROM (VALUES ('hidden','gone'),('fresh','live'),
                     ('mixed','live'),('new','live'),('missing','live'),('unknown','live'));
                 INSERT INTO graph_evidence VALUES ('fresh',1,'a',0,3,'one'),('mixed',1,'a',0,3,'one'),
                     ('mixed',1,'b',0,3,'two'),('new',1,'a',0,3,'one'),('missing',1,'a',0,3,'one');
                 UPDATE memory_dates_marks_v1 SET mark=(SELECT max(rowid) FROM graph_evidence) WHERE feed='evidence';
                 INSERT INTO memory_dates_v1 SELECT id,1,-1,julianday('2026-01-01'),1 FROM candidates
                     WHERE id IN ('fresh','mixed','new');
                 INSERT INTO graph_evidence VALUES ('new',1,'c',0,5,'three');",
            )?;
            Ok(())
        })?;
        store.read(|tx| {
            let db = tx.sql();
            let read = |enabled| -> Result<Vec<Value>> {
                let reads = Reads { enabled, snapshot: OnceCell::new() };
                let date = reads.date();
                let mut result = reads.candidates(db, params!["Meadow"], |active| format!(
                    "SELECT c.id,'candidate' AS tier,{date} FROM candidates c WHERE c.text=?1 AND {active} ORDER BY c.rowid LIMIT 5"
                ))?;
                for item in &mut result {
                    reads.rank(db, item)?;
                }
                result.sort_by(anchor_order);
                Ok(result)
            };
            let result = read(true)?;
            assert_eq!(result, read(false)?);
            assert_eq!(result.iter().map(|v|v["id"].as_str().unwrap()).collect::<Vec<_>>(),
                ["new","mixed","fresh","missing","unknown"]);
            assert!(result.last().unwrap()["source_at"].is_null());
            Ok(())
        })?;
        Ok(())
    }
}
