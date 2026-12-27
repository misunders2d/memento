//! Read-only query adapters; no authority mutation or index/model work.
use crate::{
    ApiError, AppState,
    assets::ClientAssets,
    blocking,
    operational_status::{self, DriveStatus, RuntimeStatus},
    status_counts::Of,
    viewer,
};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use memento_core::{Error, Result, Tier};
use serde_json::{Value, json};
use std::{
    io::Write,
    sync::{Arc, atomic::Ordering},
};
use tokio::sync::Semaphore;
fn protect(mut response: Response, cache: &'static str) -> Response {
    let headers = response.headers_mut();
    headers.insert("cache-control", HeaderValue::from_static(cache));
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    headers.insert(
        "content-security-policy",
        HeaderValue::from_static(viewer::CSP),
    );
    response
}
fn host(state: &AppState, headers: &HeaderMap) -> Result<()> {
    if !crate::single_host(headers).is_some_and(|h| viewer::host_allowed(h, &state.allowed_hosts)) {
        return Err(Error::Validation("Viewer host is not allowed"));
    }
    Ok(())
}
fn denied() -> Response {
    protect(StatusCode::FORBIDDEN.into_response(), "no-store")
}
fn reply(value: Value, headers: &HeaderMap) -> Response {
    let body = match serde_json::to_vec(&value) {
        Ok(b) => b,
        Err(_) => {
            return protect(
                ApiError(Error::Unavailable("Query serialization failed")).into_response(),
                "no-store",
            );
        }
    };
    let gzip = headers
        .get("accept-encoding")
        .and_then(|h| h.to_str().ok())
        .is_some_and(|s| {
            s.split(',')
                .any(|part| part.trim().split(';').next() == Some("gzip"))
        });
    let response = if body.len() > 1024 && gzip {
        let mut writer = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(5));
        if writer.write_all(&body).is_err() {
            return protect(
                ApiError(Error::Unavailable("Query compression failed")).into_response(),
                "no-store",
            );
        }
        match writer.finish() {
            Ok(bytes) => (
                [
                    ("content-type", "application/json"),
                    ("content-encoding", "gzip"),
                    ("vary", "Accept-Encoding"),
                ],
                bytes,
            )
                .into_response(),
            Err(_) => {
                return protect(
                    ApiError(Error::Unavailable("Query compression failed")).into_response(),
                    "no-store",
                );
            }
        }
    } else {
        Json(value).into_response()
    };
    protect(response, "no-store")
}
fn result(value: std::result::Result<Value, ApiError>, headers: &HeaderMap) -> Response {
    match value {
        Ok(v) => reply(v, headers),
        Err(e) => protect(e.into_response(), "no-store"),
    }
}
pub async fn connect() -> Response {
    protect(
        (
            [("content-type", "text/plain; charset=utf-8")],
            crate::connect_guide::connect_guide(),
        )
            .into_response(),
        "no-store",
    )
}
pub async fn redirect(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if host(&state, &headers).is_err() {
        return denied();
    }
    protect(
        (StatusCode::TEMPORARY_REDIRECT, [("location", "/ui/")]).into_response(),
        "no-cache",
    )
}
pub async fn index(State(state): State<AppState>, headers: HeaderMap) -> Response {
    static_asset(state, headers, "index.html")
}
pub async fn asset(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(file): Path<String>,
) -> Response {
    if !viewer::STATIC_FILES.contains(&file.as_str()) {
        return protect(StatusCode::NOT_FOUND.into_response(), "no-cache");
    }
    static_asset(state, headers, &file)
}
fn static_asset(state: AppState, headers: HeaderMap, file: &str) -> Response {
    if host(&state, &headers).is_err() {
        return denied();
    }
    match ClientAssets::ui(file) {
        Some((mime, bytes)) => protect(
            ([("content-type", mime)], bytes).into_response(),
            "no-cache",
        ),
        None => protect(StatusCode::NOT_FOUND.into_response(), "no-cache"),
    }
}
pub(crate) async fn admitted_blocking<T: Send + 'static>(
    admission: Arc<Semaphore>,
    apply: impl FnOnce() -> Result<T> + Send + 'static,
) -> std::result::Result<T, ApiError> {
    let permit = admission
        .acquire_owned()
        .await
        .map_err(|_| ApiError(Error::Unavailable("Service worker is unavailable")))?;
    blocking(move || {
        // A canceled HTTP waiter cannot release admission while its SQL still runs.
        let _permit = permit;
        apply()
    })
    .await
}
/// One budget for a viewer request: admission wait and SQL together, under the
/// browser's 45 s request timeout.
pub(crate) const VIEWER_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);
/// `admitted_blocking` for viewer reads: the permit wait and the read share
/// `deadline`; SQL still running then is interrupted through `read_until`.
pub(crate) async fn viewer_blocking<T: Send + 'static>(
    admission: Arc<Semaphore>,
    deadline: std::time::Instant,
    apply: impl FnOnce(std::time::Instant) -> Result<T> + Send + 'static,
) -> std::result::Result<T, ApiError> {
    let permit = tokio::time::timeout_at(deadline.into(), admission.acquire_owned())
        .await
        .map_err(|_| ApiError(Error::Unavailable(memento_core::store::READ_DEADLINE)))?
        .map_err(|_| ApiError(Error::Unavailable("Service worker is unavailable")))?;
    blocking(move || {
        let _permit = permit;
        apply(deadline)
    })
    .await
}
/// Latest whole-store index count with its age, and readiness as it is now.
fn indexing(state: &AppState) -> Value {
    if state.recall.is_none() {
        return RuntimeStatus::disabled().indexing;
    }
    let services = state.services.as_ref();
    let projection = services.and_then(|s| s.projection());
    let ready = |tier| projection.as_ref().is_some_and(|p| p.ready(tier));
    let failed = services.is_some_and(|s| s.index_error.load(Ordering::Acquire));
    let mut latest = state.status_counts.latest(&Of::Index);
    let counted = latest.as_object_mut().unwrap().remove("indexing");
    let mut value = counted.unwrap_or(latest);
    value["scope"] = json!("global");
    if let Some(waiting) = state.status_counts.latest(&Of::Messages).get("messages") {
        value["waiting_messages"] = waiting.clone();
    }
    let live = crate::indexing::live_fields(failed, ready(Tier::Hot), ready(Tier::Cold));
    crate::records::merge(&mut value, live);
    value
}
pub async fn status(
    State(state): State<AppState>,
    query: std::result::Result<
        Query<operational_status::StatusQuery>,
        axum::extract::rejection::QueryRejection,
    >,
) -> std::result::Result<Response, ApiError> {
    let Query(query) = query.map_err(|_| ApiError(Error::Validation("Invalid status query")))?;
    let page = query.page()?;
    let until = std::time::Instant::now() + crate::status_counts::WAIT;
    let of = query.source.clone().map_or(Of::Store, Of::Source);
    let counts = state.status_counts.get(&state.store, &of, until).await?;
    if state.recall.is_some() {
        // Its failure keeps the latest count, which `indexing` shows with its age.
        let _ = state.status_counts.get(&state.store, &Of::Messages, until).await;
        let _ = state.status_counts.get(&state.store, &Of::Index, until).await;
    }
    Ok(protect(
        Json(
            admitted_blocking(state.status_admission.clone(), move || {
                let started = std::time::Instant::now();
                let mut stages: Vec<(&'static str, u128)> = Vec::new();
                let mut runtime = RuntimeStatus::disabled();
                if let Some(services) = &state.services {
                    let cold = services.cold_status()?;
                    stages.push(("drive", started.elapsed().as_micros()));
                    runtime.drive = DriveStatus {
                        connected: services.cold().is_some(),
                        reauthorization_required: services.reauthorization.load(Ordering::Acquire),
                        archive_failure_count: cold
                            .as_ref()
                            .and_then(|v| v["sweep_failure_count"].as_u64()),
                        archive_error: cold
                            .as_ref()
                            .and_then(|v| v["last_error"].as_str())
                            .map(str::to_owned),
                    };
                }
                runtime.indexing = indexing(&state);
                let result = state.store.read(|tx| {
                    operational_status::live_status(
                        tx.sql(),
                        query.source.as_deref(),
                        &runtime,
                        &page,
                        counts,
                        &mut stages,
                    )
                });
                let result = result.map(|mut status| {
                    if query.source.is_none() {
                        if let Some(admission) = state.processing.history_admission() {
                            status["extraction"]["admission"] = admission;
                        }
                        if let Some(hours) = state.processing.consolidator.progress.as_ref()
                            .and_then(|p| p.waiting_hours(started)).filter(|hours| *hours >= 1) {
                            status["consolidation"]["stalled_hours"] = serde_json::json!(hours);
                        }
                    }
                    status
                });
                crate::status_counts::log(
                    "status_timing",
                    result.is_ok(),
                    query.source.is_some(),
                    started,
                    stages,
                );
                result
            })
            .await?,
        )
        .into_response(),
        "no-store",
    ))
}
#[cfg(test)]
#[path = "status_admission_tests.rs"]
mod status_admission_tests;
macro_rules! query {
    ($name:ident,$dto:ty,$method:ident) => {
        pub async fn $name(
            State(state): State<AppState>,
            headers: HeaderMap,
            query: std::result::Result<Query<$dto>, axum::extract::rejection::QueryRejection>,
        ) -> Response {
            if host(&state, &headers).is_err() {
                return denied();
            }
            let Query(query) = match query {
                Ok(q) => q,
                Err(_) => {
                    return protect(
                        ApiError(Error::Validation("Invalid viewer query")).into_response(),
                        "no-store",
                    )
                }
            };
            let admission = state.viewer_admission.clone();
            let deadline = std::time::Instant::now() + VIEWER_DEADLINE;
            let value = viewer_blocking(admission, deadline, move |deadline| {
                state
                    .store
                    .read_until(deadline, |tx| viewer::$method(tx.sql(), &query))
            })
            .await;
            result(value, &headers)
        }
    };
}
/// Viewer dashboard: compact global processing counts. It shares the status
/// admission permit and only reads the latest index count, never scheduling one.
pub async fn processing(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if host(&state, &headers).is_err() {
        return denied();
    }
    let admission = state.status_admission.clone();
    result(
        admitted_blocking(admission, move || {
            let now = memento_domain::jobs::timestamp();
            let mut indexing = indexing(&state);
            // Nothing is counting here: this page starts no count.
            if indexing.as_object_mut().unwrap().remove("counting").is_some() {
                indexing["not_counted"] = json!(true);
            }
            state.store.read(|tx| {
                operational_status::processing_summary(tx.sql(), &indexing, now, chrono::Utc::now())
            })
        })
        .await,
        &headers,
    )
}
query!(discover, viewer::DiscoveryQuery, discover);
query!(search, viewer::SearchQuery, search);
query!(conversations, viewer::PageQuery, conversations);
query!(candidates, viewer::CandidatesQuery, candidates);
pub async fn map(
    State(state): State<AppState>,
    headers: HeaderMap,
    query: std::result::Result<Query<viewer::MapQuery>, axum::extract::rejection::QueryRejection>,
) -> Response {
    if host(&state, &headers).is_err() {
        return denied();
    }
    let Ok(Query(query)) = query else {
        return protect(
            ApiError(Error::Validation("Invalid viewer query")).into_response(),
            "no-store",
        );
    };
    let admission = state.viewer_admission.clone();
    let deadline = std::time::Instant::now() + VIEWER_DEADLINE;
    result(
        viewer_blocking(admission, deadline, move |deadline| {
            state.store.read_until(deadline, |tx| {
                viewer::map(tx.sql(), &state.viewer_map, &query, deadline)
            })
        })
        .await,
        &headers,
    )
}
pub async fn graph(
    State(state): State<AppState>,
    headers: HeaderMap,
    query: std::result::Result<Query<viewer::GraphQuery>, axum::extract::rejection::QueryRejection>,
) -> Response {
    if host(&state, &headers).is_err() {
        return denied();
    }
    let Query(query) = match query {
        Ok(q) => q,
        Err(_) => {
            return protect(
                ApiError(Error::Validation("Invalid viewer query")).into_response(),
                "no-store",
            );
        }
    };
    let admission = state.viewer_admission.clone();
    let deadline = std::time::Instant::now() + VIEWER_DEADLINE;
    result(
        viewer_blocking(admission, deadline, move |deadline| {
            state.store.read_until(deadline, |tx| {
                viewer::graph(tx.sql(), &query, &memento_core::now_utc())
            })
        })
        .await,
        &headers,
    )
}
pub async fn node(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<viewer::NodeQuery>,
) -> Response {
    if host(&state, &headers).is_err() {
        return denied();
    }
    let admission = state.viewer_admission.clone();
    let deadline = std::time::Instant::now() + VIEWER_DEADLINE;
    result(
        viewer_blocking(admission, deadline, move |deadline| {
            state.store.read_until(deadline, |tx| {
                viewer::scoped_node(tx.sql(), &id, &memento_core::now_utc(), &query)
            })
        })
        .await,
        &headers,
    )
}
pub async fn conversation(
    State(state): State<AppState>,
    headers: HeaderMap,
    query: std::result::Result<
        Query<viewer::ConversationQuery>,
        axum::extract::rejection::QueryRejection,
    >,
) -> Response {
    if host(&state, &headers).is_err() {
        return denied();
    }
    let Query(query) = match query {
        Ok(q) => q,
        Err(_) => {
            return protect(
                ApiError(Error::Validation("Invalid viewer query")).into_response(),
                "no-store",
            );
        }
    };
    result(
        blocking(move || {
            // Select the immutable source identities without fetching anything under the snapshot.
            let mut sources = Vec::new();
            let mut value = state.store.read(|tx| {
                viewer::conversation(tx.sql(), &query, |row| {
                    sources.push(
                        row["id"]
                            .as_str()
                            .ok_or(Error::Unavailable("Conversation source is unavailable"))?
                            .to_owned(),
                    );
                    Ok(None)
                })
            })?;
            for (item, id) in value["items"]
                .as_array_mut()
                .ok_or(Error::Unavailable("Conversation page is unavailable"))?
                .iter_mut()
                .zip(sources)
            {
                let text = (|| {
                    let _leases = state.prefetch_episode(&id)?;
                    state.store.read(|tx| tx.original_text(&id))
                })();
                match text {
                    Ok(Some(text)) => {
                        item["truncated"] = json!(text.chars().count() > 4000);
                        item["text"] = json!(text.chars().take(4000).collect::<String>());
                    }
                    Ok(None) | Err(Error::Unavailable(_)) => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(value)
        })
        .await,
        &headers,
    )
}
