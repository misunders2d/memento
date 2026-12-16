//! Long literal ORs. SQLite's default FTS5 rank is the negative sum of
//! independent BM25 phrase contributions. Reading one posting list per
//! distinct phrase avoids visiting every phrase for every matching row.
use super::{Result, check};
use rusqlite::Connection;
use std::{collections::HashMap, time::Instant};

// Per source, per read. Bound scratch even for sparse historical rowids.
// Fall back to SQLite's original rank stream for an out-of-range index.
const MAX_ROWS: usize = 1 << 20;
const MAX_SAVED: usize = 1 << 19;

// The native stream is cheaper for short prompts. Only literal(query, true)
// supplies this input: its quoted terms contain no whitespace, even for "OR".
pub(super) fn phrases(query: &str) -> Option<Vec<&str>> {
    const MIN_TERMS: usize = 96;
    let parts = query.split(" OR ");
    parts.clone().nth(MIN_TERMS - 1)?;
    Some(parts.collect())
}

pub(super) fn ranked(
    db: &Connection,
    table: &str,
    phrases: &[&str],
    deadline: Instant,
) -> Result<Option<Vec<(i64, f64)>>> {
    let mut totals = Vec::<f64>::new();
    let mut repeats = HashMap::<&str, usize>::new();
    for &phrase in phrases {
        *repeats.entry(phrase).or_default() += 1;
    }
    let mut saved = HashMap::<&str, Vec<(usize, f64)>>::new();
    let mut room = MAX_SAVED;
    let mut statement = db.prepare_cached(&format!(
        "SELECT rowid,bm25({table}) FROM {table} WHERE {table} MATCH ?1"
    ))?;
    for &phrase in phrases {
        check(deadline)?;
        // Never deduplicate the contribution or multiply it by frequency.
        // SQLite accumulates doubles in query order, including repeats.
        if let Some(postings) = saved.get(phrase) {
            for &(id, rank) in postings {
                totals[id] += rank;
            }
            continue;
        }
        let mut keep = repeats[phrase] > 1 && room > 0;
        let mut copy = Vec::new();
        let mut rows = statement.query([phrase])?;
        while let Some(row) = rows.next()? {
            let id = row.get::<_, i64>(0)? as usize;
            if id >= MAX_ROWS {
                return Ok(None);
            }
            if id >= totals.len() {
                totals.resize(id + 1, 0.);
            }
            let rank = row.get::<_, f64>(1)?;
            totals[id] += rank;
            if keep {
                if copy.len() < room {
                    copy.push((id, rank));
                } else {
                    keep = false;
                }
            }
        }
        if keep {
            room -= copy.len();
            saved.insert(phrase, copy);
        }
    }
    drop(saved);
    check(deadline)?;
    // An actual phrase hit always has strictly negative BM25.
    let mut ranked: Vec<_> = totals
        .into_iter()
        .enumerate()
        .filter(|(_, score)| *score < 0.)
        .map(|(id, rank)| (id as i64, rank))
        .collect();
    ranked.sort_unstable_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)));
    check(deadline)?;
    Ok(Some(ranked))
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{keyword_rows, literal};
    use std::time::Duration;

    #[test]
    fn phrase_sums_are_bit_exact_with_sqlite_and_keep_scoped_boundary_ties() {
        let dir = tempfile::tempdir().unwrap();
        let store = memento_core::Store::open(dir.path().join("data")).unwrap();
        store.write(|tx| {
            tx.sql().execute_batch(r#"
                WITH RECURSIVE k(i) AS (VALUES(120) UNION ALL SELECT i-1 FROM k WHERE i>1)
                INSERT INTO node_versions SELECT printf('r%03d',i),1,'fixture','knowledge',
                    CASE WHEN i%4=0 THEN 'brass brass Rosé Open source'
                         WHEN i%5=0 THEN 'brass hinge Иван' ELSE 'brass hinge' END,
                    CASE WHEN i=4 THEN 'retired' ELSE 'active' END,NULL,NULL,NULL,0,
                    CASE WHEN i%2=0 THEN '["personal"]' ELSE '["professional"]' END FROM k;
                INSERT INTO forgotten_targets VALUES('r008','fixture','node');
                INSERT INTO captured_media VALUES('sha','image','f','indexed',NULL,'r012',NULL);
                INSERT INTO media_files VALUES('r016','hash','file','text','fixture');
                INSERT INTO segments VALUES('seg','r016','text','Brass hinge','hash',NULL,NULL,NULL,NULL,NULL,'hash');
                INSERT INTO candidates VALUES('cand','run','memory','knowledge','Rosé brass','',NULL,NULL,1,NULL,NULL,'["personal"]');
            "#)?;
            Ok(())
        }).unwrap();
        store.read(|tx| {
            let until = Instant::now() + Duration::from_secs(30);
            for prompt in [
                "brass rose Иван rose hinge rOsÉ Open-source --- ".repeat(16),
                "brass brass hinge \"quoted\" Open-source ИВАН   123 !!! ".repeat(15),
                "hinge... .. ' '  unknown 💡 ".repeat(21),
                "!! --- ... ".repeat(35),
            ] {
                let query = literal(&prompt, true);
                let terms = phrases(&query).unwrap();
                let ranks = ranked(tx.sql(), "node_fts", &terms, until)?.unwrap();
                let mut expected = tx.sql().prepare(
                    "SELECT rowid,rank FROM node_fts WHERE node_fts MATCH ?1 ORDER BY rank,rowid"
                )?;
                let native = expected.query_map([&query], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<rusqlite::Result<Vec<(i64, f64)>>>()?;
                assert_eq!(ranks, native);
                for scope in [None, Some("personal"), Some("professional")] {
                    for ids in [None, Some(r#"["r008","r012","r016","r006","cand","seg"]"#)] {
                        let original = keyword_rows(tx, &query, 3, scope, ids, None)?;
                        let new = keyword_rows(tx, &query, 3, scope, ids, Some(until))?;
                        assert_eq!(new, original);
                        assert!(new.iter().all(|(_, k, _)| !matches!(k.as_str(), "r004"|"r008"|"r012")));
                    }
                }
            }
            Ok(())
        }).unwrap();
    }

    #[test]
    fn wide_or_honors_deadlines_and_falls_back_for_sparse_rowids() {
        assert!(phrases(&literal(&"brass ".repeat(95), true)).is_none());
        assert_eq!(phrases(&literal(&"OR ".repeat(96), true)).unwrap().len(), 96);
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE VIRTUAL TABLE docs USING fts5(text);
            INSERT INTO docs(rowid,text) VALUES(9999999,'test')").unwrap();
        assert!(ranked(&db, "docs", &["test"], Instant::now()).is_err());
        let later = Instant::now() + Duration::from_secs(1);
        assert!(ranked(&db, "docs", &["test"], later).unwrap().is_none());
    }
}
