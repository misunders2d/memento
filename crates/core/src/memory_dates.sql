-- Disposable derived state for date-range recall: the latest known original source time of
-- every memory recall can show, one row per search point. `episodes.occurred_at` is stored
-- behind each source's whole text, so reading it for every memory in a range took longer
-- than a recall may run. The service's `memento-dates` thread fills and follows these rows
-- (crates/server/src/memory_dates.rs); a mark per source table says how far it got, and a
-- read adds the rest itself. Never authority, no format change: an older binary ignores both
-- tables and the next service continues from the marks.
DROP TABLE IF EXISTS memory_dates_v1;
DROP TABLE IF EXISTS memory_dates_marks_v1;
CREATE TABLE memory_dates_v1 (
    id TEXT NOT NULL,
    kind INTEGER NOT NULL,    -- of the search point: 0 memory, 1 candidate, 2 part of a file
    point INTEGER NOT NULL,   -- vector_items.seq, -1 while the memory has none of its own
    latest REAL NOT NULL,     -- julianday
    scopes INTEGER NOT NULL,  -- 1 personal, 2 professional, 3 both
    PRIMARY KEY(id,kind,point)) STRICT;
CREATE INDEX memory_dates_latest_v1 ON memory_dates_v1(latest DESC,id,kind,point,scopes);
CREATE TABLE memory_dates_marks_v1 (feed TEXT PRIMARY KEY, mark INTEGER NOT NULL) STRICT;
