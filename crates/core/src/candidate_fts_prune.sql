-- Keep candidate_fts limited to active, non-forgotten candidates (header 5 DDL-only).
-- Every reader of candidate_fts filters by ACTIVE_CANDIDATE; pruning resolved candidates
-- avoids scanning hundreds of thousands of promoted/rejected rows on every recall.
DROP TRIGGER IF EXISTS candidate_index;
DROP TRIGGER IF EXISTS candidate_fts_prune_v1;
DROP TRIGGER IF EXISTS candidate_fts_forget_v1;

DELETE FROM candidate_fts;
INSERT INTO candidate_fts(rowid, id, text)
SELECT c.rowid, c.id, c.text
FROM candidates c
WHERE NOT EXISTS(
    SELECT 1 FROM candidate_decisions d
    WHERE d.candidate_id=c.id AND d.decision IN ('promote','reject')
)
AND NOT EXISTS(
    SELECT 1 FROM forgotten_targets f WHERE f.target=c.id
);

CREATE TRIGGER candidate_index AFTER INSERT ON candidates
BEGIN
    INSERT INTO candidate_fts(rowid, id, text) VALUES(NEW.rowid, NEW.id, NEW.text);
END;

CREATE TRIGGER candidate_fts_prune_v1 AFTER INSERT ON candidate_decisions
WHEN NEW.decision IN ('promote','reject')
BEGIN
    DELETE FROM candidate_fts WHERE rowid=(SELECT rowid FROM candidates WHERE id=NEW.candidate_id);
END;

CREATE TRIGGER candidate_fts_forget_v1 AFTER INSERT ON forgotten_targets
BEGIN
    DELETE FROM candidate_fts WHERE rowid=(SELECT rowid FROM candidates WHERE id=NEW.target);
END;
