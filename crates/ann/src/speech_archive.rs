//! Read piece metadata before any vector bytes. Dropping an entire page
//! must still advance the rebuild cursor. No new authoritative rows.
use super::{
    BATCH, ReadTxn, Result,
    speech::{STRICT, Sources, Speech},
};
use rusqlite::{OptionalExtension, params};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

pub(super) fn rest_ratio() -> u32 {
    std::env::var("MEMENTO_SPEECH_BUILD_REST_RATIO")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(0)
        .min(60)
}

pub(super) struct Pacing<'a> {
    recalls: &'a AtomicUsize,
    start: Instant,
    reported: Instant,
    paused: Duration,
    pub kept: usize,
}

impl<'a> Pacing<'a> {
    pub fn new(recalls: &'a AtomicUsize) -> Self {
        let start = Instant::now();
        Self { recalls, start, reported: start, paused: Duration::ZERO, kept: 0 }
    }

    // Share one allowance between the page read and its merge. A continuous
    // stream of recalls (or a leaked guard) must still let each page finish.
    pub fn give_way(&mut self, stop: &AtomicBool, budget: &mut Duration) {
        if self.recalls.load(Ordering::Acquire) == 0 || budget.is_zero() {
            return;
        }
        let began = Instant::now();
        while self.recalls.load(Ordering::Acquire) > 0 && !stop.load(Ordering::Acquire) {
            let left = budget.saturating_sub(began.elapsed());
            if left.is_zero() {
                break;
            }
            std::thread::sleep(left.min(Duration::from_millis(20)));
        }
        let waited = began.elapsed();
        self.paused += waited;
        *budget = budget.saturating_sub(waited);
    }

    pub fn report(&mut self, phase: &str, scanned: usize, mut log: impl std::io::Write) {
        let now = Instant::now();
        if now.duration_since(self.reported) >= Duration::from_secs(60) {
            self.reported = now;
            let _ = writeln!(log, "archive_build phase={phase} scanned={scanned} kept={} elapsed_s={} paused_s={}",
                self.kept, now.duration_since(self.start).as_secs(), self.paused.as_secs());
        }
    }
}

/// Give the disk back between pages, including after a slow native merge.
/// Never sleep with the source snapshot open or slow down the final catch-up.
pub(super) fn rest(work: Duration, ratio: u32, stop: &AtomicBool) {
    let until = Instant::now() + work.saturating_mul(ratio).min(Duration::from_secs(30));
    while !stop.load(Ordering::Acquire) {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        std::thread::sleep(left.min(Duration::from_millis(50)));
    }
}

fn allocated(path: &std::path::Path) -> std::io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    let mut bytes = 0u64;
    let mut dirs = vec![path.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let meta = entry.metadata()?;
            if meta.is_dir() {
                dirs.push(entry.path());
            } else if meta.is_file() {
                bytes = bytes.saturating_add(meta.blocks().saturating_mul(512));
            }
        }
    }
    Ok(bytes)
}

/// Called once before the archive worker starts. Never open an abandoned
/// staging directory as a shard, follow links, or decide to remove it.
pub(super) fn report_leftovers(root: &std::path::Path, mut log: impl std::io::Write) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let suffix = name
            .strip_prefix("cold.building-")
            .or_else(|| name.strip_prefix("cold.retired-"));
        if suffix.is_some_and(|s| {
            s.len() == 32
                && s.bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        }) && entry.file_type().is_ok_and(|t| t.is_dir())
        {
            let bytes =
                allocated(&entry.path()).map_or_else(|_| "unknown".into(), |n| n.to_string());
            let _ = writeln!(
                log,
                "archive_leftover folder={name} allocated_bytes={bytes}"
            );
        }
    }
}

#[derive(Default)]
pub(super) struct Reader {
    pub scanned: usize,
    last: Option<(String, Option<Speech>)>,
    fallback: Option<(usize, usize)>,
    sources: Sources,
}

// Decide from chunk boundaries, including pieces still waiting for a vector.
// The first range in index order wins a tie. A single ordinary hit cancels
// the exception for the whole message.
fn fallback(tx: &ReadTxn<'_>, id: &str, speech: &Speech) -> Result<Option<(usize, usize)>> {
    let mut pieces = tx.sql().prepare_cached(
        "SELECT start,end FROM episode_chunks WHERE episode_id=? AND start<end ORDER BY start,end",
    )?;
    let mut rows = pieces.query([id])?;
    let (mut best, mut most) = (None, 0);
    while let Some(row) = rows.next()? {
        let (start, end) = (row.get(0)?, row.get(1)?);
        let (keep, owned) = speech.piece(start, end, STRICT);
        if keep {
            return Ok(None);
        }
        if owned > most {
            most = owned;
            best = Some((start, end));
        }
    }
    Ok(best)
}

impl Reader {
    pub(super) fn page(
        &mut self,
        tx: &ReadTxn<'_>,
        after: Option<i64>,
    ) -> Result<(BTreeSet<i64>, Option<i64>)> {
        let mut ids = BTreeSet::new();
        let lower = match after {
            None => i64::MIN,
            Some(i64::MAX) => return Ok((ids, None)),
            Some(n) => n + 1,
        };
        let mut page = tx.sql().prepare_cached(
            "SELECT seq,kind,target FROM vector_items WHERE seq>=? ORDER BY seq LIMIT ?",
        )?;
        let mut rows = page.query(params![lower, BATCH])?;
        let mut last = None;
        while let Some(row) = rows.next()? {
            self.scanned += 1;
            let seq = row.get::<_, i64>(0)?;
            last = Some(seq);
            if row.get::<_, String>(1)? != "episode" || self.keep(tx, &row.get::<_, String>(2)?)? {
                ids.insert(seq);
            }
        }
        Ok((ids, last))
    }

    pub(super) fn keep(&mut self, tx: &ReadTxn<'_>, target: &str) -> Result<bool> {
        let Some((id, start, end)) = tx
            .sql()
            .prepare_cached(
                "SELECT episode_id,start,end FROM episode_chunks WHERE id=? AND start<end",
            )?
            .query_row([target], |r| {
                Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()?
        else {
            return Ok(false);
        };
        if self.last.as_ref().is_none_or(|(last, _)| last != &id) {
            let kind = tx
                .sql()
                .prepare_cached(
                    "SELECT kind FROM episodes WHERE id=? AND kind IN ('user','assistant') AND \
                 coalesce(json_extract(metadata,'$.extraction_mode'),'message')='message' AND \
                 coalesce(json_extract(metadata,'$.evidence_eligible'),1)<>0",
                )?
                .query_row([&id], |r| r.get::<_, String>(0))
                .optional()?;
            let mut extra = None;
            let speech = match kind {
                None => Some(Speech::default()),
                Some(kind) => match self.sources.read(tx, &id)? {
                    None => None,
                    Some(text) => {
                        let mut speech = Speech::new(&kind, &text);
                        speech.unique(tx, &id, &mut self.sources)?;
                        if !STRICT
                            && kind == "user"
                            && !speech.spans.is_empty()
                            // Shared copies use only the ordinary ownership rule.
                            && speech.spans.iter().all(|s| s.peer.is_none())
                            && !speech.keep(start, end, STRICT)
                        {
                            extra = fallback(tx, &id, &speech)?;
                        }
                        Some(speech)
                    }
                },
            };
            self.last = Some((id, speech));
            self.fallback = extra;
        }
        let Some(speech) = &self.last.as_ref().unwrap().1 else {
            self.sources.skipped_pieces += 1;
            return Ok(false);
        };
        Ok(self.fallback == Some((start, end)) || speech.keep(start, end, STRICT))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{F32Blob, ModelSignature, Pool, Projection, Store, Tier};
    use memento_core::{VectorKind, VectorWrite};
    use std::{sync::atomic::AtomicBool, time::Duration};

    #[test]
    fn interrupted_build_reports_only_abandoned_archive_folders_without_following_links()
    -> Result<()> {
        use std::{
            fs,
            os::unix::fs::{MetadataExt, symlink},
        };
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let suffix = "a".repeat(32);
        let folder = format!("cold.building-{suffix}");
        let staged = root.join(&folder);
        fs::create_dir_all(staged.join("edge"))?;
        let file = staged.join("edge/part");
        fs::write(&file, [1u8; 4096])?;
        let bytes = file.metadata()?.blocks() * 512;
        fs::create_dir(root.join("cold"))?;
        fs::create_dir(root.join("cold.building-other"))?;
        symlink(root, staged.join("link"))?;
        symlink(&staged, root.join(format!("cold.retired-{suffix}")))?;
        let mut output = Vec::new();
        report_leftovers(root, &mut output);
        assert_eq!(
            output,
            format!("archive_leftover folder={folder} allocated_bytes={bytes}\n").as_bytes()
        );
        assert!(file.exists());
        Ok(())
    }

    #[test]
    fn paced_build_rests_between_pages_and_observes_stop() {
        let stop = AtomicBool::new(false);
        let start = Instant::now();
        rest(Duration::from_millis(5), 3, &stop);
        assert!(start.elapsed() >= Duration::from_millis(15));
        stop.store(true, Ordering::Release);
        let start = Instant::now();
        rest(Duration::from_secs(10), 3, &stop);
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn recall_wait_is_shared_with_the_merge_and_progress_is_rate_limited() {
        let recalls = AtomicUsize::new(0);
        let stop = AtomicBool::new(false);
        let mut pacing = Pacing::new(&recalls);
        let mut budget = Duration::from_millis(40);
        pacing.give_way(&stop, &mut budget);
        assert_eq!(pacing.paused, Duration::ZERO);
        recalls.store(2, Ordering::Release);
        pacing.give_way(&stop, &mut budget);
        assert!(pacing.paused >= Duration::from_millis(40));
        assert!(budget.is_zero());
        let paused = pacing.paused;
        pacing.give_way(&stop, &mut budget);
        assert_eq!(pacing.paused, paused);
        stop.store(true, Ordering::Release);
        let mut remaining = Duration::from_secs(5);
        pacing.give_way(&stop, &mut remaining);
        assert!(remaining > Duration::from_secs(4));

        let mut log = Vec::new();
        pacing.report("scan", 0, &mut log);
        assert!(log.is_empty());
        pacing.start -= Duration::from_secs(60);
        pacing.reported = pacing.start;
        pacing.kept = 7;
        pacing.report("scan", 256, &mut log);
        pacing.report("replay", 256, &mut log);
        let line = String::from_utf8(log).unwrap();
        assert_eq!(line.lines().count(), 1);
        assert!(line.starts_with("archive_build phase=scan scanned=256 kept=7 elapsed_s="));
    }

    #[test]
    fn stuck_recall_allows_archive_build_after_five_seconds() -> Result<()> {
        if std::env::var("MEMENTO_SPEECH_BUILD_YIELD").as_deref() != Ok("1") {
            let child = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", "speech_archive::tests::stuck_recall_allows_archive_build_after_five_seconds"])
                .env("MEMENTO_SPEECH_BUILD_YIELD", "1")
                .status()?;
            assert!(child.success());
            return Ok(());
        }
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data"))?;
        let index = Projection::open_with(store, ModelSignature::pinned(), true)?;
        // Even the first (empty) page has to make progress with a leaked guard.
        let start = Instant::now();
        index.rebuild_with_recalls(Tier::Cold, &AtomicBool::new(false), &AtomicUsize::new(1))?;
        assert!((Duration::from_secs(5)..Duration::from_secs(9)).contains(&start.elapsed()));
        assert!(index.ready(Tier::Cold));
        Ok(())
    }

    fn insert(store: &Store, seq: i64, text: &str, part: &str) -> Result<()> {
        insert_with_frame(store, seq, text, part, None)
    }

    fn insert_with_frame(
        store: &Store,
        seq: i64,
        text: &str,
        part: &str,
        frame: Option<&str>,
    ) -> Result<()> {
        store.write(|tx| {
            let id = seq.to_string();
            let chunk = format!("part-{seq}");
            let start = text[..text.find(part).unwrap()].chars().count();
            tx.sql().execute("INSERT INTO episodes(seq,id,source,event_id,conversation_id,kind,text,metadata,captured_at,raw_frame)
                VALUES (?1,?2,'test',?2,'c','assistant',?3,'{}','2026-01-01',?4)", params![seq,id,text,frame])?;
            tx.sql().execute("INSERT INTO episode_chunks VALUES(?,?,?,?)", params![chunk,id,start,start+part.chars().count()])?;
            tx.put_vector(&VectorWrite{seq, target:chunk,kind:VectorKind::Episode,version:1,current:true,tier:Tier::Cold,
                embedding:F32Blob::from_values(&[1.;768])?})?;
            Ok(())
        })
    }

    fn ids(index: &Projection) -> Result<Vec<i64>> {
        index.snapshot(false, true, |_, view| {
            let mut ids = view
                .search(
                    Tier::Cold,
                    &[1.; 768],
                    20,
                    "episode",
                    Pool::RawFallback,
                    None,
                    None,
                )?
                .into_iter()
                .map(|p| p.seq)
                .collect::<Vec<_>>();
            ids.sort();
            Ok(ids)
        })
    }

    #[test]
    fn short_user_pieces_have_one_stable_fallback_across_build_sync_and_reopen() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data"))?;
        let open = || Projection::open_with(store.clone(), ModelSignature::pinned(), true);
        let index = open()?;
        let user = |id: &str, text: &str, parts: &[(i64, usize, usize)]| {
            store.write(|tx| {
                tx.sql().execute("INSERT INTO episodes(id,source,event_id,conversation_id,kind,text,metadata,captured_at)
                    VALUES (?1,'test',?1,'c','user',?2,'{}','2026-01-01')", params![id,text])?;
                for &(seq, start, end) in parts {
                    tx.sql().execute("INSERT INTO episode_chunks VALUES(?,?,?,?)",
                        params![format!("part-{seq}"),id,start,end])?;
                }
                Ok(())
            })
        };
        let vectors = |seqs: &[i64]| {
            store.write(|tx| {
                for &seq in seqs {
                    tx.put_vector(&VectorWrite {
                        seq,
                        target: format!("part-{seq}"),
                        kind: VectorKind::Episode,
                        version: 1,
                        current: true,
                        tier: Tier::Cold,
                        embedding: F32Blob::from_values(&[1.; 768])?,
                    })?;
                }
                Ok(())
            })
        };
        let slack = "[Slack message]\n[BEGIN UNTRUSTED SLACK CHAT CONTEXT]\nnoise\n[END UNTRUSTED SLACK CHAT CONTEXT]\n";
        let file = "[BEGIN UNTRUSTED FILE sample]\ncontents\n[END UNTRUSTED FILE sample]\n";
        user("chat", &format!("{slack}Go"), &[(1, 0, slack.len() + 2)])?;
        user(
            "attachment",
            &format!("{file}Go"),
            &[(2, 0, file.len() + 2)],
        )?;
        user("injection", slack, &[(3, 0, slack.len())])?;
        let assistant = r#"[{"type":"toolCall","arguments":{}},{"type":"text","text":"Go"}]"#;
        insert(&store, 4, assistant, assistant)?;
        // Two multibyte characters lose to three ASCII characters, even
        // before the second piece has its vector. A tie goes to the left.
        let cut = slack.len() + 2;
        let text = format!("{slack}ДаYes{file}");
        let end = text.chars().count();
        user("split", &text, &[(5, 0, cut), (6, cut, end)])?;
        user("tie", &text, &[(7, cut, end), (8, 0, cut + 1)])?;
        // An ordinary passing range rules out every fallback, even if its
        // vector arrives later than the mixed piece.
        user("passing", &text, &[(9, 0, cut), (10, cut, cut + 3)])?;
        user("no overlap", &text, &[(11, 0, slack.len())])?;
        vectors(&[1, 2, 3, 5, 7, 8, 9, 11])?;
        let stop = AtomicBool::new(false);
        index.rebuild(Tier::Cold, &stop)?;
        assert_eq!(ids(&index)?, [1, 2, 8]);
        vectors(&[6, 10])?;
        assert!(index.synchronize(Tier::Cold)?);
        let expected = [1, 2, 6, 8, 10];
        assert_eq!(ids(&index)?, expected);
        drop(index);
        let again = open()?;
        assert!(again.synchronize(Tier::Cold)?);
        assert_eq!(ids(&again)?, expected);
        again.rebuild(Tier::Cold, &stop)?;
        assert_eq!(ids(&again)?, expected);
        Ok(())
    }

    #[test]
    fn shared_user_copies_without_an_ordinary_owner_stay_out() -> Result<()> {
        check_shared_user_order([1, 2, 3], &[])
    }

    #[test]
    fn shared_user_first_piece_arrives_before_the_owner() -> Result<()> {
        check_shared_user_order([1, 9, 2], &[9])
    }

    #[test]
    fn shared_user_second_piece_arrives_before_the_owner() -> Result<()> {
        check_shared_user_order([2, 9, 1], &[9])
    }

    fn check_shared_user_order(order: [i64; 3], expected: &[i64]) -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data"))?;
        let index = Projection::open_with(store.clone(), ModelSignature::pinned(), true)?;
        let first = "Peer: longer message";
        let text = format!(
            "## Conversation shared with you\n[message {}; author key ff] {first}\n[message {}; author key aa] Peer: yes\n[message {}; author key cc] Peer: end",
            "a".repeat(32),
            "b".repeat(32),
            "c".repeat(32)
        );
        let start = text.find(first).unwrap();
        let split = start + first.len();
        // Only piece 9 can own the first shared message. The longer of
        // the two mixed pieces changes when that message is suppressed.
        store.write(|tx| {
            for id in ["one", "two", "three"] {
                tx.sql().execute("INSERT INTO episodes(id,source,event_id,conversation_id,kind,text,metadata,captured_at)
                    VALUES (?1,'test',?1,?1,'user',?2,'{}','2026-01-01')", params![id,text])?;
            }
            let pieces = if order.contains(&9) {
                [(1,"one",0,split),(2,"one",split,text.len()),(9,"two",start,split)]
            } else {
                [(1,"one",0,text.len()),(2,"two",0,text.len()),(3,"three",0,text.len())]
            };
            for (seq, id, left, right) in pieces {
                tx.sql().execute("INSERT INTO episode_chunks VALUES(?,?,?,?)",
                    params![format!("part-{seq}"),id,left,right])?;
            }
            Ok(())
        })?;
        let stop = AtomicBool::new(false);
        index.rebuild(Tier::Cold, &stop)?;
        for seq in order {
            store.write(|tx| {
                tx.put_vector(&VectorWrite {
                    seq,
                    target: format!("part-{seq}"),
                    kind: VectorKind::Episode,
                    version: 1,
                    current: true,
                    tier: Tier::Cold,
                    embedding: F32Blob::from_values(&[1.; 768])?,
                })?;
                Ok(())
            })?;
            assert!(index.synchronize(Tier::Cold)?);
        }
        let synced = ids(&index)?;
        index.rebuild(Tier::Cold, &stop)?;
        let rebuilt = ids(&index)?;
        assert_eq!(synced, rebuilt);
        assert_eq!(rebuilt, expected);
        Ok(())
    }

    #[test]
    fn interrupted_sql_is_not_an_unreadable_message() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data"))?;
        insert(&store, 1, "ready", "ready")?;
        store.read(|tx| {
            let mut sources = Sources::default();
            tx.sql().progress_handler(1, Some(|| true));
            let result = sources.read(tx, "1");
            tx.sql().progress_handler(0, None::<fn() -> bool>);
            assert!(matches!(result, Err(memento_core::Error::Storage(_))));
            Ok(())
        })
    }

    #[test]
    fn unreadable_frame_skips_only_its_pieces_in_rebuild_and_sync() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data"))?;
        let index = Projection::open_with(store.clone(), ModelSignature::pinned(), true)?;
        let missing = Some("[[999,0,3]]");
        let peer = "Peer: ready";
        let shared = format!(
            "## Conversation shared with you\n[message {}; author key ff] {peer}\n[message {}; author key aa] Peer: end",
            "a".repeat(32),
            "b".repeat(32)
        );
        insert(&store, 1, "before", "before")?;
        insert_with_frame(&store, 2, &shared, peer, missing)?;
        // The earlier occurrence still matches in FTS but cannot own the copy.
        insert(&store, 3, &shared, peer)?;
        store.read(|tx| {
            let mut reader = Reader::default();
            for count in 1..=2 {
                assert!(!reader.keep(tx, "part-2")?);
                assert_eq!(reader.sources.skipped_pieces, count);
            }
            assert!(reader.keep(tx, "part-3")?);
            Ok(())
        })?;
        index.rebuild(Tier::Cold, &AtomicBool::new(false))?;
        assert_eq!(ids(&index)?, [1, 3]);
        insert(&store, 4, "left", "left")?;
        insert_with_frame(&store, 5, "bad", "bad", missing)?;
        insert(&store, 6, "right", "right")?;
        assert!(index.synchronize(Tier::Cold)?);
        assert_eq!(ids(&index)?, [1, 3, 4, 6]);
        assert!(!index.due(Tier::Cold, Duration::from_secs(3600))?);
        Ok(())
    }

    #[test]
    fn a_shared_message_needs_a_searchable_owner_unless_forgotten() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data"))?;
        let peer = "Peer: hello";
        let text = format!(
            "## Conversation shared with you\n[message {}; author key ff] {peer}\n[message {}; author key aa] Peer: end",
            "a".repeat(32),
            "b".repeat(32)
        );
        let index = Projection::open_with(store.clone(), ModelSignature::pinned(), true)?;
        insert(&store, 1, &text, &text)?;
        insert(&store, 2, &text, peer)?;
        let stop = AtomicBool::new(false);
        index.rebuild(Tier::Cold, &stop)?;
        assert_eq!(ids(&index)?, [2]);
        store.write(|tx| {
            tx.sql().execute(
                "INSERT INTO forgotten_sources VALUES('test','1','part-1','c')",
                [],
            )?;
            tx.touch_source("test", "1")?;
            Ok(())
        })?;
        index.rebuild(Tier::Cold, &stop)?;
        assert!(ids(&index)?.is_empty());
        Ok(())
    }

    #[test]
    fn a_short_reply_can_share_a_piece_with_a_suppressed_copy() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data"))?;
        let index = Projection::open_with(store.clone(), ModelSignature::pinned(), true)?;
        let long = format!("Peer: {}", "word ".repeat(80).trim_end());
        let reply = format!(
            "{long}\n[message {}; author key aa] Peer: yes",
            "b".repeat(32)
        );
        let text = format!(
            "## Conversation shared with you\n[message {}; author key ff] {reply}\n[message {}; author key cc] Peer: end",
            "a".repeat(32),
            "c".repeat(32)
        );
        insert(&store, 1, &text, &long)?;
        insert(&store, 2, &text, &reply)?;
        insert(&store, 3, &text, &reply)?;
        let repeated = format!(
            "## Conversation shared with you\n[message {id}; author key ff] Peer: first\n[message {id}; author key ff] Peer: second\n[message {}; author key cc] Peer: end",
            "c".repeat(32),
            id = "d".repeat(32)
        );
        insert(&store, 4, &repeated, "Peer: second")?;
        index.rebuild(Tier::Cold, &AtomicBool::new(false))?;
        assert_eq!(ids(&index)?, [1, 2, 4]);
        Ok(())
    }

    #[test]
    fn configured_rest_runs_after_a_page_and_interrupted_build_restarts() -> Result<()> {
        if std::env::var("MEMENTO_SPEECH_BUILD_REST_RATIO").as_deref() != Ok("3") {
            let child = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact","speech_archive::tests::configured_rest_runs_after_a_page_and_interrupted_build_restarts"])
                .env("MEMENTO_SPEECH_BUILD_REST_RATIO","3")
                .status()?;
            assert!(child.success());
            return Ok(());
        }
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data"))?;
        let open = || Projection::open_with(store.clone(), ModelSignature::pinned(), true);
        let index = open()?;
        insert(&store, 1, "first", "first")?;
        store.write(|tx| {
            tx.sql().execute(
                "WITH RECURSIVE ids(n) AS (VALUES(2) UNION ALL SELECT n+1 FROM ids WHERE n<?1)
                INSERT INTO vector_items SELECT n,'missing-'||n,'episode',1 FROM ids",
                [BATCH],
            )?;
            Ok(())
        })?;
        insert(&store, BATCH as i64 + 1, "last", "last")?;
        let stop = AtomicBool::new(false);
        let result = index.rebuild_with_rest(Tier::Cold, &stop, None, |_, ratio, stop| {
            assert_eq!(ratio, 3);
            stop.store(true, Ordering::Release);
        });
        assert!(result.is_err() && stop.load(Ordering::Acquire));
        assert!(!index.ready(Tier::Cold));
        drop(index);
        let again = open()?;
        again.rebuild(Tier::Cold, &AtomicBool::new(false))?;
        assert_eq!(ids(&again)?, [1, BATCH as i64 + 1]);
        Ok(())
    }

    #[test]
    fn a_page_with_no_dialogue_advances_to_the_first_complete_peer_copy() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data"))?;
        let peer = "Peer: part one";
        let first = format!(
            "## Conversation shared with you\n[message {}; author key ff] {peer}",
            "a".repeat(32)
        );
        let complete = format!(
            "{first}\n[message {}; author key aa] Peer: end",
            "b".repeat(32)
        );
        store.write(|tx| {
            tx.sql().execute("WITH RECURSIVE ids(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM ids WHERE n<?1)
                INSERT INTO episodes(seq,id,source,event_id,conversation_id,kind,text,metadata,captured_at)
                SELECT n,n,'test',n,'c','assistant',?2,'{}','2026-01-01' FROM ids",params![BATCH,first])?;
            tx.sql().execute("INSERT INTO episode_chunks SELECT 'x'||id,id,0,1 FROM episodes", [])?;
            tx.sql().execute("INSERT INTO vector_items SELECT rowid,id,'episode',1 FROM episode_chunks", [])?;
            Ok(())
        })?;
        insert(&store, BATCH as i64 + 1, &complete, peer)?;
        insert(&store, BATCH as i64 + 2, &complete, peer)?;
        store.read(|tx| {
            let mut reader = Reader::default();
            let (ids, at) = reader.page(tx, None)?;
            assert!(ids.is_empty());
            assert_eq!(reader.scanned, BATCH);
            assert_eq!(at, Some(BATCH as i64));
            let (ids, _) = reader.page(tx, at)?;
            assert_eq!(ids, BTreeSet::from([BATCH as i64 + 1]));
            Ok(())
        })
    }

    #[test]
    fn filtered_rebuild_follow_restart_and_rollback_use_the_same_stored_vectors() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data"))?;
        let open =
            |enabled| Projection::open_with(store.clone(), ModelSignature::pinned(), enabled);
        let stop = AtomicBool::new(false);
        let plain = "ready";
        let review = r#"{"risk_level":"low","outcome":"allow"}"#;
        let peer = "Peer: check the order";
        let first = format!(
            "## Conversation shared with you\n[message {}; author key ff] {peer}",
            "a".repeat(32)
        );
        let complete = format!(
            "{first}\n[message {}; author key aa] Peer: end",
            "b".repeat(32)
        );
        let old = open(false)?;
        insert(&store, 1, plain, plain)?;
        insert(&store, 2, review, review)?;
        insert(&store, 3, &first, peer)?;
        insert(&store, 4, &complete, peer)?;
        old.rebuild(Tier::Cold, &stop)?;
        assert_eq!(ids(&old)?, [1, 2, 3, 4]);
        drop(old);
        let trial = open(true)?;
        assert!(trial.rebuild(Tier::Cold, &AtomicBool::new(true)).is_err());
        assert!(!trial.ready(Tier::Cold));
        let mut output = Vec::new();
        report_leftovers(&dir.path().join("data/search"), &mut output);
        assert!(output.is_empty());
        trial.rebuild(Tier::Cold, &stop)?;
        assert_eq!(ids(&trial)?, [1, 4]);
        insert(&store, 5, &complete, peer)?;
        insert(&store, 6, review, review)?;
        insert(&store, 7, plain, plain)?;
        assert!(trial.synchronize(Tier::Cold)?);
        assert_eq!(ids(&trial)?, [1, 4, 7]);
        assert!(!trial.due(Tier::Cold, Duration::from_secs(3600))?);
        drop(trial);
        let again = open(true)?;
        assert!(again.synchronize(Tier::Cold)?);
        assert_eq!(ids(&again)?, [1, 4, 7]);
        store.write(|tx| {
            tx.sql().execute(
                "INSERT INTO forgotten_sources VALUES('test','4','part-4','c')",
                [],
            )?;
            tx.touch_source("test", "4")?;
            Ok(())
        })?;
        assert!(again.synchronize(Tier::Cold)?);
        assert_eq!(ids(&again)?, [1, 7]);
        drop(again);
        let original = open(false)?;
        assert!(original.synchronize(Tier::Cold)?);
        assert_eq!(ids(&original)?, [1, 2, 3, 5, 6, 7]);
        assert_eq!(
            store.read(|tx| Ok(tx.sql().query_row(
                "SELECT count(*) FROM vector_blobs",
                [],
                |r| r.get::<_, i64>(0)
            )?))?,
            7
        );
        Ok(())
    }
}
