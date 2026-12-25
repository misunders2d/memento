# Client updates and outages

Detail for [AGENTS.md](../../AGENTS.md). Caveman-compressed; every rule here is binding.

## Explicit native updates and outages

Use `memento agent update HARNESS` with same custom `--config`/`--native-config-dir` as installation. Validates entire private-service code bundle before replacing files; preserves config/client UID/role/outbox/native settings/timers; never restarts active sessions or discovers model. Publication atomic per file, standalone runner last; after interruption rerun when connected to finish. No rollback journal, automatic updater or per-message update request. Load via native reload or fresh session; if hook/MCP definitions change use `agent add`, keeping human trust prompts.

Additional Codex async recall definition: after updating run `memento agent add codex` with same config + native config location, then human reviews it in `/hooks`. Reinstalling keeps existing Codex hook positions so unchanged definitions retain native trust. Updating files alone neither installs nor trusts that new definition. Pi/OMP need extension reload or fresh session to load new model-request callback.

The native server sends its client-bundle fingerprint on successful capture acknowledgements and recall replies, including HTTP errors. A connector can learn its bundle differs during ordinary upload while recall is unavailable. The next prompt with enough context budget shows one operational notice per connector and offered revision. A connection failure by itself provides no revision. Older clients need one explicit update to read the header. The notice stays out of stored memory and requires zero extra requests. The fingerprint identifies the offered bundle. Use the normal update and reload steps to activate it.

Offline capture stays queued until another native lifecycle hook or explicit upload retries. Idle client: no retry daemon. A hook-started run ends 20 seconds after its last delivery and after 30 minutes at most.

Upload order: messages, tool output and compaction markers first, newest conversation first; then raw copies; then files. Order inside one conversation never changes, because extraction reads it by arrival. Every fourth turn takes the oldest row, so old chats and raw copies keep moving. A record that fails alone is set aside, retried in the same run and never stops the others. Up to 50 episodes go to `/episodes/batch` in one request; a service without that endpoint gets one record per request.

Every upload reads all registered journals with unread content, not only the one that started it, and looks again every five seconds. Codex moves finished journals to `~/.codex/archived_sessions` and compresses them to `.jsonl.zst`. A registered journal that is gone is followed by file name to those places and read on from its saved position; the compressed form needs the `zstd` program. A damaged file is reported as an error of that journal and is never counted as read. An explicit upload tries journals with an error once more.

`memento status` shows `late_messages`, `late_minutes` and `unread_journals`. Automatic recall adds one line while any connector on this machine holds messages for more than two minutes. It cannot see other machines. Each batch upload also tells the service how many messages are late on that connector; explicit MCP recall then ends with one line, from any machine, until the connector reports zero or stays silent for two minutes.

A Codex child journal belongs to its own thread ID. Journals an older client partly read under the parent are read again once: messages dropped because the parent already used their number are queued under the child, everything else is not sent twice. Bounded automatic recall warns, continues without fresh context (same-query cache usable five minutes, with warning); explicit saves fail closed, not queued as mutations.

New connector databases use incremental SQLite vacuum. The background uploader returns freed pages in batches of up to 16 MiB when enough free space has accumulated. For an older connector, run `memento compact-spool --agent HARNESS` once after updating it, while that harness is idle. Reuse `--config PATH` for a custom installation. The rebuild requires free disk space and can hold a SQLite write lock. A busy connector reports `spool_busy`; retry when idle. Pending uploads, conflicts, and deduplication records are preserved.
