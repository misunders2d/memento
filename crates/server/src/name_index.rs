//! Whole-prompt exact-name lookup (J2). A process-local phrase index over the
//! append-only name sources (entity node versions, merge aliases, entity
//! candidates), caught up by rowid on each read cut. It only proposes targets:
//! visibility, current version, merges, forgetting and scope are decided live by
//! the caller's SQL on its own cut, so a stale phrase is never exposed.
//!
//! The service registers it before serving and builds it in the background; until that
//! build is ready, `lookup` returns `Building` and the caller keeps main's selection
//! alone (whole-prompt names are additive only) and reports reduced coverage.
//! Each completed build logs its size and time (`name_index_build`): the tripwire for
//! moving to a writer-maintained SQLite phrase table.
use memento_core::{Result, Store};
use memento_domain::unicode::{collision_tokens, name_tokens};
use rusqlite::Connection;
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Condvar, LazyLock, Mutex, RwLock, TryLockError},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    Node,
    Alias,
    Candidate,
}
// Each source reads strictly in rowid order and its watermark follows the last row
// indexed, so a read interrupted part-way (deadline, error) resumes after that row and
// never indexes a row twice. Nodes index the same 240-character spelling the live
// containment check reads. The last column is the row's place in its keyword table.
const SOURCES: [(Kind, &str); 3] = [
    // Every version of every entity node: the caller keeps only current names.
    (
        Kind::Node,
        "SELECT rowid,substr(text,1,240),(SELECT d.seq FROM node_fts_documents d WHERE d.id=n.id) \
        FROM node_versions n WHERE rowid>?1 AND rowid<=?2 AND (n.type IN \
        ('person','organization','project','concept','place','tool') OR EXISTS(SELECT 1 FROM memory_types t \
        WHERE t.name=n.type AND t.category='entity')) ORDER BY rowid",
    ),
    (Kind::Alias, "SELECT rowid,text,rowid FROM alias_fts WHERE rowid>?1 AND rowid<=?2 ORDER BY rowid"),
    (
        Kind::Candidate,
        "SELECT rowid,text,rowid FROM candidates WHERE rowid>?1 AND rowid<=?2 AND kind='entity' ORDER BY rowid",
    ),
];
const TABLES: [&str; 3] = ["node_versions", "alias_fts", "candidates"];
// Tripwire (J2 reuse decision): past either bound the in-memory cache gives way to a
// writer-maintained SQLite phrase table.
const BYTES_BUDGET: usize = 256 << 20;
// Widest posting list a collision check reads (every version of every name or alias spelling
// one token). A wider one is not evidence either way: the caller declines.
const TOKEN_ROWS: usize = 256;
const BUILD_BUDGET_MS: u128 = 3_000;

// Rowid span one bounded read covers. A source's watermark moves to the top of each span read, so
// an interrupted catch-up never rereads a span it finished, however many of its rows the entity
// filter dropped (a long filtered-out tail is walked once, not once per interruption).
const BATCH: i64 = 8192;

#[derive(Default, Debug, PartialEq)]
struct TrieNode {
    children: HashMap<String, TrieNode>,
    rows: Vec<(Kind, i64)>,
}

impl TrieNode {
    fn insert(&mut self, tokens: Vec<String>, row: (Kind, i64)) {
        let mut node = self;
        for token in tokens {
            node = node.children.entry(token).or_default();
        }
        node.rows.push(row);
    }
    fn size(&self) -> (usize, usize) {
        let mut rows = self.rows.len();
        let mut bytes = 16 * self.rows.capacity();
        for (token, child) in &self.children {
            let (child_rows, child_bytes) = child.size();
            rows += child_rows;
            bytes += 64 + token.len() + child_bytes;
        }
        (rows, bytes)
    }
    #[cfg(test)]
    fn collect_normalized(&self, prefix: &mut Vec<String>, out: &mut Vec<(Vec<String>, Vec<(Kind, i64)>)>) {
        if !self.rows.is_empty() {
            let mut rows = self.rows.clone();
            rows.sort();
            out.push((prefix.clone(), rows));
        }
        for (token, child) in &self.children {
            prefix.push(token.clone());
            child.collect_normalized(prefix, out);
            prefix.pop();
        }
    }
}

/// Which rows of the keyword tables are entities, one byte each: SQL tests a match with
/// `substr(?,rowid,1)=x'01'` and reads nothing of the many matches that are other memories.
#[derive(Clone, Default, Debug, PartialEq)]
pub struct Entities {
    /// `node_fts` rows. A node that was an entity in any version stays marked.
    pub nodes: Vec<u8>,
    /// `candidate_fts` rows.
    pub candidates: Vec<u8>,
}
impl Entities {
    fn mark(&mut self, kind: Kind, row: Option<i64>) {
        let rows = match kind {
            Kind::Node => &mut self.nodes,
            Kind::Candidate => &mut self.candidates,
            Kind::Alias => return,
        };
        if let Some(row) = row.and_then(|row| usize::try_from(row).ok()).filter(|row| *row > 0) {
            if rows.len() < row {
                rows.resize(row, 0);
            }
            rows[row - 1] = 1;
        }
    }
}

#[derive(Default, Debug, PartialEq)]
pub struct NameIndex {
    // rowid watermarks per source.
    marks: [i64; 3],
    // The entity typing (`memory_types` max rowid) every indexed row was spelled under; `None`
    // until the first read. Rows are only ever added under one typing: a cut on another typing
    // never advances this index (see `Ready::sync`).
    typing: Option<i64>,
    // Token prefix trie over exact name token sequences -> source rows that spell it.
    root: TrieNode,
    // Collision token (see `collision_tokens`) -> source rows spelling it anywhere in the name,
    // gloss included. Collision evidence only; no lookup of a name reads it.
    by_token: HashMap<String, Vec<(Kind, i64)>>,
    // Exact name tokens for alias_fts rows -> alias rowids (speeds up connection_name_matches).
    alias_by_token: HashMap<String, Vec<i64>>,
    entities: Entities,
    // Set while a build from scratch is incomplete; cleared and logged when it completes.
    building: Option<Instant>,
}
impl NameIndex {
    /// Reads every source forward to this cut, in rowid spans, resuming after the last row
    /// indexed; true when it got there. `stop` is checked between spans (false: stopped early,
    /// resumable by any cut of the same typing); the caller's SQL progress handler interrupts a
    /// span as an error, also resumable. An index spelled under another typing than the cut's is
    /// never advanced (the caller decides between reading it as is and replacing it).
    fn catch_up(&mut self, db: &Connection, stop: Option<Instant>) -> Result<bool> {
        let max = |table: &str| -> Result<i64> {
            Ok(db.query_row(&format!("SELECT coalesce(max(rowid),0) FROM {table}"), [], |r| r.get(0))?)
        };
        let tops = [max(TABLES[0])?, max(TABLES[1])?, max(TABLES[2])?];
        let typing = max("memory_types")?;
        match self.typing {
            None => {
                self.typing = Some(typing);
                if typing > 0 || tops.iter().any(|top| *top > 0) {
                    self.building = Some(Instant::now());
                }
            }
            Some(held) if held == typing => {}
            Some(_) => return Err(memento_core::Error::Unavailable("Name index typing changed")),
        }
        for (i, (kind, sql)) in SOURCES.iter().enumerate() {
            while self.marks[i] < tops[i] {
                if stop.is_some_and(|stop| Instant::now() >= stop) {
                    return Ok(false);
                }
                let upper = tops[i].min(self.marks[i].saturating_add(BATCH));
                let mut statement = db.prepare_cached(sql)?;
                let mut found = statement.query(rusqlite::params![self.marks[i], upper])?;
                while let Some(row) = found.next()? {
                    let (rowid, text): (i64, String) = (row.get(0)?, row.get(1)?);
                    self.entities.mark(*kind, row.get(2)?);
                    let mut spelled = collision_tokens(&text);
                    spelled.sort();
                    spelled.dedup();
                    for token in spelled {
                        self.by_token.entry(token).or_default().push((*kind, rowid));
                    }
                    let tokens = name_tokens(&text);
                    if !tokens.is_empty() {
                        if *kind == Kind::Alias {
                            let mut unique = tokens.clone();
                            unique.sort();
                            unique.dedup();
                            for token in unique {
                                self.alias_by_token.entry(token).or_default().push(rowid);
                            }
                        }
                        self.root.insert(tokens, (*kind, rowid));
                    }
                    self.marks[i] = rowid;
                }
                self.marks[i] = upper;
            }
        }
        if let Some(started) = self.building.take() {
            report(self, started.elapsed().as_millis());
        }
        Ok(true)
    }
    /// Whether every row this cut can see is already indexed (and so a read of this index sees
    /// at least what the cut sees), without reading any source.
    fn covers(&self, db: &Connection) -> Result<bool> {
        for (i, table) in TABLES.iter().enumerate() {
            let top: i64 = db.query_row(&format!("SELECT coalesce(max(rowid),0) FROM {table}"), [], |r| r.get(0))?;
            if top > self.marks[i] {
                return Ok(false);
            }
        }
        Ok(true)
    }
    /// Source rows whose whole name appears as a contiguous token window anywhere in
    /// `prompt`; no token cap, no ranking before containment.
    /// Walks the token trie in O(prompt_len * matched_depth) instead of scanning first-token buckets.
    /// Names of fewer than `shortest` tokens are left out.
    fn lookup(&self, prompt: &[String], shortest: usize, until: Instant) -> Result<Vec<(Kind, i64)>> {
        let expired = || {
            (Instant::now() >= until)
                .then_some(memento_core::Error::Unavailable(memento_core::store::READ_DEADLINE))
        };
        let mut found = HashSet::new();
        let mut work = 0usize;
        for start in 0..prompt.len() {
            if let Some(error) = expired() {
                return Err(error);
            }
            let mut node = &self.root;
            for (depth, token) in prompt[start..].iter().enumerate() {
                let Some(next) = node.children.get(token) else {
                    break;
                };
                node = next;
                if depth + 1 < shortest {
                    continue;
                }
                work += 1 + node.rows.len();
                if work >= 1024 {
                    work = 0;
                    if let Some(error) = expired() {
                        return Err(error);
                    }
                }
                if !node.rows.is_empty() {
                    found.extend(node.rows.iter().copied());
                }
            }
        }
        if let Some(error) = expired() {
            return Err(error);
        }
        let mut found = found.into_iter().collect::<Vec<_>>();
        found.sort();
        Ok(found)
    }
    /// Alias rowids carrying at least one exact name token from `tokens`.
    fn alias_candidates_inner(&self, tokens: &HashSet<String>) -> Vec<i64> {
        let mut rowids = Vec::new();
        for token in tokens {
            if let Some(list) = self.alias_by_token.get(token) {
                rowids.extend(list.iter().copied());
            }
        }
        rowids.sort_unstable();
        rowids.dedup();
        rowids
    }
    /// Source rows spelling `token` anywhere (collision tokens), at most `TOKEN_ROWS` of them;
    /// `None` when there are more. The copy stops one past the cap, so a wide posting list never
    /// costs more than the cap while the index lock is held.
    fn token_rows(&self, token: &str) -> Option<Vec<(Kind, i64)>> {
        let mut rows = self
            .by_token
            .get(token)
            .map(|postings| postings.iter().copied().take(TOKEN_ROWS + 1).collect::<Vec<_>>())
            .unwrap_or_default();
        (rows.len() <= TOKEN_ROWS).then(|| {
            rows.sort();
            rows
        })
    }
    /// Indexed rows (R) and an estimate of the heap they hold: map entries, token
    /// strings and postings.
    fn size(&self) -> (usize, usize) {
        let (rows, mut bytes) = self.root.size();
        for (token, postings) in &self.by_token {
            bytes += 64 + token.len() + 16 * postings.capacity();
        }
        for (token, postings) in &self.alias_by_token {
            bytes += 64 + token.len() + 8 * postings.capacity();
        }
        (rows, bytes + self.entities.nodes.capacity() + self.entities.candidates.capacity())
    }
}

/// One stderr line per completed build: rows, estimated bytes, build time, and whether
/// either tripwire bound was crossed.
fn report(index: &NameIndex, build_ms: u128) {
    let (rows, bytes) = index.size();
    let over = bytes > BYTES_BUDGET || build_ms > BUILD_BUDGET_MS;
    let line = format!(
        "name_index_build {}",
        serde_json::json!({"rows": rows, "approx_bytes": bytes, "build_ms": build_ms, "over_budget": over})
    );
    #[cfg(test)]
    if let Ok(mut lines) = LINES.lock() {
        lines.push(line.clone());
    }
    // Never `eprintln!`: it panics on a closed stderr. A lost line is ignored.
    use std::io::Write as _;
    let _ = std::io::stderr().write_all(format!("{line}\n").as_bytes());
}
#[cfg(test)]
pub static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());

enum Slot {
    // Registered at service start; the background build owns it until it is ready.
    Building,
    Ready(Box<Ready>),
}
// A ready database's index and, while a newer entity typing is being indexed, its replacement.
// Every row of `index` was spelled under one typing and `index` is never wiped or advanced
// under another; `next` is swapped in only once it has read every row of its cut.
struct Ready {
    index: NameIndex,
    next: Option<NameIndex>,
}
impl Ready {
    /// The index this cut may read, caught up to it; `None` (a decline: the caller reports the
    /// index as building) when the cut's typing and rows cannot be shown covered in time.
    /// - same typing: the index advances to the cut (an older cut of that typing reads it as is);
    /// - older typing than the index (an older snapshot): never advances it, and reads it only
    ///   when it already holds every row the cut sees;
    /// - newer typing: a replacement is read forward under the cut, a span at a time until
    ///   `until`; the served index stays untouched and only a finished replacement is swapped
    ///   in. A replacement of a still newer typing is left alone by older cuts, and one of an
    ///   older typing is dropped.
    fn sync(&mut self, db: &Connection, until: Instant) -> Result<Option<&NameIndex>> {
        let typing: i64 = db.query_row("SELECT coalesce(max(rowid),0) FROM memory_types", [], |r| r.get(0))?;
        let held = self.index.typing.unwrap_or(0);
        if typing == held {
            self.index.catch_up(db, None)?;
            return Ok(Some(&self.index));
        }
        if typing < held {
            return Ok(self.index.covers(db)?.then_some(&self.index));
        }
        match self.next.as_ref().and_then(|next| next.typing) {
            Some(building) if building > typing => return Ok(None),
            Some(building) if building == typing => {}
            _ => self.next = Some(NameIndex::default()),
        }
        let done = match self.next.as_mut() {
            Some(next) => next.catch_up(db, Some(until))?,
            None => false,
        };
        if !done {
            return Ok(None);
        }
        if let Some(next) = self.next.take() {
            self.index = next;
        }
        Ok(Some(&self.index))
    }
}
struct DbSlot {
    slot: RwLock<Slot>,
    wait: Mutex<()>,
    wake: Condvar,
}

impl DbSlot {
    fn new(slot: Slot) -> Self {
        Self {
            slot: RwLock::new(slot),
            wait: Mutex::new(()),
            wake: Condvar::new(),
        }
    }
    fn try_read_until(&self, until: Instant) -> Result<Option<std::sync::RwLockReadGuard<'_, Slot>>> {
        loop {
            match self.slot.try_read() {
                Ok(guard) => return Ok(Some(guard)),
                Err(TryLockError::Poisoned(_)) => {
                    return Err(memento_core::Error::Unavailable("Name index requires recovery"));
                }
                Err(TryLockError::WouldBlock) => {
                    let left = until.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Ok(None);
                    }
                    let wait = self
                        .wait
                        .lock()
                        .map_err(|_| memento_core::Error::Unavailable("Name index requires recovery"))?;
                    // Re-check after locking `wait` so we never miss a wake notification.
                    if let Ok(guard) = self.slot.try_read() {
                        return Ok(Some(guard));
                    }
                    let _ = self.wake.wait_timeout(wait, left.min(Duration::from_millis(20)));
                }
            }
        }
    }
    fn try_write_until(&self, until: Instant) -> Result<Option<std::sync::RwLockWriteGuard<'_, Slot>>> {
        loop {
            match self.slot.try_write() {
                Ok(guard) => return Ok(Some(guard)),
                Err(TryLockError::Poisoned(_)) => {
                    return Err(memento_core::Error::Unavailable("Name index requires recovery"));
                }
                Err(TryLockError::WouldBlock) => {
                    let left = until.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Ok(None);
                    }
                    let wait = self
                        .wait
                        .lock()
                        .map_err(|_| memento_core::Error::Unavailable("Name index requires recovery"))?;
                    if let Ok(guard) = self.slot.try_write() {
                        return Ok(Some(guard));
                    }
                    let _ = self.wake.wait_timeout(wait, left.min(Duration::from_millis(20)));
                }
            }
        }
    }
    fn notify(&self) {
        if let Ok(_guard) = self.wait.lock() {
            self.wake.notify_all();
        }
    }
}

static INDEXES: LazyLock<RwLock<HashMap<String, Arc<DbSlot>>>> = LazyLock::new(Default::default);
fn uuid(db: &Connection) -> Result<String> {
    Ok(db.query_row("SELECT db_uuid FROM runtime_state WHERE singleton=1", [], |r| r.get(0))?)
}
fn get_slot(uuid: &str) -> Result<Option<Arc<DbSlot>>> {
    Ok(INDEXES
        .read()
        .map_err(|_| memento_core::Error::Unavailable("Name index requires recovery"))?
        .get(uuid)
        .cloned())
}
fn get_or_insert_slot(uuid: &str) -> Result<Arc<DbSlot>> {
    if let Some(slot) = get_slot(uuid)? {
        return Ok(slot);
    }
    let mut map = INDEXES
        .write()
        .map_err(|_| memento_core::Error::Unavailable("Name index requires recovery"))?;
    Ok(map
        .entry(uuid.to_owned())
        .or_insert_with(|| Arc::new(DbSlot::new(Slot::Building)))
        .clone())
}
/// A request's view of the whole-prompt index. Only `Ready` proposes names; otherwise the
/// caller keeps main's selection alone and reports reduced coverage.
#[derive(Debug, PartialEq)]
pub enum Lookup {
    Ready(Vec<(Kind, i64)>),
    // Not built yet for this database (startup build running or retrying, or never
    // registered). A request never builds it.
    Building,
    // Another request held the index past this request's deadline.
    Busy,
}
impl Lookup {
    pub fn coverage(&self) -> Option<&'static str> {
        match self {
            Self::Ready(_) => None,
            Self::Building => Some("building"),
            Self::Busy => Some("busy"),
        }
    }
}
/// Rows (by source and rowid) spelling a whole name contained in `prompt`, read at the
/// caller's cut. Rows newer than that cut may be proposed; the caller's live SQL simply
/// does not find them. The index lock is waited for only until `until`, and the token
/// match stops there too; catch-up SQL is bounded by the caller's progress handler.
pub fn lookup(db: &Connection, prompt: &[String], shortest: usize, until: Instant) -> Result<Lookup> {
    Ok(match with_ready(db, until, |index| index.lookup(prompt, shortest, until))? {
        Ok(found) => Lookup::Ready(found),
        Err(state) => state,
    })
}
/// The source rows spelling the collision `token` anywhere in their name (see
/// `memento_domain::unicode::collision_tokens`), read at the caller's cut under the same lock,
/// building and busy rules as [`lookup`]. `None` when that cannot be shown complete: index not
/// ready, lock busy until `until`, or more than `TOKEN_ROWS` postings. A proposal only: the
/// caller re-reads every row live.
pub fn token_rows(db: &Connection, token: &str, until: Instant) -> Result<Option<Vec<(Kind, i64)>>> {
    Ok(with_ready(db, until, |index| Ok(index.token_rows(token)))?.ok().flatten())
}
/// Candidate `alias_fts` rowids containing any exact name token from `tokens`; `None` when
/// the index is not ready or busy (caller falls back to SQL scan).
pub fn alias_candidates(
    db: &Connection,
    tokens: &HashSet<String>,
    until: Instant,
) -> Result<Option<Vec<i64>>> {
    Ok(with_ready(db, until, |index| Ok(index.alias_candidates_inner(tokens)))?.ok())
}
/// The entity rows of the keyword tables, holding at least every one this cut sees; `None` when
/// the index is not ready or busy (the caller reads every match).
pub fn entities(db: &Connection, until: Instant) -> Result<Option<Entities>> {
    Ok(with_ready(db, until, |index| Ok(index.entities.clone()))?.ok())
}
// Runs `read` on this database's ready index after catching it up to the caller's cut;
// `Err(Building | Busy)` when it cannot, never building one itself.
// Uses a shared read lock whenever the index already covers this cut, falling back to an
// exclusive write lock only when catch-up or typing replacement is needed.
fn with_ready<T>(
    db: &Connection,
    until: Instant,
    read: impl FnOnce(&NameIndex) -> Result<T>,
) -> Result<std::result::Result<T, Lookup>> {
    let uuid = uuid(db)?;
    let Some(db_slot) = get_slot(&uuid)? else {
        return Ok(Err(Lookup::Building));
    };
    // Fast path: shared read lock when index already covers the current cut.
    {
        let Some(guard) = db_slot.try_read_until(until)? else {
            return Ok(Err(Lookup::Busy));
        };
        match &*guard {
            Slot::Building => return Ok(Err(Lookup::Building)),
            Slot::Ready(ready) => {
                let typing: i64 =
                    db.query_row("SELECT coalesce(max(rowid),0) FROM memory_types", [], |r| r.get(0))?;
                let held = ready.index.typing.unwrap_or(0);
                if typing <= held && ready.index.covers(db)? {
                    let result = read(&ready.index)?;
                    drop(guard);
                    db_slot.notify();
                    return Ok(Ok(result));
                }
            }
        }
    }
    // Slow path: acquire exclusive lock to catch up or advance typing replacement.
    let Some(mut guard) = db_slot.try_write_until(until)? else {
        return Ok(Err(Lookup::Busy));
    };
    let result = match &mut *guard {
        Slot::Building => Ok(Err(Lookup::Building)),
        Slot::Ready(ready) => match ready.sync(db, until)? {
            None => Ok(Err(Lookup::Building)),
            Some(index) => Ok(Ok(read(index)?)),
        },
    };
    drop(guard);
    db_slot.notify();
    result
}
/// Registers this database's index as building. Called synchronously at service start,
/// before any request is served, so a request never finds an unregistered slot to build.
pub fn register(store: &Store) -> Result<String> {
    let uuid = store.read(|tx| uuid(tx.sql()))?;
    let _ = get_or_insert_slot(&uuid)?;
    Ok(uuid)
}
// One full build on its own read; on success the slot becomes ready.
fn build(store: &Store, uuid: &str) -> Result<()> {
    let mut index = NameIndex::default();
    store.read(|tx| index.catch_up(tx.sql(), None))?;
    let db_slot = get_or_insert_slot(uuid)?;
    {
        let mut guard = db_slot
            .slot
            .write()
            .map_err(|_| memento_core::Error::Unavailable("Name index requires recovery"))?;
        if matches!(&*guard, Slot::Building) {
            *guard = Slot::Ready(Box::new(Ready { index, next: None }));
        }
    }
    db_slot.notify();
    Ok(())
}
/// Builds a registered database's index on its own thread and read; requests meanwhile
/// keep main's selection and report `building`. A failed build is retried by this thread
/// (1 s doubling to 60 s) until it succeeds or `stop` is set; requests never build.
pub fn build_in_background(
    store: Arc<Store>,
    uuid: String,
    stop: Arc<std::sync::atomic::AtomicBool>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    use std::sync::atomic::Ordering;
    std::thread::Builder::new().name("name-index".into()).spawn(move || {
        let mut wait = std::time::Duration::from_secs(1);
        while !stop.load(Ordering::Acquire) {
            if build(&store, &uuid).is_ok() {
                return;
            }
            use std::io::Write as _;
            let _ = std::io::stderr().write_all(b"name_index_build_failed {\"retry\":true}\n");
            let until = Instant::now() + wait;
            while Instant::now() < until && !stop.load(Ordering::Acquire) {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            wait = (wait * 2).min(std::time::Duration::from_secs(60));
        }
    })
}
/// Registers and builds synchronously (tests and tools that need the index ready).
#[cfg(test)]
pub fn build_now(store: &Store) {
    let uuid = register(store).unwrap();
    build(store, &uuid).unwrap();
}

#[cfg(test)]
pub fn propose(index: &NameIndex, prompt: &[String]) -> Vec<(Kind, i64)> {
    index.lookup(prompt, 1, Instant::now() + std::time::Duration::from_secs(3600)).unwrap()
}
#[cfg(test)]
pub fn rebuilt(db: &Connection) -> Result<NameIndex> {
    let mut index = NameIndex::default();
    index.catch_up(db, None)?;
    Ok(index)
}
#[cfg(test)]
pub fn incremental(db: &Connection, index: &mut NameIndex) -> Result<()> {
    index.catch_up(db, None).map(|_| ())
}
/// The typing the served index was spelled under, and a replacement's typing and watermarks.
#[cfg(test)]
pub fn state(db: &Connection) -> Result<(Option<i64>, Option<(Option<i64>, [i64; 3])>)> {
    let uuid = uuid(db)?;
    let Some(db_slot) = get_slot(&uuid)? else {
        return Ok((None, None));
    };
    let guard = db_slot
        .slot
        .read()
        .map_err(|_| memento_core::Error::Unavailable("Name index requires recovery"))?;
    Ok(match &*guard {
        Slot::Ready(ready) => (ready.index.typing, ready.next.as_ref().map(|next| (next.typing, next.marks))),
        Slot::Building => (None, None),
    })
}
#[cfg(test)]
pub fn normalized(index: &NameIndex) -> Vec<(Vec<String>, Vec<(Kind, i64)>)> {
    let mut out = Vec::new();
    let mut prefix = Vec::new();
    index.root.collect_normalized(&mut prefix, &mut out);
    out.sort();
    out
}

// Recheck-B prior #4: request lock admission and token matching stop at the request's
// bound. A held index lock yields `Busy` by the bound (never an unbounded wait), and a
// bound reached during matching fails as the read deadline.
#[cfg(test)]
mod admission_tests {
    use super::*;
    use std::time::Duration;
    #[test]
    fn held_index_lock_and_long_matching_stop_at_the_request_bound() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        build_now(&store);
        let db_uuid = store.read(|tx| uuid(tx.sql())).unwrap();
        let db_slot = get_slot(&db_uuid).unwrap().unwrap();
        let prompt: Vec<String> = (0..5000).map(|i| format!("token{i}")).collect();
        let (held, release) = (std::sync::Barrier::new(2), std::sync::Barrier::new(2));
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let _guard = db_slot.slot.write().unwrap();
                held.wait();
                release.wait();
            });
            held.wait();
            let started = Instant::now();
            let result = store.read(|tx| lookup(tx.sql(), &prompt, 1, started + Duration::from_millis(30))).unwrap();
            let waited = started.elapsed();
            release.wait();
            assert_eq!(result, Lookup::Busy);
            assert!(waited < Duration::from_millis(500), "lock admission waited {waited:?}");
        });
        // Uncontended, an expired bound stops token matching as the read deadline.
        let mut index = NameIndex::default();
        store.read(|tx| index.catch_up(tx.sql(), None)).unwrap();
        let expired = index.lookup(&prompt, 1, Instant::now() - Duration::from_millis(1));
        assert!(
            matches!(expired, Err(memento_core::Error::Unavailable(memento_core::store::READ_DEADLINE))),
            "{expired:?}"
        );
    }
}

// A newer entity typing is indexed in a replacement; the served index is never wiped, advanced
// under another typing, or read half-built, whichever snapshot asks and however a read ends.
#[cfg(test)]
mod typing_tests {
    use super::*;
    use rusqlite::params;
    use std::sync::{Barrier, atomic::{AtomicUsize, Ordering}};
    use std::time::Duration;

    const PADDING: usize = 20_000;
    fn node(db: &Connection, id: &str, kind: &str, text: &str) -> Result<()> {
        db.execute(
            "INSERT INTO node_versions VALUES(?1,1,'c0',?2,?3,'active',NULL,NULL,NULL,0,'[\"personal\"]')",
            params![id, kind, text],
        )?;
        Ok(())
    }
    // `with_ready` under an interrupt after `after` progress callbacks (None: no interrupt).
    fn interrupted(store: &Store, prompt: &[String], after: Option<usize>) -> Result<Lookup> {
        store.read(|tx| {
            let db = tx.sql();
            let calls = std::sync::Arc::new(AtomicUsize::new(0));
            if let Some(after) = after {
                db.progress_handler(8, Some(move || calls.fetch_add(1, Ordering::Relaxed) >= after));
            }
            let result = lookup(db, prompt, 1, Instant::now() + Duration::from_secs(60));
            db.progress_handler(0, None::<fn() -> bool>);
            result
        })
    }
    fn served(store: &Store) -> (Option<i64>, Option<(Option<i64>, [i64; 3])>) {
        store.read(|tx| state(tx.sql())).unwrap()
    }

    // Rows of a type that is not an entity yet sit below an older snapshot's rowids. A newer
    // snapshot (the type is now an entity) starts the replacement and is interrupted part-way;
    // the older snapshot then reads and catches up, and the newer one finishes. Nothing the
    // older snapshot does may skip those rows for the new typing, and the half-built replacement
    // is never served.
    #[test]
    fn an_interrupted_typing_rebuild_is_never_served_or_advanced_by_an_older_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        store
            .write(|tx| {
                let db = tx.sql();
                db.execute("INSERT INTO graph_commits VALUES('c0','c0','{}','{}','owner','Fixture','2026-01-01T00:00:00Z')", [])?;
                for i in 0..20 {
                    node(db, &format!("p{i}"), "person", &format!("Brisk{i} Otter"))?;
                }
                node(db, "boat", "vessel", "Saltmarsh Lark")?;
                for i in 0..PADDING {
                    node(db, &format!("pad{i}"), "vessel", &format!("Pad{i} Skiff"))?;
                }
                Ok(())
            })
            .unwrap();
        build_now(&store);
        let (typing_before, next) = served(&store);
        assert!(typing_before.is_some() && next.is_none());
        let prompt = name_tokens("ask about Saltmarsh Lark today");
        let rows = |found: Lookup| match found {
            Lookup::Ready(rows) => Some(rows),
            _ => None,
        };
        // The older snapshot: sees the vessel rows, not yet an entity type.
        let (pinned, caught, released, finished) = (Barrier::new(2), Barrier::new(2), Barrier::new(2), Barrier::new(2));
        let (during, after) = std::thread::scope(|scope| {
            let old = scope.spawn(|| {
                store
                    .read(|tx| {
                        let db = tx.sql();
                        db.query_row("SELECT count(*) FROM node_versions", [], |r| r.get::<_, i64>(0))?;
                        pinned.wait();
                        caught.wait();
                        let during = lookup(db, &prompt, 1, Instant::now() + Duration::from_secs(60))?;
                        released.wait();
                        finished.wait();
                        let after = lookup(db, &prompt, 1, Instant::now() + Duration::from_secs(60))?;
                        Ok((during, after))
                    })
                    .unwrap()
            });
            pinned.wait();
            store
                .write(|tx| {
                    tx.sql().execute("INSERT INTO memory_types VALUES('vessel','entity',0,'c0')", [])?;
                    Ok(())
                })
                .unwrap();
            // The newer snapshot is interrupted part-way through the replacement.
            let mut after = 8;
            let partial = loop {
                let result = interrupted(&store, &prompt, Some(after));
                let (held, next) = served(&store);
                assert_eq!(held, typing_before, "the served index was touched");
                match result {
                    Err(_) => {
                        if let Some((Some(typing), marks)) = next {
                            if marks[0] > 0 {
                                assert!(typing > typing_before.unwrap());
                                break marks;
                            }
                        }
                    }
                    Ok(found) => panic!("rebuild finished before the interrupt ({after}): {found:?}"),
                }
                after *= 2;
                assert!(after < 1 << 24, "the interrupt never landed part-way");
            };
            assert!(partial[0] < PADDING as i64, "{partial:?}");
            // The half-built replacement is declined, never served: a decline, not a hit lacking the
            // new type's rows.
            let declined = store.read(|tx| lookup(tx.sql(), &prompt, 1, Instant::now())).unwrap();
            assert_eq!(declined, Lookup::Building);
            assert_eq!(served(&store).1.map(|(_, marks)| marks), Some(partial));
            caught.wait();
            released.wait();
            // The older snapshot has read (and caught up) by now; the replacement is exactly as left.
            let (held, next) = served(&store);
            assert_eq!((held, next.map(|next| next.1)), (typing_before, Some(partial)));
            // The newer snapshot finishes the replacement from its watermarks and swaps it in.
            let finished_rows = rows(interrupted(&store, &prompt, None).unwrap()).expect("the finished replacement is served");
            let (held, next) = served(&store);
            assert!(held > typing_before && next.is_none(), "{held:?} {next:?}");
            finished.wait();
            let (during, after) = old.join().unwrap();
            (during, (after, finished_rows))
        });
        // The older snapshot read its own typing: no vessel rows; and after the swap it reads the
        // newer index as it is (it holds every row that snapshot sees).
        assert_eq!(rows(during).map(|found| found.len()), Some(0));
        let (after_old, finished_rows) = after;
        assert_eq!(finished_rows.len(), 1, "{finished_rows:?}");
        assert_eq!(rows(after_old).as_ref(), Some(&finished_rows));
        // The finished replacement equals an index built clean at the newer cut.
        let fresh = store.read(|tx| rebuilt(tx.sql())).unwrap();
        assert_eq!(propose(&fresh, &prompt), finished_rows);
    }

    // A source's watermark moves over every rowid span it has read, even one the entity filter
    // dropped completely: an interrupted catch-up never walks a filtered-out tail twice.
    #[test]
    fn a_filtered_out_span_is_passed_once_however_often_the_read_is_interrupted() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        store
            .write(|tx| {
                let db = tx.sql();
                db.execute("INSERT INTO graph_commits VALUES('c0','c0','{}','{}','owner','Fixture','2026-01-01T00:00:00Z')", [])?;
                for i in 0..PADDING {
                    node(db, &format!("pad{i}"), "knowledge", &format!("Ordinary note {i}"))?;
                }
                Ok(())
            })
            .unwrap();
        let mut index = NameIndex::default();
        let mut after = 8;
        let passed = loop {
            let result = store
                .read(|tx| {
                    let db = tx.sql();
                    let calls = std::sync::Arc::new(AtomicUsize::new(0));
                    db.progress_handler(8, Some(move || calls.fetch_add(1, Ordering::Relaxed) >= after));
                    let result = index.catch_up(db, None);
                    db.progress_handler(0, None::<fn() -> bool>);
                    Ok(result.is_err())
                })
                .unwrap();
            if result && index.marks[0] >= BATCH {
                break index.marks[0];
            }
            assert!(result, "the read finished without an interrupt after the first span");
            after *= 2;
        };
        assert_eq!(passed % BATCH, 0, "an interrupted span moved the watermark of a source that emitted no row");
        // Resumed to the end: nothing indexed, every span passed.
        store.read(|tx| index.catch_up(tx.sql(), None)).unwrap();
        assert_eq!(index.marks[0], store.read(|tx| Ok(tx.sql().query_row("SELECT max(rowid) FROM node_versions", [], |r| r.get::<_, i64>(0))?)).unwrap());
        assert!(index.root.children.is_empty() && index.by_token.is_empty());
        // A stop between spans ends the read without an error; a later read resumes.
        let mut stopped = NameIndex::default();
        assert!(!store.read(|tx| stopped.catch_up(tx.sql(), Some(Instant::now()))).unwrap());
        assert!(store.read(|tx| stopped.catch_up(tx.sql(), None)).unwrap());
    }
}
