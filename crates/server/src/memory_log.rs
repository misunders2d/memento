//! Names what the service was doing when its memory moved. A sampler reads the process's
//! anonymous memory (what the kernel's OOM limit is hit by) once a second and prints one
//! `memory_step` line whenever it moved by `STEP` since the last line, so a spike that ends
//! in an OOM kill leaves its curve and the unfinished work behind it in the log. Work is
//! named by fixed labels and route templates only: never query text, memory text or ids.
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{
        Arc, LazyLock, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const STEP: u64 = 256 << 20;
const INTERVAL: Duration = Duration::from_secs(1);

#[derive(Default)]
struct Work {
    next: u64,
    active: BTreeMap<u64, (String, Instant)>,
    // Work that ended since the last sample, by name: short work can still leave memory behind.
    ended: BTreeMap<String, u64>,
}
static WORK: LazyLock<Mutex<Work>> = LazyLock::new(Default::default);
tokio::task_local! {
    // The request guard of this task, for work the request hands to a blocking thread.
    static REQUEST: Arc<Active>;
}
fn work() -> MutexGuard<'static, Work> {
    WORK.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Registered while the named work runs.
pub struct Active(u64);
pub fn active(name: impl Into<String>) -> Active {
    let mut work = work();
    let id = work.next;
    work.next += 1;
    work.active.insert(id, (name.into(), Instant::now()));
    Active(id)
}
impl Drop for Active {
    fn drop(&mut self) {
        let mut work = work();
        if let Some((name, _)) = work.active.remove(&self.0) {
            *work.ended.entry(name).or_default() += 1;
        }
    }
}
/// Runs a request under its name. Blocking work it starts keeps the name until that work ends
/// (see `carried`), also when the client is gone and the request itself was dropped.
pub async fn request<T>(name: String, run: impl Future<Output = T>) -> T {
    REQUEST.scope(Arc::new(active(name)), run).await
}
/// The running request's guard, to be moved into the blocking work it starts.
pub fn carried() -> Option<Arc<Active>> {
    REQUEST.try_with(Arc::clone).ok()
}

fn status_bytes(status: &str, field: &str) -> Option<u64> {
    let line = status.lines().find_map(|line| line.strip_prefix(field)?.strip_prefix(':'))?;
    Some(line.split_whitespace().next()?.parse::<u64>().ok()? << 10)
}
/// The line for this sample, or `None` while memory stays within `STEP` of the last line.
fn step(last: &mut u64, status: &str, now: Instant) -> Option<Value> {
    let anon = status_bytes(status, "RssAnon")?;
    let mut work = work();
    let ended = std::mem::take(&mut work.ended);
    if anon.abs_diff(*last) < STEP {
        return None;
    }
    let active = work
        .active
        .values()
        .map(|(name, since)| json!({"work": name, "ms": now.saturating_duration_since(*since).as_millis() as u64}))
        .collect::<Vec<_>>();
    drop(work);
    let line = json!({"event": "memory_step", "anon_mb": anon >> 20, "previous_mb": *last >> 20,
        "active": active, "ended_last_second": ended, "malloc_mb": malloc_mb()});
    *last = anon;
    Some(line)
}
/// Heap in use, freed but still held by the allocator, and mapped directly. Walks every arena,
/// so it is read only for a line that is printed.
fn malloc_mb() -> Value {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: `mallinfo2` takes no arguments and only reads the allocator's own counters.
        let info = unsafe { libc::mallinfo2() };
        json!({"used": info.uordblks >> 20, "free_held": info.fordblks >> 20, "mapped": info.hblkhd >> 20})
    }
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    Value::Null
}
pub fn sample_in_background(stop: Arc<AtomicBool>) -> std::io::Result<JoinHandle<()>> {
    thread::Builder::new().name("memento-memory".into()).spawn(move || {
        let mut last = 0;
        while !stop.load(Ordering::Acquire) {
            let line = std::fs::read_to_string("/proc/self/status")
                .ok()
                .and_then(|status| step(&mut last, &status, Instant::now()));
            if let Some(line) = line {
                // Never `eprintln!`: it panics on a closed stderr. A lost line is ignored.
                use std::io::Write as _;
                let _ = std::io::stderr().write_all(format!("{line}\n").as_bytes());
            }
            // Short waits, so shutdown never waits a whole interval for this thread.
            let until = Instant::now() + INTERVAL;
            while !stop.load(Ordering::Acquire) && Instant::now() < until {
                thread::sleep(Duration::from_millis(50));
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn status(mb: u64) -> String {
        format!("Name:\tmemento\nVmRSS:\t{} kB\nRssAnon:\t   {} kB\nRssFile:\t 1 kB\n", (mb + 9) << 10, mb << 10)
    }
    fn names(line: &Value) -> Vec<&str> {
        line["active"].as_array().unwrap().iter().filter_map(|a| a["work"].as_str()).collect()
    }
    #[test]
    fn a_line_names_unfinished_work_and_appears_only_when_memory_moves() {
        let mut last = 0;
        let held = active("test-held");
        let line = step(&mut last, &status(3000), Instant::now()).unwrap();
        assert_eq!((&line["anon_mb"], &line["previous_mb"]), (&json!(3000), &json!(0)));
        assert!(names(&line).contains(&"test-held"), "{line}");
        assert!(step(&mut last, &status(3255), Instant::now()).is_none());
        // Slow growth is measured from the last line, not from the last sample.
        assert!(step(&mut last, &status(3256), Instant::now()).is_some());
        assert!(step(&mut last, &status(3000), Instant::now()).is_some());
        drop(held);
        let line = step(&mut last, &status(4000), Instant::now()).unwrap();
        assert!(!names(&line).contains(&"test-held"), "{line}");
        assert!(step(&mut last, "Name:\tmemento\n", Instant::now()).is_none());
    }
    #[tokio::test]
    async fn requests_are_named_by_route_template_never_by_their_values() {
        use axum::{Router, body::Body, extract::Request, middleware, routing::get};
        use tower::ServiceExt;
        let seen = || async { crate::blocking(|| Ok(work().active.values().map(|(name, _)| name.clone()).collect::<Vec<_>>().join("\n"))).await.ok().unwrap() };
        let app: Router = Router::new().route("/test-history/{id}", get(seen)).layer(middleware::from_fn(crate::named));
        let request = Request::get("/test-history/privateid?q=privatequery").body(Body::empty()).unwrap();
        let body = axum::body::to_bytes(app.oneshot(request).await.unwrap().into_body(), 1 << 20).await.unwrap();
        let names = String::from_utf8(body.to_vec()).unwrap();
        assert!(names.lines().any(|name| name == "GET /test-history/{id}"), "{names}");
        assert!(!names.contains("private"), "{names}");
    }
    #[tokio::test]
    async fn blocking_work_keeps_its_request_name_after_the_request_is_dropped() {
        let named = || work().active.values().any(|(name, _)| name == "GET /test-detached");
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let (started, running) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(request("GET /test-detached".into(), async move {
            // The path of an explicit recall, whose own deadline also abandons its work.
            let admission = Arc::new(tokio::sync::Semaphore::new(1));
            let _ = crate::query_api::admitted_blocking(admission, move || {
                let _ = started.send(());
                let _ = wait.recv();
                Ok(())
            })
            .await;
        }));
        running.await.unwrap();
        task.abort();
        let _ = task.await;
        assert!(named(), "The abandoned request's running work must stay visible");
        release.send(()).unwrap();
        for _ in 0..200 {
            if !named() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("Finished work stayed registered");
    }
}
