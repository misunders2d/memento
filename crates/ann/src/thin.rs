//! Takes the pieces that say nothing (`unsaid`) out of the archive index, and puts them back.
//!
//! Off unless `MEMENTO_ARCHIVE_DROP_UNSAID=1`. Only the index changes: the vectors stay in the
//! database, so putting them back needs no encoding. Turning the switch off again does that.
use super::*;
use crate::unsaid::Unsaid;

/// Longest one call works before the archive's other steps get their turn.
const SLICE: Duration = Duration::from_secs(60);
/// Vectors looked at together.
const LOOK: i64 = 1024;
/// Largest segment, in KiB of vectors, that the shrunken archive is merged into. A question
/// reads about as much from a small segment as from a large one, so fewer are faster.
const MERGED: usize = 2_000_000;

pub(super) fn wanted() -> bool {
    std::env::var("MEMENTO_ARCHIVE_DROP_UNSAID").is_ok_and(|v| v == "1")
}
/// How far the archive is. Kept beside its checkpoint; no file means never started.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct Thinning {
    /// Pieces that say nothing are being taken out, not put back.
    drop: bool,
    /// The next vector to look at; `None` when all were.
    next: Option<i64>,
    /// The segments that are left were merged.
    merged: bool,
}
impl Thinning {
    /// A new index was built without them already.
    pub(super) fn built() -> Self {
        Self { drop: true, next: None, merged: false }
    }
    pub(super) fn save(&self, path: &Path) -> Result<()> {
        let temporary = path.join("thinning.tmp");
        let mut file = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&temporary)?;
        file.write_all(&serde_json::to_vec(self)?)?;
        file.sync_all()?;
        std::fs::rename(temporary, path.join("thinning.json"))?;
        File::open(path)?.sync_all()?;
        Ok(())
    }
    fn load(path: &Path) -> Result<Option<Self>> {
        match std::fs::read(path.join("thinning.json")) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes).ok()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
}
/// Whether episode vectors belong to pieces that say nothing. Reads a message once for all its
/// pieces that follow each other. A text that cannot be read counts as said.
#[derive(Default)]
pub(super) struct Reader {
    message: String,
    source: Option<(String, Unsaid)>,
}
impl Reader {
    pub(super) fn unsaid(&mut self, tx: &ReadTxn<'_>, target: &str) -> Result<bool> {
        let Some((message, start, end)) = tx
            .sql()
            .prepare_cached("SELECT episode_id,start,end FROM episode_chunks WHERE id=?")?
            .query_row([target], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)))
            .optional()?
        else {
            return Ok(false);
        };
        if message != self.message {
            let kind: Option<String> = tx
                .sql()
                .prepare_cached("SELECT kind FROM episodes WHERE id=? AND kind IN ('assistant','user')")?
                .query_row([&message], |r| r.get(0))
                .optional()?;
            self.source = kind.and_then(|kind| {
                let text = tx.original_text(&message).ok()??;
                let unsaid = Unsaid::new(&kind, &text);
                unsaid.any().then_some((text, unsaid))
            });
            self.message = message;
        }
        let Some((text, unsaid)) = &self.source else {
            return Ok(false);
        };
        let piece = memento_core::CharSpan { start: start as usize, end: end as usize }.slice(text)?;
        Ok(unsaid.is(&piece, start as usize))
    }
}
impl Projection {
    /// What is left to do to the archive for the switch as it stands.
    fn thinning(&self) -> Result<Option<Thinning>> {
        let drop = self.drop_unsaid.load(Ordering::Relaxed);
        Ok(match Thinning::load(&self.cold.path)? {
            Some(at) if at.drop == drop => (at.next.is_some() || (drop && !at.merged)).then_some(at),
            None if !drop => None,
            _ => Some(Thinning { drop, next: Some(i64::MIN), merged: false }),
        })
    }
    /// Segments are not rebuilt while pieces are taken out of them: each once, afterwards.
    pub(super) fn thinning_out(&self) -> bool {
        self.drop_unsaid.load(Ordering::Relaxed) && matches!(self.thinning(), Ok(Some(_)))
    }
    /// Whether `thin` has work.
    pub fn thin_due(&self) -> bool {
        !matches!(self.thinning(), Ok(None))
    }
    /// Works on the archive for up to a minute, or until its segments are merged. Searches go
    /// on, and changes are followed.
    pub fn thin(&self, stop: &AtomicBool) -> Result<()> {
        let Some(mut at) = self.thinning()? else {
            return Ok(());
        };
        let shard = &self.cold;
        let _maintenance = shard.maintenance.lock().map_err(|_| unavailable())?;
        if at.next.is_none() {
            self.merge(stop)?;
            at.merged = true;
            return at.save(&shard.path);
        }
        // The index keeps its settings on disk: a merge that was killed left the larger limit.
        let (native, _) = shard.current()?;
        let usual = config_for(Tier::Cold).optimizers.ok_or_else(unavailable)?;
        if native.config().optimizers.as_ref().map(|o| o.max_segment_size) != Some(usual.max_segment_size) {
            edge(native.set_optimizers_config(usual))?;
        }
        drop(native);
        let until = Instant::now() + SLICE;
        let mut reader = Reader::default();
        while let Some(from) = at.next
            && Instant::now() < until
            && !stop.load(Ordering::Acquire)
        {
            at.next = self.thin_batch(from, at.drop, &mut reader)?;
            self.apply(Tier::Cold, shard)?;
        }
        // The place is written after the index: a crash repeats work and never skips any.
        shard.save(true)?;
        at.save(&shard.path)?;
        // Points put back are searched one by one until they are in a graph.
        if !at.drop && optimize(&shard.current()?.0)? {
            shard.save(true)?;
        }
        Ok(())
    }
    fn thin_batch(&self, from: i64, drop: bool, reader: &mut Reader) -> Result<Option<i64>> {
        // A piece and its text never change, so they are read before anything waits.
        let (last, found) = self.store.read(|tx| {
            let rows = tx
                .sql()
                .prepare_cached("SELECT seq,target FROM vector_items WHERE kind='episode' AND seq>=? ORDER BY seq LIMIT ?")?
                .query_map(params![from, LOOK], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let mut found = BTreeSet::new();
            for (seq, target) in &rows {
                if reader.unsaid(tx, target)? {
                    found.insert(*seq);
                }
            }
            Ok((rows.last().map(|row| row.0), found))
        })?;
        if !found.is_empty() {
            let _saved = self.cold.saved.lock().map_err(|_| unavailable())?;
            let (native, _) = self.cold.current()?;
            if drop {
                let _state = self.cold.write(None)?;
                remove(&native, found.into_iter().map(|seq| PointId::NumId(seq as u64)).collect())?;
            } else {
                let found = found.into_iter().collect::<Vec<_>>();
                for part in found.chunks(BATCH) {
                    let points = self.store.read(|tx| points(tx, &rows(tx, Tier::Cold, Some(&part.iter().copied().collect()), None)?, false))?;
                    let _state = self.cold.write(None)?;
                    upsert(&native, points)?;
                }
            }
        }
        self.cold.notify();
        Ok(last.and_then(|seq| seq.checked_add(1)))
    }
    /// Merges what is left into few large segments. The larger limit holds for this once: kept,
    /// every few new vectors would rebuild a large segment.
    fn merge(&self, stop: &AtomicBool) -> Result<()> {
        let (native, _) = self.cold.current()?;
        let usual = config_for(Tier::Cold).optimizers.ok_or_else(unavailable)?;
        edge(native.set_optimizers_config(EdgeOptimizersConfig { max_segment_size: Some(MERGED), ..usual.clone() }))?;
        let done = AtomicBool::new(false);
        let merged = std::thread::scope(|scope| {
            // This takes long; changes must not pile up beyond what a recall may apply.
            scope.spawn(|| {
                while !done.load(Ordering::Acquire) {
                    if !stop.load(Ordering::Acquire) {
                        let _ = self.apply(Tier::Cold, &self.cold);
                    }
                    std::thread::sleep(Duration::from_millis(500));
                }
            });
            let merged = optimize(&native);
            done.store(true, Ordering::Release);
            merged
        });
        edge(native.set_optimizers_config(usual))?;
        merged?;
        self.cold.save(true)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use memento_core::{VectorKind, VectorWrite};

    #[test]
    fn unsaid_pieces_leave_the_archive_when_switched_on_and_return_when_switched_off() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        let store = Store::open(dir.path()).unwrap();
        let index = Projection::open(store.clone(), ModelSignature::pinned()).unwrap();
        let stop = AtomicBool::new(false);
        let code = "EqoBCkgIBRABGAIiQA+/".repeat(10);
        let text = format!(r#"[{{"type":"thinking","thinking":"The boiler needs a new valve.","signature":"{code}"}}]"#);
        let thought = text.find(&code).unwrap() as i64;
        let review = "The following is the Codex agent history\n>>> TRANSCRIPT START\n[1] tool exec call: ls\n\n[2] user: Order the oak planks.\n";
        let user = review.find("[2]").unwrap() as i64;
        let put = |seq: i64, message: &str, start: i64, end: i64| {
            store
                .write(|tx| {
                    let id = format!("piece-{seq}");
                    tx.sql().execute("INSERT INTO episode_chunks VALUES(?,?,?,?)", params![id, message, start, end])?;
                    let mut v = [0.; 768];
                    v[0] = 1.;
                    v[seq as usize] = 0.1;
                    tx.put_vector(&VectorWrite {
                        seq,
                        target: id,
                        kind: VectorKind::Episode,
                        version: 1,
                        current: true,
                        tier: Tier::Cold,
                        embedding: F32Blob::from_values(&v)?,
                    })?;
                    Ok(())
                })
                .unwrap()
        };
        store
            .write(|tx| {
                for (seq, id, kind, text) in [(1, "thought", "assistant", text.as_str()), (2, "review", "user", review)] {
                    tx.sql().execute(
                        "INSERT INTO episodes(seq,id,source,event_id,conversation_id,kind,text,metadata,captured_at) \
                         VALUES(?,?,'test',?,'test',?,?,'{}','2026')",
                        params![seq, id, id, kind, text],
                    )?;
                }
                Ok(())
            })
            .unwrap();
        put(1, "thought", 0, thought);
        put(2, "thought", thought, thought + 200);
        put(3, "review", 0, user);
        put(4, "review", user, review.len() as i64);
        index.rebuild(Tier::Cold, &stop).unwrap();
        let found = |index: &Arc<Projection>| {
            let mut vector = [0.; 768];
            vector[0] = 1.;
            let (hits, searched) =
                index.search_archive(&vector, 10, Pool::RawFallback, Instant::now() + Duration::from_secs(5), Duration::from_secs(5)).finish();
            searched.unwrap();
            hits.into_iter().map(|hit| hit.seq).collect::<BTreeSet<_>>()
        };
        let work = |index: &Arc<Projection>| {
            for _ in 0..5 {
                index.thin(&stop).unwrap();
            }
            assert!(!index.thin_due());
        };
        let said = BTreeSet::from([1, 4]);
        let all = BTreeSet::from([1, 2, 3, 4]);
        // Nothing happens unasked.
        assert!(!index.thin_due());
        index.thin(&stop).unwrap();
        assert_eq!(found(&index), all);

        index.drop_unsaid.store(true, Ordering::Relaxed);
        assert!(index.thin_due());
        work(&index);
        assert_eq!(found(&index), said);
        // A later change to such a vector, and a new one, do not bring it in.
        store.write(|tx| tx.touch_vector(2, Tier::Cold)).unwrap();
        put(5, "thought", thought + 10, thought + 190);
        index.synchronize(Tier::Cold).unwrap();
        assert_eq!(found(&index), said);
        // The larger segments were for once.
        let optimizers = index.cold.current().unwrap().0.config().optimizers.clone().unwrap();
        assert_eq!(optimizers.max_segment_size, config_for(Tier::Cold).optimizers.unwrap().max_segment_size);
        // Neither a restart nor a new index changes that.
        drop(index);
        let index = Projection::open(store.clone(), ModelSignature::pinned()).unwrap();
        index.synchronize(Tier::Cold).unwrap();
        assert_eq!(found(&index), said);
        index.drop_unsaid.store(true, Ordering::Relaxed);
        assert!(!index.thin_due());
        index.rebuild(Tier::Cold, &stop).unwrap();
        assert_eq!(found(&index), said);

        // The database kept them all, so they can return.
        let kept: i64 = store.read(|tx| Ok(tx.sql().query_row("SELECT count(*) FROM vector_blobs", [], |r| r.get(0))?)).unwrap();
        assert_eq!(kept, 5);
        index.drop_unsaid.store(false, Ordering::Relaxed);
        // As a killed merge leaves it.
        let limit = |index: &Projection| index.cold.current().unwrap().0.config().optimizers.clone().unwrap();
        let usual = limit(&index);
        let native = index.cold.current().unwrap().0;
        native.set_optimizers_config(EdgeOptimizersConfig { max_segment_size: Some(MERGED), ..usual.clone() }).unwrap();
        drop(native);
        work(&index);
        assert_eq!(limit(&index).max_segment_size, usual.max_segment_size);
        assert_eq!(found(&index), BTreeSet::from([1, 2, 3, 4, 5]));
    }
}
