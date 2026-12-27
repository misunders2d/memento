//! The zoomable map: complete, counted once, bounded per group, and never stale or out of scope.
use super::*;
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use memento_ann::eligibility::visible_sql;
use std::time::{Duration, Instant};
use tower::ServiceExt;

fn ask(f: &F, cache: &MapCache, query: Value) -> Result<Value> {
    let deadline = Instant::now() + Duration::from_secs(60);
    f.store.read(|tx| map(tx.sql(), cache, &parse(query), deadline))
}
fn write(f: &F, key: &str, apply: impl FnOnce(&Connection, &str)) {
    let ctx = CommandContext { command_id: key.into(), actor: "fixture".into(), why: "Synthetic graph".into() };
    f.store
        .command(&ctx, &json!({"fixture":key}), |tx, commit| {
            apply(tx.sql(), commit);
            Ok(json!({}))
        })
        .unwrap();
}
fn add(db: &Connection, commit: &str, id: &str, version: i64, kind: &str, text: &str, state: &str, scope: &str) {
    db.prepare_cached("INSERT INTO node_versions VALUES(?,?,?,?,?,?,NULL,NULL,NULL,0,?)").unwrap()
        .execute(params![id, version, commit, kind, text, state, scope]).unwrap();
}
fn tie(db: &Connection, commit: &str, id: &str, version: i64, src: &str, dst: &str, state: &str) {
    db.prepare_cached("INSERT INTO edge_versions VALUES(?,?,?,?,'mentions',?,?)").unwrap()
        .execute(params![id, version, commit, src, dst, state]).unwrap();
}
const BOTH: &str = r#"["personal","professional"]"#;
const HOME: &str = r#"["personal"]"#;
const WORK: &str = r#"["professional"]"#;

/// Over 50,000 memories: one hub with 12,000 links, 70 smaller topics, and more than half unlinked.
fn crowd(f: &F) {
    write(f, "crowd", |db, commit| {
        add(db, commit, "hub", 1, "person", "Synthetic Hub", "active", BOTH);
        for t in 0..70 {
            add(db, commit, &format!("topic{t:02}"), 1, "project", &format!("Project {t:02}"), "active", BOTH);
        }
        for i in 0..58_000 {
            let kind = ["knowledge", "decision", "experience", "tool"][i % 4];
            let scope = [HOME, WORK, BOTH][i % 3];
            add(db, commit, &format!("m{i:05}"), 1, kind, &format!("Synthetic memory {i}"), "active", scope);
            if i % 500 == 1 {
                add(db, commit, &format!("m{i:05}"), 2, kind, "Retired", "superseded", scope);
            }
            if i < 12_000 {
                tie(db, commit, &format!("h{i:05}"), 1, &format!("m{i:05}"), "hub", "active");
                if i % 2 == 0 {
                    tie(db, commit, &format!("t{i:05}"), 1, &format!("topic{:02}", i / 2 % 70), &format!("m{i:05}"), "active");
                }
                if i % 100 == 0 {
                    tie(db, commit, &format!("t{i:05}"), 2, &format!("topic{:02}", i / 2 % 70), &format!("m{i:05}"), "deleted");
                    tie(db, commit, &format!("p{i:05}"), 1, "hub", &format!("m{i:05}"), "active");
                    tie(db, commit, &format!("s{i:05}"), 1, &format!("m{i:05}"), &format!("m{i:05}"), "active");
                    tie(db, commit, &format!("x{i:05}"), 1, &format!("m{i:05}"), &format!("m{:05}", i + 7), "active");
                }
            }
            if i % 997 == 0 {
                db.execute("INSERT INTO forgotten_targets VALUES(?,?,'node')", params![format!("m{i:05}"), commit]).unwrap();
            }
        }
        // An attachment whose only source message is gone stays hidden.
        for id in ["shown", "gone"] {
            add(db, commit, id, 1, "media", &format!("{id}.png"), "active", HOME);
        }
        db.execute("INSERT INTO captured_media VALUES('gone-sha','image','gone.png','indexed',NULL,'gone',NULL)", []).unwrap();
    });
}

#[test]
fn map_holds_every_memory_and_link_once_in_small_groups_beyond_the_graph_cap() {
    let f = F::new();
    crowd(&f);
    let cache = MapCache::default();
    let mut rebuilt = Vec::new();
    for scope in [None, Some("personal")] {
        let ask = |mut query: Value| {
            query["scope"] = json!(scope);
            let value = ask(&f, &cache, query).unwrap();
            for group in value["groups"].as_array().unwrap() {
                assert!(group["children"].as_array().unwrap().len() <= CHILDREN, "{}", group["key"]);
                assert!(group.to_string().len() < 64 * 1024);
            }
            value
        };
        let (expected, links, degree) = f.store.read(|tx| {
            let inside = "(?1 IS NULL OR EXISTS(SELECT 1 FROM json_each(n.scope) WHERE value=?1))";
            let shown = format!("SELECT n.id FROM node_versions n WHERE {CURRENT_NODE} AND {inside} AND {}", visible_sql("n.id"));
            let ids = rows(tx.sql(), &shown, [scope])?.into_iter()
                .map(|r| r["id"].as_str().unwrap().to_owned()).collect::<BTreeSet<_>>();
            let ends = rows(tx.sql(), &format!("SELECT e.src,e.dst FROM edge_versions e WHERE {CURRENT_EDGE}"), [])?;
            let mut degree = HashMap::<String, u64>::new();
            let mut links = 0;
            for e in &ends {
                let (a, b) = (e["src"].as_str().unwrap(), e["dst"].as_str().unwrap());
                if ids.contains(a) && ids.contains(b) {
                    links += 1;
                    *degree.entry(a.into()).or_default() += 1;
                    if a != b { *degree.entry(b.into()).or_default() += 1; }
                }
            }
            Ok((ids, links, degree))
        }).unwrap();
        assert!(scope.is_some() || expected.len() > MAX_NODES);
        let top = ask(json!({}));
        assert_eq!((&top["memories"], &top["links"]), (&json!(expected.len()), &json!(links)));
        let rev = top["rev"].clone();
        let mut open = vec![(json!(0), links, expected.len() as u64, Value::Null)];
        let mut seen = BTreeSet::new();
        let mut depth = 0;
        while !open.is_empty() {
            depth += 1;
            let mut next = Vec::new();
            for some in open.chunks(12) {
                let keys = some.iter().map(|(k, ..)| k.to_string()).collect::<Vec<_>>().join(",");
                let value = ask(json!({"rev":rev,"group":keys}));
                for (group, (key, inside, count, parent)) in value["groups"].as_array().unwrap().iter().zip(some) {
                    assert_eq!((&group["key"], &group["parent"]), (key, parent));
                    let children = group["children"].as_array().unwrap();
                    let sum = |list: &Value, at: usize| list.as_array().unwrap().iter().map(|l| l[at].as_u64().unwrap()).sum::<u64>();
                    let within = children.iter().map(|c| c["inside"].as_u64().unwrap()).sum::<u64>() + sum(&group["links"], 2);
                    // A link is inside one child or between two; only the strongest lines are sent.
                    if group["links"].as_array().unwrap().len() < 160 { assert_eq!(within, *inside, "{}", group["label"]); }
                    assert!(within <= *inside);
                    assert_eq!(children.iter().map(|c| c["count"].as_u64().unwrap()).sum::<u64>(), *count);
                    for child in children {
                        if let Some(id) = child["id"].as_str() {
                            assert!(seen.insert(id.to_owned()), "{id} appears twice");
                            assert_eq!(child["links"].as_u64().unwrap(), degree.get(id).copied().unwrap_or(0), "{id}");
                        } else {
                            next.push((child["key"].clone(), child["inside"].as_u64().unwrap(), child["count"].as_u64().unwrap(), key.clone()));
                        }
                    }
                }
            }
            open = next;
        }
        assert_eq!(seen, expected);
        assert!(depth <= 8, "{depth} levels");
        // Any memory can be reached directly, through the same groups.
        let route = ask(json!({"rev":rev,"at":"m57998"}));
        assert_eq!(route["groups"][0]["key"], 0);
        let last = route["groups"].as_array().unwrap().last().unwrap();
        assert!(last["children"].as_array().unwrap().iter().any(|c| c["id"] == "m57998"));
        assert!(!top.to_string().contains("Synthetic memory"), "the opening view holds no unrelated memory text");
        rebuilt.push((scope, rev));
    }
    // Same store, same places: a second build is identical, and scopes never share a projection.
    assert_ne!(rebuilt[0].1, rebuilt[1].1);
    let again = ask(&f, &MapCache::default(), json!({"rev":Value::Null})).unwrap();
    assert_eq!(again["rev"], rebuilt[0].1);
    assert!(matches!(ask(&f, &cache, json!({"scope":"personal","at":"b"})), Err(Error::NotFound(_))));
    // The hub's panel links are complete too, in bounded steps.
    let mut query = json!({});
    let mut listed = HashSet::new();
    let total = loop {
        let page = f.store.read(|tx| scoped_node(tx.sql(), "hub", NOW, &parse(query.clone()))).unwrap();
        assert!(page["links"].as_array().unwrap().len() <= 200);
        listed.extend(page["links"].as_array().unwrap().iter().map(|l| l["id"].as_str().unwrap().to_owned()));
        if page["links_next"].is_null() { break page["links_total"].as_u64().unwrap(); }
        query["links_after"] = page["links_next"].clone();
    };
    assert!(total > 12_000 && listed.len() > 11_900);
}

#[test]
fn map_names_topics_by_distinct_neighbors_in_the_selected_scope() {
    let f = F::new();
    write(&f, "topics", |db, k| {
        for id in ["eight-a", "eight-b", "large", "seven", "split", "twice"] {
            add(db, k, id, 1, "project", id, "active", BOTH);
        }
        let mut n = 0;
        let mut join = |id: &str, scope: &str, topics: &[&str]| {
            add(db, k, id, 1, "knowledge", id, "active", scope);
            for topic in topics {
                n += 1;
                tie(db, k, &format!("e{n}"), 1, id, topic, "active");
            }
        };
        join("shared", BOTH, &["large", "eight-b", "eight-a", "seven"]);
        for i in 0..7 { join(&format!("pair{i}"), BOTH, &["eight-a", "eight-b"]); }
        for i in 0..9 { join(&format!("many{i}"), BOTH, &["large"]); }
        for i in 0..6 { join(&format!("some{i}"), BOTH, &["seven"]); }
        // Eight in total, four in each scope.
        for i in 0..8 { join(&format!("half{i}"), [HOME, WORK][i % 2], &["split"]); }
        // Eight links, four memories.
        for i in 0..4 { join(&format!("again{i}"), BOTH, &["twice", "twice"]); }
    });
    let cache = MapCache::default();
    let under = |id: &str, scope: Option<&str>| {
        let reply = ask(&f, &cache, json!({"scope":scope,"at":id})).unwrap();
        reply["groups"].as_array().unwrap().last().unwrap()["label"].clone()
    };
    // The least connected topic wins, then the lower id; a topic holds its own memory.
    for id in ["shared", "pair3", "eight-a"] { assert_eq!(under(id, None), "eight-a", "{id}"); }
    assert_eq!(under("many3", None), "large");
    for id in ["some3", "seven", "again3", "twice"] {
        assert!(under(id, None).as_str().unwrap().starts_with("Other "), "{id}: {}", under(id, None));
    }
    assert_eq!(under("half0", None), "split");
    assert_eq!(under("half0", Some("personal")), "Other knowledge");
}

#[test]
fn map_ends_a_view_that_shows_anything_no_longer_current() {
    let f = F::new();
    let link = f.link();
    let cache = MapCache::default();
    let labels = |v: &Value| v["groups"].to_string();
    let fresh = |scope: Option<&str>| ask(&f, &cache, json!({"scope":scope})).unwrap();
    let keep = |rev: &Value| ask(&f, &cache, json!({"rev":rev,"at":f.a}));
    let gone = |rev: &Value| assert!(matches!(keep(rev), Err(Error::Conflict(_))));

    // Additions keep an open view and say so; a new visit sees them.
    let start = fresh(None);
    assert_eq!((&start["memories"], &start["links"], &start["newer"]), (&json!(3), &json!(1), &json!(false)));
    write(&f, "add", |db, k| add(db, k, "later", 1, "knowledge", "Later note", "active", HOME));
    let kept = keep(&start["rev"]).unwrap();
    assert_eq!((&kept["memories"], &kept["newer"]), (&json!(3), &json!(true)));
    assert!(matches!(ask(&f, &cache, json!({"rev":start["rev"],"at":"later"})), Err(Error::Conflict(_))));
    // An edited text is read live, without moving anything.
    write(&f, "edit", |db, k| add(db, k, &f.a, 2, "knowledge", "Edited tea note", "active", HOME));
    assert!(labels(&keep(&start["rev"]).unwrap()).contains("Edited tea note"));
    let second = fresh(None);
    assert_eq!((&second["memories"], &second["newer"]), (&json!(4), &json!(false)));
    write(&f, "edit-again", |db, k| add(db, k, &f.a, 3, "knowledge", "Edited tea note again", "active", HOME));
    assert_eq!(keep(&second["rev"]).unwrap()["newer"], json!(true), "an edit alone offers an update");
    let second = fresh(None);
    gone(&start["rev"]);

    // Retiring a link, moving a memory out of scope, and forgetting each end the open view.
    write(&f, "unlink", |db, k| tie(db, k, &link, 2, &f.a, &f.b, "deleted"));
    gone(&second["rev"]);
    let third = fresh(None);
    assert_eq!(third["links"], 0);
    let work = fresh(Some("professional"));
    assert_eq!(work["memories"], 1);
    write(&f, "move", |db, k| add(db, k, &f.b, 2, "knowledge", "Atlas launch", "active", HOME));
    assert!(matches!(ask(&f, &cache, json!({"scope":"professional","rev":work["rev"]})), Err(Error::Conflict(_))));
    assert_eq!(fresh(Some("professional"))["memories"], 0);
    assert!(keep(&third["rev"]).is_ok(), "unscoped views do not depend on scope");
    write(&f, "forget", |db, k| {
        db.execute("INSERT INTO forgotten_targets VALUES(?,?,'node')", params![f.c, k]).unwrap();
    });
    gone(&third["rev"]);
    let fourth = fresh(None);
    assert_eq!(fourth["memories"], 3);
    assert!(matches!(ask(&f, &cache, json!({"at":f.c})), Err(Error::NotFound(_))));

    // An attachment disappears with its last source message, and returns with a new one.
    write(&f, "media", |db, k| {
        add(db, k, "photo", 1, "media", "photo.png", "active", HOME);
        db.execute("INSERT INTO captured_media VALUES('sha','image','photo.png','indexed',NULL,'photo',NULL)", []).unwrap();
        db.execute("INSERT INTO captured_media_refs VALUES('sha',?,0,1,'<')", [&f.episode]).unwrap();
    });
    let fifth = fresh(None);
    assert_eq!(fifth["memories"], 4);
    write(&f, "forget-source", |db, k| {
        db.execute("INSERT INTO forgotten_sources VALUES('native:fixture:pi','one',?,?)", params![f.episode, k]).unwrap();
    });
    gone(&fifth["rev"]);
    let sixth = fresh(None);
    assert_eq!(sixth["memories"], 3);
    assert!(f.store.read(|tx| scoped_node(tx.sql(), "photo", NOW, &NodeQuery::default())).is_err());
    assert_eq!(f.store.read(|tx| search(tx.sql(), &parse(json!({"q":"photo"})))).unwrap()["results"], json!([]));
    let next = f.store.capture(parse(json!({"source":"native:fixture:pi","event_id":"two","conversation_id":"thread",
        "kind":"user","text":"Again"}))).unwrap().id;
    write(&f, "again", |db, _| {
        db.execute("INSERT INTO captured_media_refs VALUES('sha',?,0,1,'A')", [&next]).unwrap();
    });
    gone(&sixth["rev"]);
    assert_eq!(fresh(None)["memories"], 4);
}

#[tokio::test]
async fn map_route_shares_the_viewer_guards_and_reports_stale_views() {
    let f = F::new();
    let app = crate::router(crate::AppState::new(f.store.clone()).unwrap());
    let get = |host: &'static str, path: &str| {
        let request = Request::get(path).header("host", host).body(Body::empty()).unwrap();
        let app = app.clone();
        async move {
            let reply = app.oneshot(request).await.unwrap();
            let (status, cache) = (reply.status(), reply.headers().get("cache-control").cloned());
            (status, cache, to_bytes(reply.into_body(), 1 << 20).await.unwrap())
        }
    };
    let (status, cache, body) = get("127.0.0.1", "/ui/api/map").await;
    assert_eq!((status, cache.unwrap().to_str().unwrap()), (StatusCode::OK, "no-store"));
    assert_eq!(serde_json::from_slice::<Value>(&body).unwrap()["memories"], 3);
    for (host, path, expected) in [
        ("evil.example", "/ui/api/map", StatusCode::MISDIRECTED_REQUEST),
        ("127.0.0.1", "/ui/api/map?rev=old", StatusCode::CONFLICT),
        ("127.0.0.1", "/ui/api/map?at=missing", StatusCode::NOT_FOUND),
        ("127.0.0.1", "/ui/static/map.js", StatusCode::OK),
    ] {
        assert_eq!(get(host, path).await.0, expected, "{host} {path}");
    }
    for path in ["/ui/api/map?scope=other", "/ui/api/map?group=9999", "/ui/api/map?group=x", "/ui/api/map?group=0&at=a", "/ui/api/map?page=2"] {
        assert!(get("127.0.0.1", path).await.0.is_client_error(), "{path}");
    }
}

/// Not a check: serves the real pages and API over synthetic memories, for looking at the map and
/// for the browser journey in tests/viewer_browser.cjs. Loopback only; stops after
/// MEMENTO_MAP_SECONDS. MEMENTO_MAP_MEMORIES sets the size.
#[tokio::test]
#[ignore = "serves a synthetic map for inspection"]
async fn serve_synthetic_map() {
    let number = |name: &str, fallback: usize| std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(fallback);
    let f = F::new();
    town(&f, number("MEMENTO_MAP_MEMORIES", 60_000));
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", number("MEMENTO_MAP_PORT", 0) as u16)).await.unwrap();
    println!("map http://{}/ui/", listener.local_addr().unwrap());
    let app = crate::router(crate::AppState::new(f.store.clone()).unwrap());
    let stop = tokio::time::sleep(Duration::from_secs(number("MEMENTO_MAP_SECONDS", 900) as u64));
    axum::serve(listener, app).with_graceful_shutdown(stop).await.unwrap();
}

/// Lifelike shape: a few very common names, many rare ones, old and unlinked memories, attachments.
fn town(f: &F, total: usize) {
    let first = ["Ada", "Bram", "Cleo", "Dov", "Esme", "Finn", "Greta", "Hugo", "Iris", "Jonas", "Kaya", "Leif", "Mina", "Nico"];
    let last = ["Alder", "Birch", "Cedar", "Dunn", "Elm", "Frost", "Grove", "Heath", "Ivers", "Lark"];
    let thing = ["Harbour", "Lantern", "Orchard", "Meadow", "Compass", "Kettle", "Quarry", "Saffron", "Willow", "Beacon", "Tundra", "Velvet"];
    let kinds = [("person", ""), ("project", " project"), ("organization", " Ltd"), ("tool", " app"), ("place", " square"), ("concept", " method")];
    let topics = ["the spring catalogue", "a delivery that arrived late", "the weekly budget", "moving the garden shed", "a broken bicycle",
        "the reading group", "new shelf labels", "an unpaid invoice", "the train timetable", "photo backups"];
    let does = ["agreed to review", "asked again about", "finished", "prefers mornings for", "postponed", "wrote notes on", "needs help with", "changed the plan for"];
    // Small repeatable generator: no crate, same map every run.
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    let mut roll = move |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n as u64) as usize
    };
    let entities = 900.min(total / 4).max(1);
    let name = |i: usize| match kinds[i % kinds.len()] {
        ("person", _) => format!("{} {}", first[i / 6 % first.len()], last[i / 6 / first.len() % last.len()]),
        (_, tail) => {
            let turn = i / 6 / thing.len();
            let more = if turn == 0 { String::new() } else { format!(" {}", thing[(turn * 5 + i) % thing.len()]) };
            format!("{}{more}{tail}", thing[i / 6 % thing.len()])
        }
    };
    write(f, "town", |db, _| {
        for month in 0..36 {
            db.execute(
                "INSERT INTO graph_commits VALUES(?1,?1,'{}','{}','fixture','Synthetic month',?2)",
                params![format!("month{month}"), format!("{}-{:02}-11T09:00:00Z", 2024 + month / 12, month % 12 + 1)],
            ).unwrap();
        }
        for i in 0..entities {
            add(db, "month0", &format!("entity{i}"), 1, kinds[i % kinds.len()].0, &name(i), "active", BOTH);
        }
        for i in 0..total - entities {
            let month = format!("month{}", i * 36 / (total - entities));
            let (id, scope) = (format!("memory{i}"), [HOME, WORK, BOTH][roll(3)]);
            if i % 12 == 5 {
                add(db, &month, &id, 1, "media", &format!("{:064x}.png", i), "active", scope);
                continue;
            }
            // Squaring twice makes low numbers far more common, like names in real notes.
            let mut pick = || { let r = roll(10_000) as f64 / 10_000.0; (r.powi(4) * entities as f64) as usize };
            let (who, also) = (pick(), pick());
            let text = format!("{} {} {}. Note {i} keeps the exact wording, so it can be found again and read in full.",
                name(who / 6 * 6), does[roll(does.len())], topics[roll(topics.len())]);
            add(db, &month, &id, 1, ["knowledge", "decision", "experience"][roll(3)], &text, "active", scope);
            if i % 5 < 3 {
                tie(db, &month, &format!("a{i}"), 1, &id, &format!("entity{who}"), "active");
                if also != who { tie(db, &month, &format!("b{i}"), 1, &id, &format!("entity{also}"), "active"); }
            }
        }
    });
}
