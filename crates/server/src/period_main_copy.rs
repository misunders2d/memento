// Date ranges answered from stored dates against the previous code, copied verbatim here, which
// read the original sources of every memory in the range on each request.
use super::*;
use crate::memory_dates::{PREPARING, step};
use memento_ann::eligibility::{ACTIVE_CANDIDATE, visible_sql};
use memento_core::Store;
use rusqlite::params;

impl Period {
    /// `in_range(id, kind, version, latest)` over current eligible memories.
    /// Work starts from current memory identities, never from raw history:
    /// `episodes.occurred_at` is stored after the potentially large `text`
    /// column, so reading it walks that row's overflow pages. `win` therefore
    /// takes only window sequence numbers from the `episodes_activity`
    /// expression index, and `touched` probes each current version's evidence
    /// through covering primary/unique-key lookups without reading episode rows.
    /// The unary `+` keeps window membership a filter on that `id` lookup:
    /// as an index constraint SQLite would seek once per window row per probe.
    /// Both are supersets (a known date equals the indexed coalesce). Only
    /// touched memories read their evidence dates for the exact latest known
    /// original source. Captured media use their newest active reference,
    /// matching recall's reported media source time.
    fn main_sql(&self) -> String {
        let activity = "julianday(coalesce(e.occurred_at,e.captured_at))";
        let mut window = Vec::new();
        let mut latest = Vec::new();
        if self.since.is_some() {
            window.push(format!("{activity}>=julianday(?1)"));
            latest.push("d.latest>=julianday(?1)");
        }
        if self.until.is_some() {
            window.push(format!("{activity}<julianday(?2)"));
            latest.push("d.latest<julianday(?2)");
        }
        let window = window.join(" AND ");
        let latest = latest.join(" AND ");
        let known = "e.occurred_at IS NOT NULL AND NOT EXISTS (SELECT 1 FROM forgotten_sources f WHERE \
            f.source=e.source AND f.event_id=e.event_id)";
        let node = format!(
            "n.state='active' AND n.version=(SELECT max(x.version) FROM node_versions x WHERE x.id=n.id) \
            AND NOT EXISTS (SELECT 1 FROM forgotten_targets f WHERE f.target=n.id) AND {} AND (?3 IS \
            NULL OR EXISTS (SELECT 1 FROM json_each(n.scope) WHERE value=?3))",
            visible_sql("n.id")
        );
        format!(
            "WITH win AS MATERIALIZED (SELECT e.seq FROM episodes e WHERE {window}),\
             touched AS MATERIALIZED (SELECT p.target,p.kind,p.version FROM (\
             SELECT id AS target,'node' AS kind,max(version) AS version FROM node_versions GROUP BY id \
             UNION ALL SELECT id,'candidate',1 FROM candidates) p \
             WHERE EXISTS (SELECT 1 FROM graph_evidence g CROSS JOIN episodes e ON e.id=g.episode_id WHERE g.target=p.target AND g.version=p.version AND +e.seq IN (SELECT seq FROM win))),\
             dated AS MATERIALIZED (SELECT t.target,t.kind,t.version,(SELECT max(julianday(e.occurred_at)) FROM graph_evidence g CROSS JOIN episodes e ON e.id=g.episode_id WHERE g.target=t.target AND g.version=t.version AND {known}) AS latest FROM touched t),\
             media AS MATERIALIZED (SELECT cm.node_id FROM captured_media cm WHERE cm.node_id IS NOT NULL AND EXISTS (SELECT 1 FROM captured_media_refs r CROSS JOIN episodes e ON e.id=r.episode_id WHERE r.sha256=cm.sha256 AND +e.seq IN (SELECT seq FROM win)) GROUP BY cm.node_id),\
             media_dated AS MATERIALIZED (SELECT m.node_id AS target,(SELECT max(julianday(e.occurred_at)) FROM captured_media cm JOIN captured_media_refs r ON r.sha256=cm.sha256 JOIN episodes e ON e.id=r.episode_id WHERE cm.node_id=m.node_id AND {known}) AS latest FROM media m),\
             in_range AS (\
             SELECT n.id,'node' AS kind,n.version,d.latest FROM dated d CROSS JOIN node_versions n ON n.id=d.target AND n.version=d.version WHERE d.kind='node' AND NOT EXISTS (SELECT 1 FROM captured_media cm WHERE cm.node_id=n.id) AND {latest} AND {node} \
             UNION ALL SELECT n.id,'node',n.version,d.latest FROM media_dated d CROSS JOIN node_versions n ON n.id=d.target WHERE {latest} AND {node} \
             UNION ALL SELECT c.id,'candidate',1,d.latest FROM dated d CROSS JOIN candidates c ON c.id=d.target WHERE d.kind='candidate' AND {latest} AND {ACTIVE_CANDIDATE} AND (?3 IS NULL OR EXISTS (SELECT 1 FROM json_each(c.scope) WHERE value=?3)))"
        )
    }
    fn main_rows(&self, tx: &ReadTxn<'_>, select: &str, scope: Option<&str>) -> Result<Vec<Value>> {
        let (since, until) = self.sql_bounds();
        records::rows(
            tx.sql(),
            &format!("{} {select}", self.main_sql()),
            params![since, until, scope],
        )
    }
}
fn main_eligible(tx: &ReadTxn<'_>, period: &Period, scope: Option<&str>) -> Result<(String, Vec<u64>)> {
    let mut ids = HashSet::new();
    let mut points = Vec::new();
    let mut checked = HashMap::new();
    // Only rows near a widened bound need exact source hydration. Keep those
    // false positives out of both ANN and lexical admission before their limits,
    // rather than discarding them after they have crowded out valid matches.
    let boundary = "((?1 IS NOT NULL AND r.latest<=julianday(?1,'+0.003 seconds')) OR (?2 IS NOT NULL AND \
        r.latest>=julianday(?2,'-0.003 seconds')))";
    for row in period.main_rows(tx, &format!("SELECT r.id,r.kind,r.version,i.seq,{boundary} AS boundary FROM in_range r LEFT JOIN vector_items i ON i.target=r.id AND i.kind=r.kind \
         UNION ALL SELECT r.id,r.kind,r.version,i.seq,{boundary} AS boundary FROM in_range r JOIN segments s ON s.node_id=r.id JOIN vector_items i ON i.target=s.id AND i.kind='segment'"), scope)? {
        let id = row["id"].as_str().unwrap_or("");
        if row["boundary"].as_i64() == Some(1) {
            if !checked.contains_key(id) {
                let record = if row["kind"] == "candidate" {
                    records::candidate(tx.sql(), id)?
                } else {
                    records::node(tx.sql(), id, row["version"].as_i64().unwrap_or(0))?
                };
                let mut within = false;
                if let Some(mut record) = record {
                    if records::media_sources(tx.sql(), &mut record)? {
                        retrieval::finish(tx.sql(), &mut record, Utc::now())?;
                        within = period.contains(&record["source_occurred_at"]);
                    }
                }
                checked.insert(id.to_owned(), within);
            }
            if !checked[id] {
                continue;
            }
        }
        if let Some(seq) = row["seq"].as_u64() {
            points.push(seq);
        }
        ids.insert(id.to_owned());
    }
    points.sort_unstable();
    points.dedup();
    let ids_json = serde_json::to_string(&ids)?;
    Ok((ids_json, points))
}
/// Period-only recall: newest in-period stored memories first, no query vector.
fn main_list(
    tx: &ReadTxn<'_>,
    request: &RecallRequest,
    period: &Period,
    at: DateTime<Utc>,
) -> Result<Vec<Value>> {
    let db = tx.sql();
    let scope = request.scope.as_deref();
    let mut output = Vec::new();
    for item in period.main_rows(
        tx,
        "SELECT id,kind,version FROM in_range ORDER BY latest DESC,id",
        scope,
    )? {
        if output.len() == request.limit {
            break;
        }
        let id = item["id"].as_str().unwrap_or("");
        let row = if item["kind"] == "candidate" {
            records::candidate(db, id)?
        } else {
            records::node(db, id, item["version"].as_i64().unwrap_or(0))?
        };
        let Some(mut row) = row else { continue };
        if !records::media_sources(db, &mut row)? {
            continue;
        }
        retrieval::finish(db, &mut row, at)?;
        if !period.contains(&row["source_occurred_at"]) {
            continue;
        }
        if request.effort != "cheap" && row["tier"] == "durable" {
            row["related"] = json!(records::related(
                db,
                id,
                if request.effort == "deep" { 2 } else { 1 },
                scope
            )?);
        }
        let fields = row.as_object_mut().unwrap();
        fields.remove("_full_text");
        records::merge(&mut row, json!({"match":"period","score":0.0}));
        output.push(row);
    }
    Ok(output)
}

fn roll(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}
fn pick<'a, T>(state: &mut u64, items: &'a [T]) -> &'a T {
    &items[roll(state) as usize % items.len()]
}
/// `MD_SEED=<n>` runs the same checks on other stores.
fn seeded(seed: u64) -> u64 {
    let other = std::env::var("MD_SEED").ok().and_then(|n| n.parse::<u64>().ok()).unwrap_or(0);
    seed ^ other.wrapping_mul(0xbf58_476d_1ce4_e5b9)
}
// Around a few window bounds, in the spellings sources use; equal instants tie.
const DATES: [Option<&str>; 14] = [
    None,
    None,
    Some("2026-10-15T23:59:59.999999Z"),
    Some("2026-10-16T02:00:00+02:00"),
    Some("2026-10-16T00:00:00Z"),
    Some("2026-10-16T00:00:00.001Z"),
    Some("2026-10-16T00:00:00.004+00:00"),
    Some("2026-10-20T10:00:00+02:00"),
    Some("2026-10-20T08:00:00Z"),
    Some("2026-10-29T23:59:59.999999Z"),
    Some("2026-10-30T00:00:00Z"),
    Some("2026-10-30T00:00:00.002Z"),
    Some("2025-01-05T12:00:00Z"),
    Some("2026-11-02T00:00:00-05:00"),
];
const SCOPES: [&str; 6] = ["[\"personal\"]", "[\"professional\"]", "[\"professional\"]", "[\"personal\",\"professional\"]", "[]", "[\"professional\",\"personal\"]"];
/// Everything a random write may pick from.
#[derive(Default)]
struct World {
    next: usize,
    episodes: Vec<String>,
    nodes: Vec<String>,
    candidates: Vec<String>,
    files: Vec<String>,
}
impl World {
    fn id(&mut self, prefix: &str) -> String {
        self.next += 1;
        format!("{prefix}{:04}", self.next)
    }
    fn begin(store: &Store) -> Self {
        store
            .write(|tx| {
                tx.sql().execute(
                    "INSERT INTO graph_commits VALUES('c0','c0','{}','{}','owner','Synthetic dates','2026-01-01T00:00:00Z')",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        let mut world = Self::default();
        world.write(store, &mut 77, 12, Some(0));
        world
    }
    fn evidence(&mut self, db: &Connection, state: &mut u64, target: &str, version: i64, sources: u64) -> Result<()> {
        for _ in 0..sources {
            self.next += 1;
            db.execute(
                "INSERT INTO graph_evidence VALUES(?1,?2,?3,?4,?4+5,'Exact')",
                params![target, version, pick(state, &self.episodes), self.next as i64],
            )?;
        }
        Ok(())
    }
    fn vector(db: &Connection, target: &str, kind: &str, version: i64) -> Result<()> {
        db.execute("INSERT OR IGNORE INTO vector_items(target,kind,version) VALUES(?1,?2,?3)", params![target, kind, version])?;
        Ok(())
    }
    fn node(&mut self, db: &Connection, state: &mut u64, kind: &str) -> Result<String> {
        let id = self.id("n");
        db.execute(
            "INSERT INTO node_versions(id,version,commit_id,type,text,state,pinned,scope) VALUES(?1,1,'c0',?2,?3,'active',0,?4)",
            params![id, kind, format!("Synthetic memory {id}"), pick(state, &SCOPES)],
        )?;
        let sources = roll(state) % 4;
        self.evidence(db, state, &id, 1, sources)?;
        if roll(state) % 3 != 0 {
            Self::vector(db, &id, "node", 1)?;
        }
        self.nodes.push(id.clone());
        Ok(id)
    }
    /// The memory of one reading of a file, as `media::stage::finish` commits it.
    fn read_file(&mut self, db: &Connection, state: &mut u64, sha: &str) -> Result<()> {
        let id = self.node(db, state, "media")?;
        db.execute("INSERT INTO media_files VALUES(?1,?2,'synthetic.bin','image','c0')", params![id, sha])?;
        for part in 0..roll(state) % 3 {
            let part = format!("{id}-{part}");
            db.execute("INSERT INTO segments(id,node_id,modality,text,artifact_sha256) VALUES(?1,?2,'text','words',?3)", params![part, id, sha])?;
            if roll(state) % 3 != 0 {
                Self::vector(db, &part, "segment", 1)?;
            }
        }
        db.execute("UPDATE captured_media SET node_id=?1,state='indexed' WHERE sha256=?2", params![id, sha])?;
        Ok(())
    }
    /// One random change of each kind the service makes, `count` times in one commit.
    fn write(&mut self, store: &Store, state: &mut u64, count: usize, only: Option<u64>) {
        store
            .write(|tx| {
                let db = tx.sql();
                for _ in 0..count {
                    self.change(db, state, only)?;
                }
                Ok(())
            })
            .unwrap();
    }
    fn change(&mut self, db: &Connection, state: &mut u64, only: Option<u64>) -> Result<()> {
        let current = |id: &str| -> Result<(i64, String, String)> {
            Ok(db.query_row(
                "SELECT version,state,scope FROM node_versions WHERE id=?1 ORDER BY version DESC LIMIT 1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?)
        };
        // Files and forgetting are rare in life; here every rule about them must come up.
        const CHANGES: [u64; 28] = [0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 14, 15, 15, 16, 16, 17, 17, 17, 18, 18, 19, 19];
        match only.unwrap_or_else(|| *pick(state, &CHANGES)) {
            0 | 1 => {
                let id = self.id("e");
                db.execute(
                    "INSERT INTO episodes(id,source,event_id,conversation_id,kind,text,occurred_at,metadata,captured_at) \
                     VALUES(?1,'synthetic:dates',?1,'dates','user','Synthetic source',?2,'{}','2026-12-01T00:00:00Z')",
                    params![id, pick(state, &DATES)],
                )?;
                // Raw passages take search numbers too, and lose them again.
                if roll(state) % 2 == 0 {
                    Self::vector(db, &format!("{id}-passage"), "episode", 1)?;
                }
                self.episodes.push(id);
            }
            2..=5 => {
                let kind = *pick(state, &["knowledge", "decision", "person", "media"]);
                self.node(db, state, kind)?;
            }
            // A new version: revised (its vector may move along), retired, back again.
            6..=8 if !self.nodes.is_empty() => {
                let id = pick(state, &self.nodes).clone();
                let (version, _, scope) = current(&id)?;
                let scope = if roll(state) % 3 == 0 { *pick(state, &SCOPES) } else { scope.as_str() };
                db.execute(
                    "INSERT INTO node_versions(id,version,commit_id,type,text,state,pinned,scope) SELECT id,version+1,'c0',type,text,?2,0,?3 \
                     FROM node_versions WHERE id=?1 AND version=?4",
                    params![id, pick(state, &["active", "active", "active", "retired", "superseded"]), scope, version],
                )?;
                let sources = roll(state) % 3;
                self.evidence(db, state, &id, version + 1, sources)?;
                match roll(state) % 3 {
                    0 => Self::vector(db, &id, "node", version + 1)?,
                    1 => {
                        db.execute(
                            "UPDATE vector_items SET version=?2 WHERE seq=(SELECT max(seq) FROM vector_items WHERE target=?1 AND kind='node') \
                             AND NOT EXISTS(SELECT 1 FROM vector_items WHERE target=?1 AND kind='node' AND version=?2)",
                            params![id, version + 1],
                        )?;
                    }
                    _ => {}
                }
            }
            9 if !self.nodes.is_empty() => {
                let id = pick(state, &self.nodes).clone();
                let version = current(&id)?.0;
                self.evidence(db, state, &id, version, 1)?;
            }
            10 | 11 => {
                let (id, run) = (self.id("k"), self.id("r"));
                db.execute(
                    "INSERT INTO extraction_runs VALUES(?1,'c0',?2,'test','test','[]','{}','2026-10-30T00:00:00Z')",
                    params![run, pick(state, &self.episodes)],
                )?;
                db.execute(
                    "INSERT INTO candidates VALUES(?1,?2,'memory','knowledge',?3,'Exact',NULL,NULL,1,NULL,NULL,?4)",
                    params![id, run, format!("Synthetic proposal {id}"), pick(state, &SCOPES)],
                )?;
                let sources = 1 + roll(state) % 2;
                self.evidence(db, state, &id, 1, sources)?;
                if roll(state) % 3 != 0 {
                    Self::vector(db, &id, "candidate", 1)?;
                }
                self.candidates.push(id);
            }
            12 | 13 if !self.candidates.is_empty() => {
                let (id, decision) = (self.id("d"), *pick(state, &["promote", "reject", "defer", "review"]));
                db.execute(
                    "INSERT INTO candidate_decisions VALUES(?1,?2,'c0',?3,NULL,NULL)",
                    params![id, pick(state, &self.candidates), decision],
                )?;
            }
            14 if roll(state) % 2 == 0 => {
                let target = self.id("f");
                db.execute(
                    "INSERT INTO forgotten_sources SELECT source,event_id,?2,'c0' FROM episodes WHERE id=?1",
                    params![pick(state, &self.episodes), target],
                )?;
            }
            15 if roll(state) % 2 == 0 => {
                let id = if roll(state) % 2 == 0 && !self.nodes.is_empty() { pick(state, &self.nodes) } else if self.candidates.is_empty() { return Ok(()) } else { pick(state, &self.candidates) }.clone();
                db.execute("INSERT INTO forgotten_targets SELECT ?1,'c0','node' WHERE NOT EXISTS(SELECT 1 FROM forgotten_targets WHERE target=?1)", [&id])?;
                if roll(state) % 2 == 0 && self.nodes.contains(&id) {
                    db.execute(
                        "INSERT INTO node_versions(id,version,commit_id,type,text,state,pinned,scope) SELECT id,version+1,'c0',type,text,'forgotten',0,scope \
                         FROM node_versions WHERE id=?1 ORDER BY version DESC LIMIT 1",
                        [&id],
                    )?;
                }
            }
            // A captured file: first its references, later its memory; a new reader reads it again.
            16 => {
                let sha = self.id("s");
                db.execute("INSERT INTO captured_media VALUES(?1,'image','synthetic.png','waiting',NULL,NULL,NULL)", [&sha])?;
                self.files.push(sha.clone());
                for _ in 0..1 + roll(state) % 2 {
                    db.execute("INSERT OR IGNORE INTO captured_media_refs VALUES(?1,?2,0,5,'Exact')", params![sha, pick(state, &self.episodes)])?;
                }
            }
            17 if !self.files.is_empty() => {
                let sha = pick(state, &self.files).clone();
                self.read_file(db, state, &sha)?;
            }
            18 if !self.files.is_empty() => {
                db.execute(
                    "INSERT OR IGNORE INTO captured_media_refs VALUES(?1,?2,0,5,'Exact')",
                    params![pick(state, &self.files), pick(state, &self.episodes)],
                )?;
            }
            // Late vectors, and raw passages' vectors removed from the top of the numbers.
            _ => {
                if let Some(id) = (!self.nodes.is_empty()).then(|| pick(state, &self.nodes)) {
                    Self::vector(db, id, "node", current(id)?.0)?;
                }
                if let Some(id) = (!self.candidates.is_empty()).then(|| pick(state, &self.candidates)) {
                    Self::vector(db, id, "candidate", 1)?;
                }
                db.execute(
                    "INSERT OR IGNORE INTO vector_items(target,kind,version) SELECT id,'segment',1 FROM segments s WHERE NOT EXISTS\
                     (SELECT 1 FROM vector_items WHERE target=s.id) LIMIT 1",
                    [],
                )?;
                db.execute("DELETE FROM vector_items WHERE kind='episode' AND seq>(SELECT max(seq)-3 FROM vector_items)", [])?;
            }
        }
        Ok(())
    }
}
fn request(state: &mut u64) -> RecallRequest {
    loop {
        let bounds = [None, Some("2026-10-16T00:00:00Z"), Some("2026-10-30T00:00:00Z"), Some("2026-10-20T08:00:00Z"), Some("2026-01-01T00:00:00Z"), Some("2027-01-01T00:00:00Z")];
        let request = RecallRequest {
            limit: *pick(state, &[1, 2, 5, 100]),
            effort: (*pick(state, &["cheap", "normal", "deep"])).into(),
            scope: pick(state, &[None, None, Some("personal"), Some("professional")]).map(str::to_owned),
            memory_since: pick(state, &bounds).map(str::to_owned),
            memory_until: pick(state, &bounds).map(str::to_owned),
            ..Default::default()
        };
        if matches!(Period::of(&request), Ok(Some(_))) {
            return request;
        }
    }
}
/// Both ways on one snapshot; returns how many memories the range holds.
fn compare(store: &Store, state: &mut u64, label: &str) -> usize {
    let request = request(state);
    let period = Period::of(&request).unwrap().unwrap();
    let label = format!("{label}: {:?} {:?} {:?} {} {}", request.memory_since, request.memory_until, request.scope, request.effort, request.limit);
    let at = Utc::now();
    store
        .read(|tx| {
            let scope = request.scope.as_deref();
            let sorted = |ids: &str| -> std::collections::BTreeSet<String> { serde_json::from_str(ids).unwrap() };
            let (ids, points) = main_eligible(tx, &period, scope)?;
            let now = eligible(tx, &period, scope)?;
            assert_eq!(sorted(&now.ids_json), sorted(&ids), "{label}");
            let mut found = now.points.concat();
            found.sort_unstable();
            assert_eq!(found, points, "{label}");
            for (kind, points) in ["node", "candidate", "segment"].into_iter().zip(&now.points) {
                for point in points {
                    let stored: String = tx.sql().query_row("SELECT kind FROM vector_items WHERE seq=?1", [*point as i64], |r| r.get(0))?;
                    assert_eq!(stored, kind, "{label}");
                }
            }
            assert_eq!(list(tx, &request, &period, at)?, main_list(tx, &request, &period, at)?, "{label}");
            Ok(sorted(&ids).len())
        })
        .unwrap()
}
/// The stored rows are what a clean walk of this database would store.
fn assert_clean(store: &Store) {
    let rows = |store: &Store| -> Vec<(String, i64, i64, f64, i64)> {
        store
            .read(|tx| {
                let mut all = tx.sql().prepare("SELECT id,kind,point,latest,scopes FROM memory_dates_v1 ORDER BY id,kind,point")?;
                let rows = all.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?;
                Ok(rows.collect::<rusqlite::Result<_>>()?)
            })
            .unwrap()
    };
    while step(store, 50).unwrap() {}
    let followed = rows(store);
    store
        .write(|tx| {
            tx.sql().execute_batch("DELETE FROM memory_dates_v1; UPDATE memory_dates_marks_v1 SET mark=0 WHERE feed IN ('nodes','candidates')")?;
            Ok(())
        })
        .unwrap();
    while step(store, 50).unwrap() {}
    assert_eq!(rows(store), followed);
}

#[test]
fn stored_dates_answer_every_range_as_the_original_sources_do() {
    let mut state = seeded(0x51ab_90d3_77e1_0c45);
    let (mut held, mut compared) = (0, 0);
    for round in 0..6 {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        let mut world = World::begin(&store);
        for turn in 0..60 {
            let count = 1 + roll(&mut state) as usize % 8;
            world.write(&store, &mut state, count, None);
            // The background thread gets any number of rows further, in batches of any size.
            for _ in 0..roll(&mut state) % 3 {
                let batch = 1 + (roll(&mut state) % 9) as i64;
                step(&store, batch).unwrap();
            }
            for _ in 0..3 {
                held += compare(&store, &mut state, &format!("round {round} turn {turn}"));
                compared += 1;
            }
        }
        assert_clean(&store);
    }
    println!("{compared} ranges compared, {held} memories in them");
    assert!(held > compared * 5);
}

#[test]
fn stored_dates_stay_exact_while_writes_and_the_background_thread_overlap() {
    let mut state = seeded(0x1c77_30f5_62bb_9e01);
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data")).unwrap();
    let mut world = World::begin(&store);
    let stop = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|threads| {
        let follower = threads.spawn(|| {
            let mut batches = 0;
            while !stop.load(std::sync::atomic::Ordering::Acquire) {
                step(&store, 1 + batches % 5).unwrap();
                batches += 1;
            }
            batches
        });
        for turn in 0..250 {
            world.write(&store, &mut state, 2, None);
            if turn % 5 == 0 {
                compare(&store, &mut state, &format!("turn {turn}"));
            }
        }
        stop.store(true, std::sync::atomic::Ordering::Release);
        assert!(follower.join().unwrap() > 20);
    });
    for turn in 0..20 {
        compare(&store, &mut state, &format!("after {turn}"));
    }
    assert_clean(&store);
}

#[test]
fn a_range_is_refused_with_a_reason_until_existing_memories_are_dated() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data")).unwrap();
    let mut world = World::begin(&store);
    let mut state = 5;
    world.write(&store, &mut state, 2_400, Some(2));
    let all = RecallRequest { limit: 100, memory_since: Some("2000-01-01T00:00:00Z".into()), ..Default::default() };
    let period = Period::of(&all).unwrap().unwrap();
    let read = || store.read(|tx| eligible(tx, &period, None));
    assert_eq!(read().err().unwrap().to_string(), Error::Unavailable(PREPARING).to_string());
    assert!(store.read(|tx| list(tx, &all, &period, Utc::now())).is_err());
    while step(&store, 500).unwrap() {}
    let expected = store.read(|tx| main_eligible(tx, &period, None)).unwrap().1;
    let mut points = read().unwrap().points.concat();
    points.sort_unstable();
    assert_eq!(points, expected);
    assert!(points.len() > 900, "{}", points.len());
}
