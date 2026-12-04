//! The read side of Loki's HTTP API, over [`Logs`]: enough for a Grafana logs panel, the label pickers of Explore and a
//! dashboard variable. A Grafana `loki` data source pointed at this relay reads the engine's service logs as they are
//! now; nothing is stored, so nothing older than what the engine still holds can be asked for.
//!
//! Labels: `service` (the Swarm service name) and `stream` (`stdout` or `stderr`). Queries: see [`crate::logql`].

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::logql::{self, Query, Selector};
use crate::logs::{Line, Logs};
use crate::timestamp::unix_nanos;

/// Lines returned at most, whatever `limit` asks.
const MAX_LINES: usize = 1000;
const DEFAULT_LIMIT: usize = 100;
/// Lines read from the engine for each service when a filter or the forward direction needs more than `limit`.
const SCAN_LINES: usize = 5000;
/// Services a single query may read.
const MAX_SERVICES: usize = 8;
const DEFAULT_WINDOW_NANOS: i64 = 3_600_000_000_000;

pub struct Answer {
    pub status: &'static str,
    pub content_type: &'static str,
    pub body: String,
}

impl Answer {
    fn json(value: Value) -> Self {
        Self {
            status: "200 OK",
            content_type: "application/json",
            body: value.to_string(),
        }
    }

    fn data(data: Value) -> Self {
        Self::json(json!({ "status": "success", "data": data }))
    }

    fn error(status: &'static str, message: &str) -> Self {
        Self {
            status,
            content_type: "text/plain; charset=utf-8",
            body: format!("{message}\n"),
        }
    }

    fn bad(message: &str) -> Self {
        Self::error("400 Bad Request", message)
    }
}

/// `path` starts with `/loki/api/v1/`, `query` is the URL's query string, still percent-encoded.
pub async fn answer(logs: &Logs, path: &str, query: &str) -> Answer {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX));
    answer_at(logs, path, query, now).await
}

async fn answer_at(logs: &Logs, path: &str, query: &str, now: i64) -> Answer {
    let params = params(query);
    let param = |name: &str| params.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str());
    let route = path.strip_prefix("/loki/api/v1/").unwrap_or_default();
    match route {
        "labels" => Answer::data(json!(logql::LABELS)),
        "query_range" | "query" => match param("query").map(logql::parse) {
            Some(Ok(Query::Logs(selector))) => read(logs, &selector, &param_set(&params), now).await,
            // Grafana's « Save & test »: one sample, 2, at the asked time (a vector for `query`, a matrix otherwise).
            Some(Ok(Query::HealthCheck)) => {
                let at = param("time")
                    .and_then(|t| t.parse::<f64>().ok())
                    .unwrap_or(now as f64 / 1e9);
                let (kind, sample) = if route == "query" {
                    ("vector", json!({ "metric": {}, "value": [at, "2"] }))
                } else {
                    ("matrix", json!({ "metric": {}, "values": [[at, "2"]] }))
                };
                Answer::json(json!({ "status": "success", "data": { "resultType": kind, "result": [sample] } }))
            }
            Some(Ok(Query::Metric)) => Answer::json(json!({
                "status": "success",
                "data": { "resultType": if route == "query" { "vector" } else { "matrix" }, "result": [] },
            })),
            Some(Err(message)) => Answer::bad(&message),
            None => Answer::bad("missing query"),
        },
        "series" => {
            with_services(logs, |names| {
                Answer::data(Value::Array(
                    names.keys().map(|name| json!({ "service": name })).collect(),
                ))
            })
            .await
        }
        "index/stats" => {
            with_services(logs, |names| {
                Answer::json(json!({ "streams": names.len(), "chunks": 0, "bytes": 0, "entries": 0 }))
            })
            .await
        }
        _ => match route.strip_prefix("label/").and_then(|r| r.strip_suffix("/values")) {
            Some("service") => with_services(logs, |names| Answer::data(json!(names.keys().collect::<Vec<_>>()))).await,
            Some("stream") => Answer::data(json!(["stderr", "stdout"])),
            Some(_) => Answer::data(json!([])),
            None => Answer::error("404 Not Found", "not found"),
        },
    }
}

async fn with_services(logs: &Logs, build: impl FnOnce(&BTreeMap<String, String>) -> Answer) -> Answer {
    match logs.services().await {
        Ok(names) => build(&names),
        Err(message) => Answer::error("502 Bad Gateway", &message),
    }
}

/// The parameters of a range query, parsed.
struct Window {
    start: i64,
    end: i64,
    limit: usize,
    forward: bool,
}

fn param_set(params: &[(String, String)]) -> BTreeMap<&str, &str> {
    params.iter().map(|(n, v)| (n.as_str(), v.as_str())).collect()
}

fn window(params: &BTreeMap<&str, &str>, now: i64) -> Result<Window, String> {
    let time = |name: &str, default: i64| params.get(name).map_or(Ok(default), |v| timestamp(v));
    let end = time("end", now)?;
    let start = time("start", end - DEFAULT_WINDOW_NANOS)?;
    if start > end {
        return Err("start is after end".into());
    }
    let limit = match params.get("limit") {
        None => DEFAULT_LIMIT,
        Some(v) => v
            .parse::<usize>()
            .map_err(|_| format!("limit: expected a whole number, got {v:?}"))?,
    };
    let forward = match params.get("direction").copied() {
        None | Some("backward") => false,
        Some("forward") => true,
        Some(other) => return Err(format!("direction: expected forward or backward, got {other:?}")),
    };
    Ok(Window {
        start,
        end,
        limit: limit.clamp(1, MAX_LINES),
        forward,
    })
}

/// Loki's rules: a whole number is nanoseconds, a decimal number is seconds, otherwise RFC 3339.
fn timestamp(value: &str) -> Result<i64, String> {
    let bad = || format!("cannot read the time {value:?}");
    if let Ok(nanos) = value.parse::<i64>() {
        return Ok(nanos);
    }
    if let Ok(seconds) = value.parse::<f64>() {
        return Ok((seconds * 1e9) as i64);
    }
    unix_nanos(value).ok_or_else(bad)
}

async fn read(logs: &Logs, selector: &Selector, params: &BTreeMap<&str, &str>, now: i64) -> Answer {
    let window = match window(params, now) {
        Ok(w) => w,
        Err(message) => return Answer::bad(&message),
    };
    let names = match logs.services().await {
        Ok(names) => names,
        Err(message) => return Answer::error("502 Bad Gateway", &message),
    };
    let chosen: Vec<_> = names
        .iter()
        .filter(|(name, _)| selector.service.accepts(name))
        .collect();
    if chosen.len() > MAX_SERVICES {
        return Answer::bad(&format!(
            "the selector matches {} services and a query reads {MAX_SERVICES} at most: name the services",
            chosen.len()
        ));
    }
    let tail = if selector.filters.is_empty() && !window.forward {
        window.limit
    } else {
        SCAN_LINES
    };
    let mut found: Vec<(&str, Line)> = Vec::new();
    for (name, id) in chosen {
        match logs.read(id, window.start.div_euclid(1_000_000_000), tail).await {
            Ok(lines) => found.extend(
                lines
                    .into_iter()
                    .filter(|l| l.at >= window.start && l.at < window.end)
                    .filter(|l| selector.stream.accepts(if l.stderr { "stderr" } else { "stdout" }))
                    .filter(|l| selector.keeps(&l.text))
                    .map(|l| (name.as_str(), l)),
            ),
            Err(message) => return Answer::error("502 Bad Gateway", &format!("{name}: {message}")),
        }
    }
    found.sort_by_key(|(_, l)| l.at);
    if window.forward {
        found.truncate(window.limit);
    } else {
        found.drain(..found.len().saturating_sub(window.limit));
        found.reverse();
    }
    let mut streams: BTreeMap<(&str, &str), Vec<Value>> = BTreeMap::new();
    for (name, line) in found {
        let stream = if line.stderr { "stderr" } else { "stdout" };
        streams
            .entry((name, stream))
            .or_default()
            .push(json!([line.at.to_string(), line.text]));
    }
    let result: Vec<Value> = streams
        .into_iter()
        .map(|((service, stream), values)| json!({ "stream": { "service": service, "stream": stream }, "values": values }))
        .collect();
    Answer::json(json!({
        "status": "success",
        "data": { "resultType": "streams", "result": result, "stats": {} },
    }))
}

/// `name=value` pairs of a query string, percent-decoded (`+` is a space).
fn params(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            (decode(name), decode(value))
        })
        .collect()
}

fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'+' => out.push(b' '),
            b'%' if at + 2 < bytes.len() && bytes[at + 1].is_ascii_hexdigit() && bytes[at + 2].is_ascii_hexdigit() => {
                let hex = std::str::from_utf8(&bytes[at + 1..at + 3]).unwrap_or("00");
                out.push(u8::from_str_radix(hex, 16).unwrap_or(b'?'));
                at += 2;
            }
            b => out.push(b),
        }
        at += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests;
