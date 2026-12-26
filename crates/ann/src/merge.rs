//! Merges the archive index into few large segments: a question reads about as much from a small
//! segment as from a large one, so fewer are faster. No point is removed.
//!
//! Off unless `MEMENTO_ARCHIVE_MERGE=1`. The large limit holds only while this runs: kept, every
//! few new vectors would rebuild a large segment. New vectors therefore gather in small segments
//! again, until there are enough of them for the next merge.
use super::*;
use std::sync::mpsc::RecvTimeoutError;

/// Largest segment, in KiB of vectors.
pub(super) const MERGED: usize = 2_000_000;
/// KiB of one vector.
const VECTOR: usize = 768 * 4 / 1024;
/// Segments more than there need to be before a merge is worth its reading.
const SPARE: usize = 16;

pub(super) fn wanted() -> bool {
    std::env::var("MEMENTO_ARCHIVE_MERGE").is_ok_and(|v| v == "1")
}
/// `left`: what the last merge could not bring together.
fn worth(points: usize, segments: usize, left: usize) -> bool {
    segments >= (points * VECTOR).div_ceil(MERGED).max(left) + SPARE
}
fn usual() -> Result<EdgeOptimizersConfig> {
    config_for(Tier::Cold).optimizers.ok_or_else(unavailable)
}
impl Projection {
    /// Whether `merge` has work.
    pub fn merge_due(&self) -> bool {
        self.merge_archive.load(Ordering::Relaxed)
            && self.cold.current().and_then(|(native, _)| edge(native.info())).is_ok_and(|info| {
                worth(info.points_count, info.segments_count, self.merge_left.load(Ordering::Relaxed))
            })
    }
    /// Merges the archive, which can take more than an hour. Searches go on, and changes are
    /// followed and saved as at any other time. Each large segment replaces its small ones as
    /// soon as it is done. The library cannot be told to stop, so with `stop` the segment under
    /// way is left behind for the end of the process; a later start goes on from the others.
    /// True when the merge is done.
    pub fn merge(&self, stop: &AtomicBool) -> Result<bool> {
        let shard = &self.cold;
        let _maintenance = shard.maintenance.lock().map_err(|_| unavailable())?;
        let (native, _) = shard.current()?;
        edge(native.set_optimizers_config(EdgeOptimizersConfig { max_segment_size: Some(MERGED), ..usual()? }))?;
        let (done, merging) = mpsc::channel();
        let worker = native.clone();
        std::thread::Builder::new().name("memento-merge".into()).spawn(move || {
            // Recalls come first. The threads that build a segment inherit this.
            unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 10) };
            let _ = done.send(optimize(&worker));
        })?;
        let mut next = Instant::now();
        let merged = loop {
            match merging.recv_timeout(Duration::from_millis(500)) {
                Ok(merged) => break merged,
                Err(RecvTimeoutError::Disconnected) => break Err(unavailable()),
                Err(RecvTimeoutError::Timeout) if stop.load(Ordering::Acquire) => return Ok(false),
                Err(RecvTimeoutError::Timeout) => {}
            }
            if Instant::now() < next {
                continue;
            }
            // Behind by more than one batch: go on at once.
            let followed = self.follow_and_save(Tier::Cold);
            shard.ready.store(matches!(followed, Ok(true)), Ordering::Release);
            match followed {
                Ok(true) => next = Instant::now() + SAVE_EVERY,
                Ok(false) => {}
                Err(error) => {
                    eprintln!("Archive changes wait during its merge ({})", memento_domain::jobs::error_category(&error));
                    next = Instant::now() + SAVE_EVERY;
                }
            }
        };
        edge(native.set_optimizers_config(usual()?))?;
        merged?;
        shard.save(true)?;
        self.merge_left.store(edge(native.info())?.segments_count, Ordering::Relaxed);
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use memento_core::{VectorKind, VectorWrite};

    #[test]
    fn a_merge_waits_for_enough_small_segments() {
        // Six million vectors need nine or ten large segments.
        assert!(worth(6_000_000, 73, 0));
        assert!(!worth(6_000_000, 12, 0));
        assert!(!worth(6_000_000, 24, 0));
        assert!(worth(6_000_000, 25, 0));
        // What could not be merged is not tried again until as many came on top.
        assert!(!worth(6_000_000, 25, 12));
        assert!(worth(6_000_000, 28, 12));
        assert!(!worth(0, 2, 0));
    }
    #[test]
    fn a_merge_keeps_every_point_and_follows_changes_and_a_start_cleans_up_after_a_killed_one() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        let store = Store::open(dir.path()).unwrap();
        let put = |seq: i64| {
            store
                .write(|tx| {
                    let mut v = [0.; 768];
                    v[0] = 1.;
                    v[seq as usize] = 0.1;
                    tx.put_vector(&VectorWrite {
                        seq,
                        target: format!("piece-{seq}"),
                        kind: VectorKind::Node,
                        version: 1,
                        current: true,
                        tier: Tier::Cold,
                        embedding: F32Blob::from_values(&v)?,
                    })?;
                    Ok(())
                })
                .unwrap()
        };
        let index = Projection::open(store.clone(), ModelSignature::pinned()).unwrap();
        let stop = AtomicBool::new(false);
        (1..=20).for_each(put);
        index.rebuild(Tier::Cold, &stop).unwrap();
        let points = |index: &Projection| index.cold.current().unwrap().0.info().unwrap().points_count;
        let limit = |index: &Projection| {
            index.cold.current().unwrap().0.config().optimizers.clone().unwrap().max_segment_size
        };
        let small = usual().unwrap().max_segment_size;
        assert!(!index.merge_due());
        put(21);
        assert!(index.merge(&stop).unwrap());
        index.synchronize(Tier::Cold).unwrap();
        assert_eq!((points(&index), limit(&index)), (21, small));
        // A stop does not wait for the merge, which leaves the large limit behind.
        assert!(!index.merge(&AtomicBool::new(true)).unwrap());

        // As a kill leaves it: the large limit and an unfinished segment.
        let native = index.cold.current().unwrap().0;
        let large = EdgeOptimizersConfig { max_segment_size: Some(MERGED), ..usual().unwrap() };
        native.set_optimizers_config(large).unwrap();
        let unfinished = index.cold.path.join("edge").join(UNFINISHED);
        std::fs::create_dir_all(unfinished.join("segment")).unwrap();
        std::fs::write(unfinished.join("segment/part"), "half").unwrap();
        while Arc::strong_count(&native) > 2 {
            std::thread::sleep(Duration::from_millis(5));
        }
        drop((native, index));
        let index = Projection::open(store.clone(), ModelSignature::pinned()).unwrap();
        index.synchronize(Tier::Cold).unwrap();
        assert_eq!((points(&index), limit(&index)), (21, small));
        assert!(!unfinished.exists());
    }
}
