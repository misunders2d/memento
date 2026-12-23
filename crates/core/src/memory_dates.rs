//! Creation and check of `memory_dates.sql`, derived state for date-range recall.
use crate::Result;
use rusqlite::Connection;

/// Every table that decides a memory's date, scope or search points, with its last row. A new
/// row is always the last one: none of them loses a row, except raw passages' `vector_items`,
/// which are not counted here.
pub const FEEDS: &str = "\
    SELECT 'nodes' AS feed,(SELECT coalesce(max(rowid),0) FROM node_versions) AS top \
    UNION ALL SELECT 'candidates',(SELECT coalesce(max(rowid),0) FROM candidates) \
    UNION ALL SELECT 'decisions',(SELECT coalesce(max(rowid),0) FROM candidate_decisions) \
    UNION ALL SELECT 'evidence',(SELECT coalesce(max(rowid),0) FROM graph_evidence) \
    UNION ALL SELECT 'references',(SELECT coalesce(max(rowid),0) FROM captured_media_refs) \
    UNION ALL SELECT 'sources',(SELECT coalesce(max(rowid),0) FROM forgotten_sources) \
    UNION ALL SELECT 'targets',(SELECT coalesce(max(rowid),0) FROM forgotten_targets) \
    UNION ALL SELECT 'vectors',max((SELECT coalesce(max(seq),0) FROM vector_items WHERE kind='node'),\
    (SELECT coalesce(max(seq),0) FROM vector_items WHERE kind='candidate'),\
    (SELECT coalesce(max(seq),0) FROM vector_items WHERE kind='segment'))";

/// Starts empty: walking every memory and candidate once is the fill, all else counts from now.
pub(crate) fn create(db: &Connection) -> Result<()> {
    db.execute_batch(include_str!("memory_dates.sql"))?;
    db.execute(
        &format!(
            "INSERT INTO memory_dates_marks_v1 SELECT feed,CASE WHEN feed IN ('nodes','candidates') \
             THEN 0 ELSE top END FROM ({FEEDS})"
        ),
        [],
    )?;
    Ok(())
}
/// Present, and no mark past its table's last row (as after its rows were replaced by fewer).
pub(crate) fn ready(db: &Connection) -> Result<bool> {
    let present: bool = db.query_row(
        "SELECT count(*)=3 FROM sqlite_schema WHERE (type='table' AND name IN ('memory_dates_v1',\
         'memory_dates_marks_v1')) OR (type='index' AND name='memory_dates_latest_v1')",
        [],
        |r| r.get(0),
    )?;
    if !present {
        return Ok(false);
    }
    Ok(db.query_row(
        &format!(
            "SELECT NOT EXISTS(SELECT 1 FROM ({FEEDS}) t LEFT JOIN memory_dates_marks_v1 m ON \
             m.feed=t.feed WHERE m.mark IS NULL OR m.mark>t.top)"
        ),
        [],
        |r| r.get(0),
    )?)
}
