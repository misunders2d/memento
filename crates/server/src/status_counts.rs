//! Stored-row and search-index counts for `/status`, taken off the request path. On a
//! large store they read tens of gigabytes beside live recall (4 to 24 minutes measured),
//! so each part is counted alone and again only once it is old for what it cost. The
//! latest counts are kept across restarts.
use crate::{
    operational_status::{Part, STORED},
    state_file,
};
use memento_core::{Error, Result, Store};
use memento_domain::jobs::timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::watch;

/// Longest wait of one request, inside the runner's 15-second client timeout.
pub const WAIT: Duration = Duration::from_secs(8);
/// Seconds within which a part is cheap enough to be counted for every request.
const QUICK: f64 = 1.;
/// A slower part is counted again once it is this many times older than it took, so it
/// reads the store at most 1 % of the time however often status is asked.
const REST: f64 = 100.;
/// The same for new messages waiting: their number must be recent to be of use, and only
/// the first count after a start is slow (24 s measured, below 1 s once the pages are read).
const REST_MESSAGES: f64 = 10.;
/// Sources remembered at once; the source is free text from the caller.
const SOURCES: usize = 64;
/// SQLite steps between looks for a running recall: a few hundred page reads at most.
const STEPS: i32 = 200;
/// Longest total time one part stands still for recalls. Its snapshot stays open meanwhile,
/// and the write-ahead log grows.
const STAND_STILL: Duration = Duration::from_secs(600);
/// Rename when a part changes its meaning, so that no older count is shown for it. The
/// first `/status` afterwards counts the whole store again.
const FILE: &str = "status-counts-v2.json";
const INDEX: [(&str, Part); 1] =
    [("indexing", |db, _, _| crate::indexing::status(db, None, false, false, false))];
const MESSAGES: [(&str, Part); 1] = [("messages", |db, _, _| crate::indexing::waiting_messages(db))];

/// What is counted: the search index, new messages waiting for it, all stored rows or those of one source.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Of {
    Index,
    Messages,
    Store,
    Source(String),
}
impl Of {
    fn parts(&self) -> &'static [(&'static str, Part)] {
        match self {
            Of::Index => &INDEX,
            Of::Messages => &MESSAGES,
            _ => &STORED,
        }
    }
    fn rest(&self) -> f64 {
        if *self == Of::Messages { REST_MESSAGES } else { REST }
    }
    fn source(&self) -> Option<&str> {
        match self {
            Of::Source(source) => Some(source),
            _ => None,
        }
    }
}
#[derive(Clone, Serialize, Deserialize)]
struct Counted {
    at: f64,
    took: f64,
    counts: Value,
}
impl Counted {
    /// A clock that was set back must not keep a count forever: hence the distance.
    fn due(&self, now: f64, rest: f64) -> bool {
        self.took < QUICK || (now - self.at).abs() >= self.took * rest
    }
}
#[derive(Default)]
struct Entry {
    parts: BTreeMap<String, Counted>,
    /// True once only parts are left that outlast a request; closed by the counting
    /// thread when it ends, however it ends.
    running: Option<watch::Receiver<bool>>,
}
impl Entry {
    fn running(&self) -> Option<watch::Receiver<bool>> {
        self.running.clone().filter(|run| run.has_changed().is_ok())
    }
}
#[derive(Default)]
pub struct StatusCounts {
    entries: Mutex<HashMap<Of, Entry>>,
    /// One slow part reads the store at a time.
    turn: Mutex<()>,
    /// One thread writes the file at a time.
    file: Mutex<()>,
    pub(crate) recalls: Arc<AtomicUsize>,
}
/// While it lives a recall is running, and no count reads the store.
pub struct Recalling(Arc<AtomicUsize>);
impl Drop for Recalling {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}
fn held<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|e| e.into_inner())
}
impl StatusCounts {
    /// Starts from the counts kept by the previous run of this database, if any.
    pub fn load(store: &Store) -> Self {
        let saved = state_file::read(store, FILE)
            .and_then(|mut saved| serde_json::from_value(saved["counts"].take()).ok());
        let entries: Vec<(Of, BTreeMap<String, Counted>)> = saved.unwrap_or_default();
        let entry = |(of, parts)| (of, Entry { parts, running: None });
        Self {
            entries: Mutex::new(entries.into_iter().map(entry).collect()),
            turn: Mutex::default(),
            file: Mutex::default(),
            recalls: Arc::default(),
        }
    }
    pub fn recalling(&self) -> Recalling {
        self.recalls.fetch_add(1, Ordering::AcqRel);
        Recalling(self.recalls.clone())
    }
    /// Makes the count read on `db` stand still while a recall is running: beside it, a
    /// recall waited for the disk (median 3.9 s instead of 1.8 s measured). Adds the
    /// microseconds it stood still to `stood`.
    fn give_way(&self, db: &rusqlite::Connection, stood: &Arc<AtomicU64>) {
        let (recalls, stood) = (self.recalls.clone(), stood.clone());
        let look = Duration::from_millis(20);
        db.progress_handler(
            STEPS,
            Some(move || {
                while recalls.load(Ordering::Acquire) > 0
                    && stood.load(Ordering::Relaxed) < STAND_STILL.as_micros() as u64
                {
                    let began = Instant::now();
                    std::thread::sleep(look);
                    stood.fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
                }
                false
            }),
        );
    }
    /// Latest counts, after counting again what is due and can be done by `until`.
    pub async fn get(
        self: &Arc<Self>,
        store: &Arc<Store>,
        of: &Of,
        until: Instant,
    ) -> Result<Value> {
        let mut running = self.start(store, of)?;
        if let Some(running) = &mut running {
            let _ = tokio::time::timeout_at(until.into(), running.wait_for(|slow| *slow)).await;
        }
        let ended = running.is_none_or(|run| run.has_changed().is_err());
        let latest = self.latest(of);
        if ended && latest.get("counting").is_some() {
            return Err(Error::Unavailable("Status counts failed"));
        }
        Ok(latest)
    }
    /// Latest counts by part, each with its own age, without starting any. A part that
    /// was never counted is absent and `counting` is set.
    pub fn latest(&self, of: &Of) -> Value {
        let now = timestamp();
        let entries = held(&self.entries);
        let mut latest = json!({});
        for (name, _) in of.parts() {
            let Some(counted) = entries.get(of).and_then(|entry| entry.parts.get(*name)) else {
                latest["counting"] = json!(true);
                continue;
            };
            latest[name] = counted.counts.clone();
            latest[name]["counted_at"] = json!(counted.at);
            latest[name]["age_seconds"] = json!((now - counted.at).max(0.).round());
        }
        latest
    }
    /// The running count, started if a part is due.
    fn start(
        self: &Arc<Self>,
        store: &Arc<Store>,
        of: &Of,
    ) -> Result<Option<watch::Receiver<bool>>> {
        let now = timestamp();
        let mut entries = held(&self.entries);
        if !entries.contains_key(of) && entries.len() >= SOURCES {
            let newest = |entry: &Entry| entry.parts.values().fold(0., |at: f64, c| at.max(c.at));
            let oldest = entries
                .iter()
                .filter(|(of, entry)| of.source().is_some() && entry.running().is_none())
                .min_by(|a, b| newest(a.1).total_cmp(&newest(b.1)))
                .map(|(of, _)| of.clone())
                .ok_or(Error::Unavailable("Too many status counts are running"))?;
            entries.remove(&oldest);
        }
        let entry = entries.entry(of.clone()).or_default();
        if let Some(running) = entry.running() {
            return Ok(Some(running));
        }
        let mut due: Vec<_> = of
            .parts()
            .iter()
            .map(|part| (entry.parts.get(part.0), *part))
            .filter(|(last, _)| last.is_none_or(|last| last.due(now, of.rest())))
            .map(|(last, part)| (last.map(|last| last.took), part))
            .collect();
        if due.is_empty() {
            return Ok(None);
        }
        // New and quick parts first: a request waits for those only.
        due.sort_by(|a, b| a.0.unwrap_or(0.).total_cmp(&b.0.unwrap_or(0.)));
        let (slow, running) = watch::channel(false);
        entry.running = Some(running.clone());
        let (counts, store, of) = (self.clone(), store.clone(), of.clone());
        std::thread::spawn(move || counts.count(&store, &of, due, slow));
        Ok(Some(running))
    }
    fn count(
        &self,
        store: &Store,
        of: &Of,
        due: Vec<(Option<f64>, (&'static str, Part))>,
        slow: watch::Sender<bool>,
    ) {
        let (began, mut ok, mut stages) = (Instant::now(), true, Vec::new());
        for (last_took, (name, part)) in due {
            if last_took.is_some_and(|took| took >= WAIT.as_secs_f64()) {
                slow.send_replace(true);
            }
            let turn = last_took.is_none_or(|took| took >= QUICK).then(|| held(&self.turn));
            let (at, started) = (timestamp(), Instant::now());
            // Each part in its own snapshot: while one is open, the write-ahead log only grows.
            let stood = Arc::<AtomicU64>::default();
            let counted = store.read(|tx| {
                self.give_way(tx.sql(), &stood);
                part(tx.sql(), of.source(), at)
            });
            // What it read, not how long it stood still: `took` decides when it is due again.
            let stood = Duration::from_micros(stood.load(Ordering::Relaxed));
            let took = started.elapsed().saturating_sub(stood);
            drop(turn);
            stages.push((name, took.as_micros()));
            let Ok(counts) = counted else {
                ok = false;
                continue;
            };
            let took = took.as_secs_f64();
            let counted = Counted { at, took, counts };
            held(&self.entries).entry(of.clone()).or_default().parts.insert(name.into(), counted);
            if took.max(last_took.unwrap_or(0.)) >= QUICK && self.save(store).is_err() {
                eprintln!("Status counts were not saved; a restart counts again");
            }
        }
        log("status_count_timing", ok, of.source().is_some(), began, stages);
    }
    fn save(&self, store: &Store) -> Result<()> {
        let _file = held(&self.file);
        let counts = {
            let entries = held(&self.entries);
            json!(entries.iter().map(|(of, entry)| (of, &entry.parts)).collect::<Vec<_>>())
        };
        state_file::write(store, FILE, json!({"counts":counts}))
    }
}
/// One stderr line: section names and microseconds only.
pub fn log(
    event: &str,
    ok: bool,
    source_filtered: bool,
    started: Instant,
    stages: Vec<(&'static str, u128)>,
) {
    let stages_us: serde_json::Map<String, Value> =
        stages.into_iter().map(|(k, v)| (k.to_owned(), json!(v as u64))).collect();
    let _ = std::io::Write::write_all(
        &mut std::io::stderr(),
        format!(
            "{}\n",
            json!({
                "event":event,
                "ok":ok,
                "source_filtered":source_filtered,
                "total_us":started.elapsed().as_micros() as u64,
                "stages_us":stages_us
            })
        )
        .as_bytes(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capture(store: &Store, event: &str) {
        store
            .capture(
                serde_json::from_value(json!({
                    "source":"synthetic",
                    "event_id":event,
                    "conversation_id":"thread",
                    "kind":"user",
                    "text":"Status count fixture",
                    "metadata":{}
                }))
                .unwrap(),
            )
            .unwrap();
    }
    fn fixture() -> (tempfile::TempDir, Arc<Store>, Arc<StatusCounts>) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        capture(&store, "one");
        (dir, store, Arc::new(StatusCounts::default()))
    }
    fn soon() -> Instant {
        Instant::now() + WAIT
    }
    fn fresh(part: &Value) -> bool {
        part["age_seconds"].as_f64().unwrap() < 30.
    }
    /// Makes one part look counted at `at` within `took` seconds.
    fn set(counts: &StatusCounts, of: &Of, part: &str, at: f64, took: f64) {
        let mut entries = held(&counts.entries);
        let counted = entries.get_mut(of).unwrap().parts.get_mut(part).unwrap();
        (counted.at, counted.took) = (at, took);
    }
    async fn finished(counts: &StatusCounts, of: &Of) {
        let running = held(&counts.entries)[of].running();
        if let Some(mut running) = running {
            let _ = running.wait_for(|_| false).await;
        }
    }

    #[tokio::test]
    async fn a_quick_store_is_recounted_for_every_request() {
        let (_dir, store, counts) = fixture();
        let first = counts.get(&store, &Of::Store, soon()).await.unwrap();
        assert_eq!(first["captured"]["episodes"], 1);
        assert!(STORED.iter().all(|(name, _)| fresh(&first[name])));
        assert!(first.get("counting").is_none());
        let index = counts.get(&store, &Of::Index, soon()).await.unwrap();
        assert_eq!(index["indexing"]["unprepared_episodes"], 1);
        capture(&store, "two");
        let second = counts.get(&store, &Of::Store, soon()).await.unwrap();
        assert_eq!(second["captured"]["episodes"], 2);
        let index = counts.get(&store, &Of::Index, soon()).await.unwrap();
        assert_eq!(index["indexing"]["unprepared_episodes"], 2);
        let other = counts.get(&store, &Of::Source("other".into()), soon()).await.unwrap();
        assert_eq!(other["captured"]["episodes"], 0);
        // Nothing slow was counted, so nothing is worth keeping.
        assert!(state_file::read(&store, FILE).is_none());
    }

    #[tokio::test]
    async fn a_slow_part_answers_from_its_latest_count_and_rests_a_hundred_times_its_cost() {
        let (_dir, store, counts) = fixture();
        let of = Of::Store;
        // First count still running: absent, not zero; a second request joins it.
        let blocked = held(&counts.turn);
        for _ in 0..2 {
            let until = Instant::now() + Duration::from_millis(50);
            assert_eq!(counts.get(&store, &of, until).await.unwrap(), json!({"counting":true}));
        }
        drop(blocked);
        assert_eq!(counts.get(&store, &of, soon()).await.unwrap()["captured"]["episodes"], 1);

        // Not old enough for what it cost: served with its age. The other parts are fresh.
        capture(&store, "two");
        let (now, took) = (timestamp(), WAIT.as_secs_f64());
        set(&counts, &of, "captured", now - took * REST + 60., took);
        let recent = counts.get(&store, &of, soon()).await.unwrap();
        assert_eq!(recent["captured"]["episodes"], 1);
        assert!(recent["captured"]["age_seconds"].as_f64().unwrap() >= took * REST - 60.);
        assert!(fresh(&recent["extraction"]));

        // Old enough: the request takes the quick parts fresh and leaves the slow one behind.
        // A clock that was set back does not make a count last forever.
        for (at, episodes) in [(now - took * REST, 2), (now + took * REST + 60., 3)] {
            finished(&counts, &of).await;
            set(&counts, &of, "captured", at, took);
            set(&counts, &of, "extraction", now - 60., 0.);
            let (blocked, asked) = (held(&counts.turn), Instant::now());
            let old = counts.get(&store, &of, soon()).await.unwrap();
            assert!(asked.elapsed() < WAIT / 2);
            assert_eq!(old["captured"]["counted_at"], at);
            assert!(fresh(&old["extraction"]));
            // Another slow count is reading the store: this one waits for it.
            std::thread::sleep(Duration::from_millis(50));
            assert_eq!(counts.latest(&of)["captured"]["counted_at"], at);
            drop(blocked);
            finished(&counts, &of).await;
            assert_eq!(counts.latest(&of)["captured"]["episodes"], episodes);
            capture(&store, &format!("after {episodes}"));
        }
        // Waiting messages: a first slow count does not hide the recent number for long.
        let of = Of::Messages;
        counts.get(&store, &of, soon()).await.unwrap();
        finished(&counts, &of).await;
        set(&counts, &of, "messages", timestamp() - 241., 24.);
        counts.get(&store, &of, soon()).await.unwrap();
        finished(&counts, &of).await;
        assert!(fresh(&counts.latest(&of)["messages"]));
        let of = Of::Store;
        // What was slow is kept for the next start.
        let kept = StatusCounts::load(&store).latest(&of);
        assert_eq!(kept["captured"]["episodes"], 3);
    }

    #[tokio::test]
    async fn a_count_stands_still_while_a_recall_is_running() {
        let (_dir, store, counts) = fixture();
        for n in 0..300 {
            capture(&store, &format!("more {n}"));
        }
        let (first, second) = (counts.recalling(), counts.recalling());
        let until = || Instant::now() + Duration::from_millis(300);
        for recall in [first, second] {
            let waiting = counts.get(&store, &Of::Store, until()).await.unwrap();
            assert!(waiting.get("captured").is_none() && waiting["counting"] == true);
            drop(recall);
        }
        let counted = counts.get(&store, &Of::Store, soon()).await.unwrap();
        assert_eq!(counted["captured"]["episodes"], 301);
        assert!(counted.get("counting").is_none());
        // Standing still for 600 ms is not reading: it must not put off the next count.
        let took: f64 = held(&counts.entries)[&Of::Store].parts.values().map(|part| part.took).sum();
        assert!(took < 0.3, "{took}");
    }

    #[tokio::test]
    async fn a_failing_part_keeps_its_latest_count_and_is_an_error_without_one() {
        let (_dir, store, counts) = fixture();
        counts.get(&store, &Of::Store, soon()).await.unwrap();
        capture(&store, "two");
        store
            .write(|tx| Ok(tx.sql().execute_batch("DROP INDEX raw_frames_status_cover_v1")?))
            .unwrap();
        let kept = counts.get(&store, &Of::Store, soon()).await.unwrap();
        assert_eq!(kept["captured"]["episodes"], 2);
        assert_eq!(kept["raw_storage"]["compressed_raw_episodes"], 0);
        let restarted = Arc::new(StatusCounts::default());
        assert!(restarted.get(&store, &Of::Store, soon()).await.is_err());
        assert_eq!(restarted.latest(&Of::Store)["captured"]["episodes"], 2);
    }

    #[tokio::test]
    async fn slow_counts_survive_a_restart_but_not_another_database() {
        let (dir, store, counts) = fixture();
        for of in [Of::Store, Of::Index, Of::Source("synthetic".into())] {
            counts.get(&store, &of, soon()).await.unwrap();
        }
        let at = timestamp() - 60.;
        for (name, _) in STORED {
            set(&counts, &Of::Store, name, at, 60.);
        }
        counts.save(&store).unwrap();
        capture(&store, "two");
        let restarted = Arc::new(StatusCounts::load(&store));
        let kept = restarted.get(&store, &Of::Store, soon()).await.unwrap();
        assert!(held(&restarted.entries)[&Of::Store].running.is_none());
        assert!(STORED.iter().all(|(name, _)| kept[name]["counted_at"] == at));
        assert_eq!(kept["captured"]["episodes"], 1);
        assert_eq!(restarted.latest(&Of::Index)["indexing"]["unprepared_episodes"], 1);
        assert_eq!(restarted.latest(&Of::Source("synthetic".into()))["captured"]["episodes"], 1);

        let other = Store::open(dir.path().join("other")).unwrap();
        let path = |store: &Store| store.data_dir().join(FILE);
        std::fs::copy(path(&store), path(&other)).unwrap();
        assert_eq!(StatusCounts::load(&other).latest(&Of::Store), json!({"counting":true}));
        std::fs::write(path(&store), "{").unwrap();
        assert_eq!(StatusCounts::load(&store).latest(&Of::Store), json!({"counting":true}));
    }

    #[tokio::test]
    async fn remembered_sources_are_bounded_and_keep_the_whole_store_count() {
        let (_dir, store, counts) = fixture();
        for of in [Of::Store, Of::Index] {
            counts.get(&store, &of, soon()).await.unwrap();
        }
        for n in 0..SOURCES + 5 {
            counts.get(&store, &Of::Source(format!("s{n}")), soon()).await.unwrap();
        }
        let entries = held(&counts.entries);
        assert_eq!(entries.len(), SOURCES);
        assert!(entries.contains_key(&Of::Store) && entries.contains_key(&Of::Index));
    }
}
