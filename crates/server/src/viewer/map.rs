//! One zoomable map of every visible memory. Each memory has exactly one place in a tree of
//! small groups, and each link is counted once, in the lowest group that holds both ends.
//! The cached projection keeps ids, dates and links but no memory text: labels are read
//! live through the visibility filter, so forgotten or out-of-scope text is never served.
use super::{CURRENT_EDGE, CURRENT_NODE, IN_SCOPE, scope};
use memento_ann::eligibility::{HIDDEN_MEDIA_SQL, visible_sql};
use memento_core::{Error, Result, raw::sha256};
use memento_domain::{ENTITIES, TYPES};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// Most children any group has, topic lists included.
pub const CHILDREN: usize = 48;
/// Entities with this many distinct visible neighbors become named topics. Navigation only.
const TOPIC_NEIGHBORS: usize = 8;
/// Topics shown by name before the rest fall into alphabetical ranges.
const NAMED_TOPICS: usize = 24;
/// Lines sent per group inside it, and again leaving it; the client reports the rest.
const LINES: usize = 160;
const GROUPS_PER_REQUEST: usize = 12;
/// Changes read against an old projection before rebuilding is the cheaper answer.
const DELTA: usize = 5_000;
const STALE: Error = Error::Conflict("The map changed. Reload it.");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MapQuery {
    pub scope: Option<String>,
    /// Projection the caller is exploring. Absent: the newest one.
    pub rev: Option<String>,
    /// Comma-separated group keys; the root when absent.
    pub group: Option<String>,
    /// Memory whose enclosing groups to return, outermost first.
    pub at: Option<String>,
}

#[derive(Clone, Copy)]
enum Child {
    Group(u32),
    Leaf(u32),
}
enum Label {
    Root,
    Kind(usize),
    /// Memories of a type that have no topic of their own.
    Other(usize),
    Topic(u32),
    Names(u32, u32),
    Dates(String, String),
}
struct Group {
    parent: u32,
    label: Label,
    children: Vec<Child>,
    /// Leaf positions covered by this group.
    lo: u32,
    hi: u32,
}
/// Memories are addressed by position in the tree's leaf order.
struct Leaf {
    id: Box<str>,
    kind: u8,
    parent: u32,
}
pub struct Projection {
    rev: String,
    scope: Option<String>,
    groups: Vec<Group>,
    leaves: Vec<Leaf>,
    by_id: HashMap<Box<str>, u32>,
    /// Neighbors of position `p`: `links[offsets[p]..offsets[p + 1]]`; each link appears at both ends.
    offsets: Vec<u32>,
    links: Vec<u32>,
    self_links: HashMap<u32, u32>,
    total_links: usize,
    seen: Seen,
    /// Newest store state this projection was checked against, and whether memories were added since.
    checked: Mutex<(String, bool)>,
}
struct Seen {
    nodes: i64,
    edges: i64,
    forgotten: (i64, i64),
    hidden: String,
}

fn max_rowid(db: &Connection, table: &str) -> Result<i64> {
    Ok(db.query_row(&format!("SELECT coalesce(max(rowid),0) FROM {table}"), [], |r| r.get(0))?)
}
/// Changes whenever a visible memory or link can change. Every graph write, forget and media
/// binding records a commit with a random id; capture alone adds media references without one.
fn store_state(db: &Connection) -> Result<String> {
    let last = |sql: &str| -> Result<String> {
        Ok(db.query_row(sql, [], |r| r.get(0)).optional()?.unwrap_or_default())
    };
    Ok(last("SELECT rowid||':'||id FROM graph_commits ORDER BY rowid DESC LIMIT 1")? + "/"
        + &last("SELECT rowid||':'||sha256||':'||episode_id FROM captured_media_refs ORDER BY rowid DESC LIMIT 1")?)
}
impl Seen {
    fn read(db: &Connection) -> Result<Self> {
        let mut hidden = db.prepare_cached(&format!("SELECT id FROM ({HIDDEN_MEDIA_SQL}) ORDER BY id"))?;
        let hidden = hidden.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(Self {
            nodes: max_rowid(db, "node_versions")?,
            edges: max_rowid(db, "edge_versions")?,
            forgotten: (max_rowid(db, "forgotten_targets")?, max_rowid(db, "forgotten_sources")?),
            hidden: sha256(hidden.join("\n").as_bytes()),
        })
    }
}

/// `items` when they fit in `cap`, otherwise evenly sized consecutive ranges of them.
fn ranges(
    groups: &mut Vec<Group>,
    items: &[Child],
    cap: usize,
    label: &dyn Fn(&[Child]) -> Label,
) -> Vec<Child> {
    if items.len() <= cap {
        return items.to_vec();
    }
    let parts = items.len().div_ceil(32).clamp(2, cap);
    (0..parts)
        .map(|k| {
            let part = &items[k * items.len() / parts..(k + 1) * items.len() / parts];
            let id = open(groups, label(part));
            groups[id as usize].children = ranges(groups, part, CHILDREN, label);
            Child::Group(id)
        })
        .collect()
}
/// A new group; `place` fills in its parent and span once the tree is final.
fn open(groups: &mut Vec<Group>, label: Label) -> u32 {
    groups.push(Group { parent: 0, label, children: Vec::new(), lo: 0, hi: 0 });
    groups.len() as u32 - 1
}

struct Row {
    id: String,
    kind: u8,
    at: String,
    name: String,
}
fn kind_index(kind: &str) -> u8 {
    TYPES.iter().position(|t| *t == kind).unwrap_or(TYPES.len()) as u8
}
fn is_entity(kind: u8) -> bool {
    TYPES.get(kind as usize).is_some_and(|t| ENTITIES.contains(t))
}

impl Projection {
    fn build(db: &Connection, inside: Option<&str>, state: String) -> Result<Self> {
        let seen = Seen::read(db)?;
        let mut rows = Vec::new();
        let mut found = db.prepare(&format!(
            "SELECT n.id,n.type,c.recorded_at,substr(n.text,1,80) FROM node_versions n NOT INDEXED \
             CROSS JOIN graph_commits c INDEXED BY graph_commits_viewer_recorded_v1 ON c.id=n.commit_id \
             WHERE {CURRENT_NODE} AND {IN_SCOPE} AND n.id NOT IN ({HIDDEN_MEDIA_SQL})"
        ))?;
        let mut found = found.query([inside])?;
        while let Some(r) = found.next()? {
            let kind = kind_index(r.get_ref(1)?.as_str().unwrap_or_default());
            let name = if is_entity(kind) { r.get::<_, String>(3)?.trim().to_lowercase() } else { String::new() };
            rows.push(Row { id: r.get(0)?, kind, at: r.get(2)?, name });
        }
        rows.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        let index = rows.iter().enumerate().map(|(i, r)| (r.id.as_str(), i as u32)).collect::<HashMap<_, _>>();
        let mut edges = Vec::new();
        let mut self_edges = Vec::new();
        let mut found = db.prepare(&format!("SELECT e.src,e.dst FROM edge_versions e WHERE {CURRENT_EDGE}"))?;
        let mut found = found.query([])?;
        while let Some(r) = found.next()? {
            let end = |k| r.get_ref(k).ok().and_then(|v| v.as_str().ok()).and_then(|id| index.get(id).copied());
            match (end(0), end(1)) {
                (Some(a), Some(b)) if a == b => self_edges.push(a),
                (Some(a), Some(b)) => edges.push((a, b)),
                _ => (),
            }
        }
        let (offsets, links) = adjacency(rows.len(), &edges);
        let around = |i: u32| &links[offsets[i as usize] as usize..offsets[i as usize + 1] as usize];
        let distinct = (0..rows.len() as u32)
            .map(|i| {
                let mut near = around(i).to_vec();
                near.sort_unstable();
                near.dedup();
                near.len()
            })
            .collect::<Vec<_>>();
        let topic = |i: u32| is_entity(rows[i as usize].kind) && distinct[i as usize] >= TOPIC_NEIGHBORS;
        // `rows` is sorted by id, so comparing row numbers breaks ties by id.
        let home = |i: u32| {
            if topic(i) { None } else { around(i).iter().copied().filter(|n| topic(*n)).min_by_key(|n| (distinct[*n as usize], *n)) }
        };
        let mut members = HashMap::<u32, Vec<u32>>::new();
        let mut loose = vec![Vec::new(); TYPES.len() + 1];
        let mut topics = vec![Vec::new(); TYPES.len() + 1];
        for i in 0..rows.len() as u32 {
            match home(i) {
                Some(topic) => members.entry(topic).or_default().push(i),
                None if topic(i) => topics[rows[i as usize].kind as usize].push(i),
                None => loose[rows[i as usize].kind as usize].push(i),
            }
        }
        let any_topic = topics.iter().any(|t| !t.is_empty());

        // The tree uses row numbers as leaves until positions are assigned below.
        let mut groups = Vec::new();
        let root = open(&mut groups, Label::Root);
        let name_of = |groups: &[Group], child: &Child| match child {
            Child::Leaf(i) => *i,
            Child::Group(g) => match groups[*g as usize].label {
                Label::Topic(i) | Label::Names(i, _) => i,
                _ => 0,
            },
        };
        let sorted = |groups: &mut Vec<Group>, mut items: Vec<u32>, kind: usize, cap: usize| {
            let entity = is_entity(kind as u8);
            items.sort_unstable_by(|a, b| {
                let key = |i: &u32| if entity { &rows[*i as usize].name } else { &rows[*i as usize].at };
                key(a).cmp(key(b)).then(a.cmp(b))
            });
            let items = items.into_iter().map(Child::Leaf).collect::<Vec<_>>();
            ranges(groups, &items, cap, &|part| {
                let (Child::Leaf(a), Child::Leaf(b)) = (part[0], part[part.len() - 1]) else { unreachable!() };
                let day = |i: u32| rows[i as usize].at.get(..10).unwrap_or_default().to_owned();
                if entity { Label::Names(a, b) } else { Label::Dates(day(a), day(b)) }
            })
        };
        // People, projects and other named things first, then memories without a topic.
        let mut kinds = (0..=TYPES.len()).collect::<Vec<_>>();
        kinds.sort_by_key(|k| !is_entity(*k as u8));
        for kind in kinds {
            let mut shown = std::mem::take(&mut topics[kind]);
            let rest = std::mem::take(&mut loose[kind]);
            if shown.is_empty() && rest.is_empty() {
                continue;
            }
            if shown.is_empty() {
                let id = open(&mut groups, if any_topic && kind_name(kind) != "media" { Label::Other(kind) } else { Label::Kind(kind) });
                groups[id as usize].children = sorted(&mut groups, rest, kind, CHILDREN);
                groups[root as usize].children.push(Child::Group(id));
                continue;
            }
            let area = open(&mut groups, Label::Kind(kind));
            shown.sort_unstable_by(|a, b| distinct[*b as usize].cmp(&distinct[*a as usize]).then(a.cmp(b)));
            let mut items = shown
                .into_iter()
                .map(|anchor| {
                    let Some(own) = members.remove(&anchor) else { return Child::Leaf(anchor) };
                    let id = open(&mut groups, Label::Topic(anchor));
                    let mut children = vec![Child::Leaf(anchor)];
                    if own.len() < CHILDREN {
                        children.extend(own.into_iter().map(Child::Leaf));
                    } else {
                        let mut by_kind = vec![Vec::new(); TYPES.len() + 1];
                        for i in own {
                            by_kind[rows[i as usize].kind as usize].push(i);
                        }
                        for (kind, items) in by_kind.into_iter().enumerate() {
                            if items.len() < 2 {
                                children.extend(items.into_iter().map(Child::Leaf));
                                continue;
                            }
                            let part = open(&mut groups, Label::Kind(kind));
                            groups[part as usize].children = sorted(&mut groups, items, kind, CHILDREN);
                            children.push(Child::Group(part));
                        }
                    }
                    groups[id as usize].children = children;
                    Child::Group(id)
                })
                .collect::<Vec<_>>();
            let spare = usize::from(!rest.is_empty());
            if items.len() + spare > CHILDREN {
                // The best connected topics keep their names; the rest are found alphabetically.
                let mut tail = items.split_off(NAMED_TOPICS);
                tail.sort_by(|a, b| {
                    let (a, b) = (name_of(&groups, a), name_of(&groups, b));
                    rows[a as usize].name.cmp(&rows[b as usize].name).then(a.cmp(&b))
                });
                let names = tail.iter().map(|c| (key(c), name_of(&groups, c))).collect::<HashMap<_, _>>();
                items.extend(ranges(&mut groups, &tail, CHILDREN - NAMED_TOPICS - spare, &|part| {
                    Label::Names(names[&key(&part[0])], names[&key(&part[part.len() - 1])])
                }));
            }
            if spare > 0 {
                let id = open(&mut groups, Label::Other(kind));
                groups[id as usize].children = sorted(&mut groups, rest, kind, CHILDREN);
                items.push(Child::Group(id));
            }
            groups[area as usize].children = items;
            groups[root as usize].children.push(Child::Group(area));
        }

        // Number leaves in tree order: every group then covers one run of positions.
        let mut order = Vec::with_capacity(rows.len());
        let mut parents = Vec::with_capacity(rows.len());
        place(&mut groups, root, 0, &mut order, &mut parents);
        let mut position = vec![0u32; rows.len()];
        for (at, row) in order.iter().enumerate() {
            position[*row as usize] = at as u32;
        }
        for group in &mut groups {
            for child in &mut group.children {
                if let Child::Leaf(row) = child {
                    *row = position[*row as usize];
                }
            }
            match &mut group.label {
                Label::Topic(a) => *a = position[*a as usize],
                Label::Names(a, b) => (*a, *b) = (position[*a as usize], position[*b as usize]),
                _ => (),
            }
        }
        for (a, b) in &mut edges {
            (*a, *b) = (position[*a as usize], position[*b as usize]);
        }
        let mut self_links = HashMap::new();
        for a in &self_edges {
            *self_links.entry(position[*a as usize]).or_insert(0) += 1;
        }
        let total_links = edges.len() + self_edges.len();
        let (offsets, links) = adjacency(rows.len(), &edges);
        let leaves = order
            .iter()
            .zip(parents)
            .map(|(row, parent)| {
                let row = &rows[*row as usize];
                Leaf { id: row.id.as_str().into(), kind: row.kind, parent }
            })
            .collect::<Vec<Leaf>>();
        Ok(Self {
            rev: sha256(format!("map-v1/{inside:?}/{state}").as_bytes())[..20].to_owned(),
            scope: inside.map(str::to_owned),
            by_id: leaves.iter().enumerate().map(|(i, l)| (l.id.clone(), i as u32)).collect(),
            groups,
            leaves,
            offsets,
            links,
            self_links,
            total_links,
            seen,
            checked: Mutex::new((state, false)),
        })
    }
    /// Whether everything this projection shows is still current. Additions and edited texts keep
    /// it usable and are reported; a retired, rescoped, retyped, forgotten or hidden item ends it.
    fn usable(&self, db: &Connection, state: &str) -> Result<Option<bool>> {
        let mut checked = self.checked.lock().map_err(|_| Error::Unavailable("Map cache is unavailable"))?;
        if checked.0 == state {
            return Ok(Some(checked.1));
        }
        let now = Seen::read(db)?;
        if now.forgotten != self.seen.forgotten || now.hidden != self.seen.hidden {
            return Ok(None);
        }
        if now.nodes < self.seen.nodes || now.edges < self.seen.edges
            || (now.nodes - self.seen.nodes + now.edges - self.seen.edges) as usize > DELTA
        {
            return Ok(None);
        }
        let mut added = false;
        let mut changed = db.prepare_cached(&format!(
            "SELECT n.id,n.type,n.state='active' AND {IN_SCOPE} FROM node_versions n WHERE n.rowid>?2"
        ))?;
        let mut changed = changed.query(params![self.scope, self.seen.nodes])?;
        while let Some(r) = changed.next()? {
            let active = r.get::<_, bool>(2)?;
            match self.by_id.get(r.get_ref(0)?.as_str().unwrap_or_default()) {
                Some(at) if !active || self.leaves[*at as usize].kind != kind_index(r.get_ref(1)?.as_str().unwrap_or_default()) => return Ok(None),
                // An edited text keeps its place; a page showing the old text is told about it.
                Some(_) => added = true,
                None => added |= active,
            }
        }
        let mut changed = db.prepare_cached(
            "SELECT e.src,e.dst,e.version>1 AND NOT (e.state='active' AND EXISTS(SELECT 1 FROM edge_versions p \
             WHERE p.id=e.id AND p.version=e.version-1 AND p.state='active' AND p.src=e.src AND p.dst=e.dst)) \
             FROM edge_versions e WHERE e.rowid>?1",
        )?;
        let mut changed = changed.query([self.seen.edges])?;
        while let Some(r) = changed.next()? {
            let ours = |k| r.get_ref(k).ok().and_then(|v| v.as_str().ok()).is_some_and(|id| self.by_id.contains_key(id));
            if r.get(2)? {
                return Ok(None);
            }
            added |= ours(0) && ours(1);
        }
        *checked = (state.to_owned(), added);
        Ok(Some(added))
    }

    fn span(&self, child: &Child) -> (u32, u32) {
        match child {
            Child::Leaf(at) => (*at, *at + 1),
            Child::Group(g) => (self.groups[*g as usize].lo, self.groups[*g as usize].hi),
        }
    }
    /// Index of the child of `group` holding position `at`, which must be inside `group`.
    fn child_at(&self, group: u32, at: u32) -> usize {
        self.groups[group as usize].children.partition_point(|c| self.span(c).0 <= at) - 1
    }
    /// Group keys enclosing the memory at `at`, outermost first.
    fn path(&self, at: u32) -> Vec<u32> {
        let mut path = vec![self.leaves[at as usize].parent];
        while path[path.len() - 1] != 0 {
            path.push(self.groups[path[path.len() - 1] as usize].parent);
        }
        path.reverse();
        path
    }
    fn child_key(&self, child: &Child) -> Value {
        match child {
            Child::Leaf(at) => json!(self.leaves[*at as usize].id),
            Child::Group(g) => json!(g),
        }
    }
    fn group(&self, id: u32, texts: &HashMap<String, (String, String)>) -> Value {
        let group = &self.groups[id as usize];
        let mut inside = vec![0u32; group.children.len()];
        let mut total = vec![0u32; group.children.len()];
        let mut pairs = HashMap::<(usize, usize), u32>::new();
        let mut leaving = HashMap::<(usize, u32, usize), u32>::new();
        for (k, child) in group.children.iter().enumerate() {
            let (lo, hi) = self.span(child);
            for at in lo..hi {
                let own = self.self_links.get(&at).copied().unwrap_or(0);
                inside[k] += own;
                total[k] += own;
                for &other in &self.links[self.offsets[at as usize] as usize..self.offsets[at as usize + 1] as usize] {
                    if (lo..hi).contains(&other) {
                        // Seen from both ends; count it once.
                        inside[k] += u32::from(at < other);
                        total[k] += u32::from(at < other);
                        continue;
                    }
                    total[k] += 1;
                    if (group.lo..group.hi).contains(&other) {
                        if at < other {
                            *pairs.entry((k, self.child_at(id, other))).or_insert(0) += 1;
                        }
                        continue;
                    }
                    let mut up = group.parent;
                    while !(self.groups[up as usize].lo..self.groups[up as usize].hi).contains(&other) {
                        up = self.groups[up as usize].parent;
                    }
                    *leaving.entry((k, up, self.child_at(up, other))).or_insert(0) += 1;
                }
            }
        }
        let text = |at: u32| texts.get(&*self.leaves[at as usize].id);
        let children = group.children.iter().enumerate().filter_map(|(k, child)| {
            Some(match child {
                Child::Leaf(at) => {
                    let (label, day) = text(*at)?;
                    json!({"id":self.leaves[*at as usize].id,"type":kind_name(self.leaves[*at as usize].kind as usize),
                        "label":label,"at":day,"count":1,"inside":inside[k],"links":total[k]})
                }
                Child::Group(g) => json!({"key":g,"type":self.kind_of(*g),"label":self.label(*g, texts),
                    "count":self.groups[*g as usize].hi - self.groups[*g as usize].lo,"inside":inside[k],"links":total[k]}),
            })
        }).collect::<Vec<_>>();
        let mut pairs = pairs.into_iter().collect::<Vec<_>>();
        pairs.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        let mut leaving = leaving.into_iter().collect::<Vec<_>>();
        leaving.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        let of = |k: usize| self.child_key(&group.children[k]);
        json!({
            "key":id,
            "parent":(id != 0).then_some(group.parent),
            "label":self.label(id, texts),
            "count":group.hi - group.lo,
            "children":children,
            "links":pairs.iter().take(LINES).map(|((a, b), n)| json!([of(*a), of(*b), n])).collect::<Vec<_>>(),
            "outside":leaving.iter().take(LINES).map(|((a, up, b), n)|
                json!([of(*a), self.child_key(&self.groups[*up as usize].children[*b]), n])).collect::<Vec<_>>(),
        })
    }
    fn kind_of(&self, id: u32) -> &'static str {
        match self.groups[id as usize].label {
            Label::Root => "",
            Label::Kind(k) | Label::Other(k) => kind_name(k),
            Label::Topic(at) | Label::Names(at, _) => kind_name(self.leaves[at as usize].kind as usize),
            Label::Dates(..) => kind_name(self.leaves[self.groups[id as usize].lo as usize].kind as usize),
        }
    }
    fn label(&self, id: u32, texts: &HashMap<String, (String, String)>) -> Value {
        let name = |at: u32| texts.get(&*self.leaves[at as usize].id).map_or("", |t| t.0.as_str());
        match &self.groups[id as usize].label {
            Label::Root => json!("All memories"),
            Label::Kind(k) => json!(plural(*k)),
            Label::Other(k) => json!(format!("Other {}", plural(*k).to_lowercase())),
            Label::Topic(at) => json!(name(*at)),
            Label::Names(a, b) => json!([name(*a), name(*b)]),
            Label::Dates(a, b) => json!({"from":a,"to":b}),
        }
    }
    /// Memories whose text the labels of `id` and its children need.
    fn named(&self, id: u32, into: &mut Vec<u32>) {
        let of = |g: u32, into: &mut Vec<u32>| match self.groups[g as usize].label {
            Label::Topic(at) => into.push(at),
            Label::Names(a, b) => into.extend([a, b]),
            _ => (),
        };
        of(id, into);
        for child in &self.groups[id as usize].children {
            match child {
                Child::Leaf(at) => into.push(*at),
                Child::Group(g) => of(*g, into),
            }
        }
    }
}
fn key(child: &Child) -> (bool, u32) {
    match child {
        Child::Leaf(i) => (false, *i),
        Child::Group(g) => (true, *g),
    }
}
fn kind_name(kind: usize) -> &'static str {
    TYPES.get(kind).copied().unwrap_or("memory")
}
fn plural(kind: usize) -> &'static str {
    match kind_name(kind) {
        "person" => "People",
        "organization" => "Organizations",
        "project" => "Projects",
        "concept" => "Concepts",
        "place" => "Places",
        "tool" => "Tools",
        "experience" => "Experiences",
        "knowledge" => "Knowledge",
        "decision" => "Decisions",
        "media" => "Attachments",
        _ => "Memories",
    }
}
/// Both directions of every link, packed by row.
fn adjacency(n: usize, edges: &[(u32, u32)]) -> (Vec<u32>, Vec<u32>) {
    let mut offsets = vec![0u32; n + 1];
    for (a, b) in edges {
        offsets[*a as usize + 1] += 1;
        offsets[*b as usize + 1] += 1;
    }
    for i in 0..n {
        offsets[i + 1] += offsets[i];
    }
    let mut next = offsets.clone();
    let mut links = vec![0u32; edges.len() * 2];
    for (a, b) in edges {
        for (from, to) in [(a, b), (b, a)] {
            links[next[*from as usize] as usize] = *to;
            next[*from as usize] += 1;
        }
    }
    (offsets, links)
}
fn place(groups: &mut [Group], id: u32, at: u32, order: &mut Vec<u32>, parents: &mut Vec<u32>) -> u32 {
    let mut end = at;
    for child in groups[id as usize].children.clone() {
        end = match child {
            Child::Leaf(row) => {
                order.push(row);
                parents.push(id);
                end + 1
            }
            Child::Group(g) => {
                groups[g as usize].parent = id;
                place(groups, g, end, order, parents)
            }
        };
    }
    groups[id as usize].lo = at;
    groups[id as usize].hi = end;
    end
}

/// The newest projection per scope: at most three. One build at a time.
#[derive(Default)]
pub struct MapCache {
    newest: Mutex<HashMap<Option<String>, Arc<Projection>>>,
    build: Mutex<()>,
}
impl MapCache {
    fn held(&self, inside: &Option<String>) -> Option<Arc<Projection>> {
        self.newest.lock().ok()?.get(inside).cloned()
    }
    fn projection(&self, db: &Connection, q: &MapQuery, deadline: Instant) -> Result<(Arc<Projection>, bool)> {
        let state = store_state(db)?;
        // A caller mid-exploration keeps its projection through additions; a new visit gets the latest.
        let fits = |held: &Projection| -> Result<Option<bool>> {
            let added = held.usable(db, &state)?;
            Ok(match &q.rev {
                Some(rev) => added.filter(|_| held.rev == *rev),
                None => added.filter(|added| !added),
            })
        };
        if let Some(held) = self.held(&q.scope) {
            if let Some(added) = fits(&held)? {
                return Ok((held, added));
            }
        }
        if q.rev.is_some() {
            return Err(STALE);
        }
        let _build = loop {
            match self.build.try_lock() {
                Ok(guard) => break guard,
                Err(std::sync::TryLockError::Poisoned(guard)) => break guard.into_inner(),
                Err(_) if Instant::now() >= deadline => return Err(Error::Unavailable(memento_core::store::READ_DEADLINE)),
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        };
        if let Some(held) = self.held(&q.scope) {
            if let Some(added) = fits(&held)? {
                return Ok((held, added));
            }
        }
        let started = Instant::now();
        let built = Arc::new(Projection::build(db, q.scope.as_deref(), state)?);
        eprintln!("{}", json!({"event":"viewer_map_build","scoped":q.scope.is_some(),
            "memories":built.leaves.len(),"links":built.total_links,"us":started.elapsed().as_micros() as u64}));
        if let Ok(mut newest) = self.newest.lock() {
            newest.insert(q.scope.clone(), built.clone());
        }
        Ok((built, false))
    }
}

pub fn map(db: &Connection, cache: &MapCache, q: &MapQuery, deadline: Instant) -> Result<Value> {
    scope(q.scope.as_deref())?;
    let (map, newer) = cache.projection(db, q, deadline)?;
    let wanted = match (&q.at, &q.group) {
        (Some(id), None) => {
            // Live search and detail links can already include a newly added memory.
            // Retry on a fresh projection before reporting it missing.
            let at = map.by_id.get(id.as_str()).ok_or(if newer {
                STALE
            } else {
                Error::NotFound("Memory not found in this scope")
            })?;
            map.path(*at)
        }
        (None, None) => vec![0],
        (None, Some(keys)) => keys
            .split(',')
            .map(|k| k.parse::<u32>().ok().filter(|k| (*k as usize) < map.groups.len()))
            .collect::<Option<Vec<_>>>()
            .filter(|keys| keys.len() <= GROUPS_PER_REQUEST)
            .ok_or(Error::Validation("Invalid map group"))?,
        _ => return Err(Error::Validation("Choose map groups or one memory")),
    };
    let mut named = Vec::new();
    for id in &wanted {
        map.named(*id, &mut named);
    }
    let ids = named.iter().map(|at| &*map.leaves[*at as usize].id).collect::<Vec<_>>();
    let mut texts = HashMap::new();
    let mut found = db.prepare_cached(&format!(
        "SELECT n.id,substr(n.text,1,400),c.recorded_at FROM node_versions n JOIN graph_commits c \
         INDEXED BY graph_commits_viewer_recorded_v1 ON c.id=n.commit_id \
         WHERE n.id IN (SELECT value FROM json_each(?2)) AND {CURRENT_NODE} AND {IN_SCOPE} AND {}",
        visible_sql("n.id")
    ))?;
    let mut found = found.query(params![q.scope, serde_json::to_string(&ids)?])?;
    while let Some(r) = found.next()? {
        let text = r.get::<_, String>(1)?;
        let words = text.split(super::whitespace).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ");
        let label = if words.chars().count() > 160 { words.chars().take(159).collect::<String>() + "…" } else { words };
        texts.insert(r.get::<_, String>(0)?, (label, r.get::<_, String>(2)?));
    }
    Ok(json!({
        "rev":map.rev,
        "newer":newer,
        "memories":map.leaves.len(),
        "links":map.total_links,
        "groups":wanted.iter().map(|id| map.group(*id, &texts)).collect::<Vec<_>>(),
    }))
}
