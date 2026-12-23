//! Stored-memory period filter (`memory_since` inclusive, `memory_until` exclusive).
//! The axis is the latest known original source time of each current eligible
//! memory: the same value recall reports as `source_occurred_at`. Capture,
//! import, extraction, promotion and citation times never qualify, and unknown
//! source dates never match a requested period. Raw `since`/`source` evidence
//! filtering is a separate contract.
use crate::{
    RecallRequest,
    memory_dates::{self, CANDIDATE, Dated},
    records, retrieval,
};
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use memento_core::{Error, ReadTxn, Result, utc_time};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy, Debug)]
pub struct Period {
    since: Option<DateTime<Utc>>,
    until: Option<DateTime<Utc>>,
}
fn bound(value: Option<&str>) -> Result<Option<DateTime<Utc>>> {
    const INVALID: Error = Error::Validation("Memory period bounds must be aware ISO timestamps");
    value
        .map(|value| {
            let normalized = utc_time(value).map_err(|_| INVALID)?;
            Ok(DateTime::parse_from_rfc3339(&normalized)
                .map_err(|_| INVALID)?
                .with_timezone(&Utc))
        })
        .transpose()
}
impl Period {
    pub fn of(request: &RecallRequest) -> Result<Option<Self>> {
        let (since, until) = (
            bound(request.memory_since.as_deref())?,
            bound(request.memory_until.as_deref())?,
        );
        if since.is_none() && until.is_none() {
            return Ok(None);
        }
        if since
            .zip(until)
            .is_some_and(|(since, until)| since >= until)
        {
            return Err(Error::Validation(
                "Memory period start must be before its end",
            ));
        }
        Ok(Some(Self { since, until }))
    }
    /// Exact half-open check on the reported source time; unknown never matches.
    pub fn contains(&self, source_occurred_at: &Value) -> bool {
        let Some(at) = source_occurred_at
            .as_str()
            .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        else {
            return false;
        };
        let at = at.with_timezone(&Utc);
        self.since.is_none_or(|since| at >= since) && self.until.is_none_or(|until| at < until)
    }
    /// SQLite julianday compares at millisecond resolution. Widen each bound by
    /// one millisecond so the indexed prefilter is a superset; `contains` decides.
    fn sql_bounds(&self) -> (Option<String>, Option<String>) {
        let text = |at: DateTime<Utc>| at.to_rfc3339_opts(SecondsFormat::Millis, true);
        (
            self.since.map(|at| text(at - Duration::milliseconds(1))),
            self.until.map(|at| text(at + Duration::milliseconds(1))),
        )
    }
    fn bounds(&self, db: &Connection) -> Result<Bounds> {
        let (since, until) = self.sql_bounds();
        Ok(db.query_row(
            "SELECT julianday(?1),julianday(?2),julianday(?1,'+0.003 seconds'),julianday(?2,'-0.003 seconds')",
            [since, until],
            |r| {
                let at = |i, open| Ok::<f64, rusqlite::Error>(r.get::<_, Option<f64>>(i)?.unwrap_or(open));
                Ok(Bounds {
                    since: at(0, f64::MIN)?,
                    until: at(1, f64::MAX)?,
                    near_since: at(2, f64::MIN)?,
                    near_until: at(3, f64::MAX)?,
                })
            },
        )?)
    }
}
/// Widened bounds as stored dates are compared (`memory_dates`); an open side has no bound.
struct Bounds {
    since: f64,
    until: f64,
    near_since: f64,
    near_until: f64,
}
/// The dated memory as recall shows it, if it still does.
fn record(db: &Connection, row: &Dated) -> Result<Option<Value>> {
    let mut found = if row.kind == CANDIDATE {
        records::candidate(db, &row.id)?
    } else {
        let version: Option<i64> = db
            .prepare_cached("SELECT max(version) FROM node_versions WHERE id=?1")?
            .query_row([&row.id], |r| r.get(0))?;
        records::node(db, &row.id, version.unwrap_or(0))?
    };
    if let Some(row) = &mut found {
        if !records::media_sources(db, row)? {
            return Ok(None);
        }
    }
    Ok(found)
}
/// Memory IDs eligible by date plus their current search points. Restricting
/// the existing exact ANN search to these points keeps a strong in-period
/// match from being starved by closer out-of-period neighbours.
pub struct Eligible {
    pub ids_json: String,
    /// By search kind: memories, candidates, parts of files.
    pub points: [Vec<u64>; 3],
}
pub fn eligible(tx: &ReadTxn<'_>, period: &Period, scope: Option<&str>) -> Result<Eligible> {
    let db = tx.sql();
    let bounds = period.bounds(db)?;
    let mut ids = HashSet::new();
    let mut points = <[Vec<u64>; 3]>::default();
    let mut checked = HashMap::new();
    memory_dates::walk(tx, bounds.since, bounds.until, |row| {
        if !row.within(scope) {
            return Ok(true);
        }
        // Only rows near a widened bound need exact source hydration. Keep those
        // false positives out of both ANN and lexical admission before their limits,
        // rather than discarding them after they have crowded out valid matches.
        if row.latest <= bounds.near_since || row.latest >= bounds.near_until {
            if !checked.contains_key(&row.id) {
                let mut within = false;
                if let Some(mut record) = record(db, row)? {
                    retrieval::finish(db, &mut record, Utc::now())?;
                    within = period.contains(&record["source_occurred_at"]);
                }
                checked.insert(row.id.clone(), within);
            }
            if !checked[&row.id] {
                return Ok(true);
            }
        }
        if let (Ok(kind), Ok(point)) = (usize::try_from(row.kind), u64::try_from(row.point)) {
            points[kind].push(point);
        }
        if !ids.contains(&row.id) {
            ids.insert(row.id.clone());
        }
        Ok(true)
    })?;
    let ids_json = serde_json::to_string(&ids)?;
    Ok(Eligible { ids_json, points })
}
/// Period-only recall: newest in-period stored memories first, no query vector.
pub fn list(
    tx: &ReadTxn<'_>,
    request: &RecallRequest,
    period: &Period,
    at: DateTime<Utc>,
) -> Result<Vec<Value>> {
    let db = tx.sql();
    let scope = request.scope.as_deref();
    let bounds = period.bounds(db)?;
    let mut output = Vec::new();
    let mut last = String::new();
    memory_dates::walk(tx, bounds.since, bounds.until, |dated| {
        if output.len() == request.limit {
            return Ok(false);
        }
        // The search points of one memory follow each other.
        if dated.id == last || !dated.within(scope) {
            return Ok(true);
        }
        last.clone_from(&dated.id);
        let Some(mut row) = record(db, dated)? else {
            return Ok(true);
        };
        retrieval::finish(db, &mut row, at)?;
        if !period.contains(&row["source_occurred_at"]) {
            return Ok(true);
        }
        if request.effort != "cheap" && row["tier"] == "durable" {
            row["related"] = json!(records::related(
                db,
                &dated.id,
                if request.effort == "deep" { 2 } else { 1 },
                scope
            )?);
        }
        let fields = row.as_object_mut().unwrap();
        fields.remove("_full_text");
        records::merge(&mut row, json!({"match":"period","score":0.0}));
        output.push(row);
        Ok(true)
    })?;
    Ok(output)
}

#[cfg(test)]
#[path = "period_main_copy.rs"]
mod main_copy;
