-- Disposable covering index; no authority fields, UDFs or format change.
-- recorded_at follows the large request/result payloads, so reading it from
-- the table walks their overflow pages for every node the viewer orders.
CREATE INDEX IF NOT EXISTS graph_commits_viewer_recorded_v1 ON graph_commits(id,recorded_at);
