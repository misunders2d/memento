-- Disposable derived state for recall's name-rarity population (MEL-740): the exact
-- number of nodes whose latest version is active, in total (kind 0) and per distinct
-- scope value (kind 1), plus the number of node_versions rows it has counted (kind 2,
-- checked at open). The same transaction that appends a node version updates it, so
-- every read snapshot sees counts that match its own node_versions. Pure SQL, no UDFs:
-- an older binary writing this database still fires it. Rebuilt whenever missing or
-- out of step; never authority, no format change.
DROP TRIGGER IF EXISTS recall_population_v1;
DROP TABLE IF EXISTS recall_population_v1;
CREATE TABLE recall_population_v1 (
    kind INTEGER NOT NULL, scope, active INTEGER NOT NULL, PRIMARY KEY(kind, scope));
-- Scope values keep their JSON types (untyped column, no affinity), as `json_each`
-- compares them on the read path. Text that is not JSON counts in the total only.
INSERT INTO recall_population_v1 SELECT 2, '', count(*) FROM node_versions;
INSERT INTO recall_population_v1 SELECT 0, '', count(*) FROM node_versions n
    WHERE n.state='active' AND n.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=n.id);
INSERT INTO recall_population_v1
    SELECT 1, s.value, count(DISTINCT n.id) FROM node_versions n,
        json_each(CASE WHEN json_valid(n.scope, 2) THEN n.scope ELSE '[]' END) s
    WHERE n.state='active' AND n.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=n.id)
        AND s.value IS NOT NULL
    GROUP BY s.value;
CREATE TRIGGER recall_population_v1 AFTER INSERT ON node_versions BEGIN
    UPDATE recall_population_v1 SET active=active+1 WHERE kind=2;
    -- A version older than the latest (out-of-order insert) changes nothing else.
    -- Otherwise the previous latest version, if active, leaves its total and scopes.
    UPDATE recall_population_v1 SET active=active-1
        WHERE NEW.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=NEW.id)
        AND (SELECT p.state FROM node_versions p WHERE p.id=NEW.id AND p.version<NEW.version
             ORDER BY p.version DESC LIMIT 1) IS 'active'
        AND (kind=0 OR (kind=1 AND scope IN (SELECT value FROM json_each((
            SELECT CASE WHEN json_valid(p.scope, 2) THEN p.scope ELSE '[]' END FROM node_versions p
            WHERE p.id=NEW.id AND p.version<NEW.version ORDER BY p.version DESC LIMIT 1)))));
    INSERT OR IGNORE INTO recall_population_v1
        SELECT 1, value, 0 FROM json_each(CASE WHEN json_valid(NEW.scope, 2) THEN NEW.scope ELSE '[]' END)
        WHERE value IS NOT NULL AND NEW.state='active'
        AND NEW.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=NEW.id);
    UPDATE recall_population_v1 SET active=active+1
        WHERE NEW.state='active'
        AND NEW.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=NEW.id)
        AND (kind=0 OR (kind=1 AND scope IN (SELECT value FROM json_each(
            CASE WHEN json_valid(NEW.scope, 2) THEN NEW.scope ELSE '[]' END))));
END;
