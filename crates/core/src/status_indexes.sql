-- Disposable covering indexes; no authority fields, UDFs or format change.
CREATE INDEX IF NOT EXISTS vector_blobs_status_current_v1 ON vector_blobs(seq,current);
-- Recall's eligible-population probe need not read node text. The primary key
-- still decides the latest version, including newer inactive versions.
-- Only the population query uses this predicate, so SQLite keeps the plans
-- for other active-node reads, including the background indexer's rowid walk.
DROP INDEX IF EXISTS node_versions_recall_population_v1;
CREATE INDEX IF NOT EXISTS node_versions_recall_population_v2
    ON node_versions(state,id,version,scope) WHERE state IS 'active';
-- Job counts by kind and state; without it every count reads each job's payload pages.
-- Only the count uses this always-true predicate, so claims keep their `jobs_ready` plans.
CREATE INDEX IF NOT EXISTS jobs_status_v1 ON jobs(kind,state,error) WHERE state IS NOT '';
-- Communicated user/assistant messages, the only raw episodes with vectors.
-- WHERE text must match indexing.rs `message!` so lookups stay index-only.
CREATE INDEX IF NOT EXISTS episodes_status_indexable_v2 ON episodes(id)
    WHERE kind IN ('user','assistant')
    AND CAST(coalesce(json_extract(metadata,'$.extraction_mode'),'message') AS TEXT)<>'skip'
    AND coalesce(json_extract(metadata,'$.evidence_eligible'),1)<>0;
DROP INDEX IF EXISTS episodes_status_indexable_v1;
CREATE INDEX IF NOT EXISTS episodes_status_raw_v1 ON episodes((text_runs IS NULL),length(CAST(text AS BLOB)))
    WHERE kind IN ('native_record','native_live_record','native_hook')
    AND CAST(coalesce(json_extract(metadata,'$.extraction_mode'),'message') AS TEXT)='skip';
