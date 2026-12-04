//! Service logs, read from the engine when somebody asks and kept nowhere.
//!
//! A swarm manager answers `GET /services/{id}/logs` for every task of the service, on every node, so one relay on the
//! manager reads a worker's logs too. Only services whose name matches the allowlist (`RELAY_LOGS`) are listed or
//! read: the allowlist is the one decision about which logs may leave the engine. Nothing is stored: when a service is
//! removed, its logs go with it.
//!
//! The engine answers a stream of frames (an 8-byte header, then the output of one message) when the task has no
//! terminal, or the plain text when it has one. With `timestamps=1` every message starts with its RFC 3339 time.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{Mutex, Semaphore};

use crate::docker::{Client, Reply};
use crate::timestamp::unix_nanos;

/// The service list is read again after this long.
const LIST_CACHE: Duration = Duration::from_secs(5);
/// Log reads from the engine at the same time, at most: each one can hold a few megabytes.
const CONCURRENT_READS: usize = 2;
/// A line longer than this is cut: the engine itself splits a line at 16 KiB.
const MAX_LINE_CHARS: usize = 8 * 1024;
/// The allowed services by name, with their engine id.
pub type Names = Arc<BTreeMap<String, String>>;
const MEDIA_MULTIPLEXED: &str = "application/vnd.docker.multiplexed-stream";

/// One line of output of a service's task.
#[derive(Debug, PartialEq, Eq)]
pub struct Line {
    /// Nanoseconds since the Unix epoch.
    pub at: i64,
    pub stderr: bool,
    pub text: String,
}

pub struct Logs {
    client: Client,
    /// Service names that may be read: an exact name, or a prefix ending in `*`.
    allow: Vec<String>,
    reads: Semaphore,
    names: Mutex<Option<(Instant, Names)>>,
}

impl Logs {
    pub fn new(client: Client, allow: Vec<String>) -> Self {
        Self {
            client,
            allow,
            reads: Semaphore::new(CONCURRENT_READS),
            names: Mutex::new(None),
        }
    }

    fn allowed(&self, name: &str) -> bool {
        self.allow.iter().any(|rule| match rule.strip_suffix('*') {
            Some(prefix) => name.starts_with(prefix),
            None => name == rule,
        })
    }

    /// The allowed services, by name, with their engine id. Read again every few seconds at most.
    pub async fn services(&self) -> Result<Names, String> {
        let mut cache = self.names.lock().await;
        if let Some((at, names)) = cache.as_ref()
            && at.elapsed() < LIST_CACHE
        {
            return Ok(Arc::clone(names));
        }
        let list = self.client.get("/services").await?;
        // Only the id and the name: the rest of a service's definition (its environment included) is never looked at.
        let names: BTreeMap<String, String> = list
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .filter_map(|s| Some((s["Spec"]["Name"].as_str()?, s["ID"].as_str()?)))
            .filter(|(name, id)| self.allowed(name) && id.chars().all(|c| c.is_ascii_alphanumeric()))
            .map(|(name, id)| (name.to_owned(), id.to_owned()))
            .collect();
        let names = Arc::new(names);
        *cache = Some((Instant::now(), Arc::clone(&names)));
        Ok(names)
    }

    /// The newest `tail` lines written since `since` (Unix seconds) by every task of a service, oldest first.
    pub async fn read(&self, id: &str, since: i64, tail: usize) -> Result<Vec<Line>, String> {
        let _turn = self.reads.acquire().await.map_err(|e| e.to_string())?;
        let path = format!(
            "/services/{id}/logs?stdout=1&stderr=1&timestamps=1&details=0&since={}&tail={tail}",
            since.max(0)
        );
        let reply = self.client.reply(&path).await?;
        lines(&reply)
    }
}

fn lines(reply: &Reply) -> Result<Vec<Line>, String> {
    match reply.status {
        200 => parse(&reply.body, reply.content_type.starts_with(MEDIA_MULTIPLEXED)),
        403 => Err("the socket proxy refuses service logs: it must allow GET /services/{id}/logs".into()),
        404 => Ok(Vec::new()),
        501 => Err("the service's logging driver cannot be read (it needs json-file, local or journald)".into()),
        503 => Err("this engine is not a swarm manager".into()),
        status => Err(format!("the engine answered HTTP {status}")),
    }
}

/// The messages of a body: frames when the engine said so or when the whole body is well-formed frames, else text.
fn parse(body: &[u8], multiplexed: bool) -> Result<Vec<Line>, String> {
    let mut out = Vec::new();
    let mut previous = 0;
    let mut add = |stderr: bool, text: &[u8]| {
        for raw in text.split(|b| *b == b'\n') {
            let raw = String::from_utf8_lossy(raw);
            let raw = raw.trim_end_matches('\r');
            if raw.is_empty() {
                continue;
            }
            let (at, text) = match raw.split_once(' ') {
                Some((stamp, text)) => match unix_nanos(stamp) {
                    Some(at) => (at, text),
                    None => (previous, raw),
                },
                None => (previous, raw),
            };
            previous = at;
            let text = if text.chars().count() > MAX_LINE_CHARS {
                let cut: String = text.chars().take(MAX_LINE_CHARS).collect();
                format!("{cut}…")
            } else {
                text.to_owned()
            };
            out.push(Line { at, stderr, text });
        }
    };
    match frames(body) {
        Some(frames) => frames.into_iter().for_each(|(stderr, text)| add(stderr, text)),
        None if multiplexed => return Err("the engine's log stream is malformed".into()),
        None => add(false, body),
    }
    Ok(out)
}

/// The frames of a multiplexed stream (`stream` 0, 1 or 2, three zero bytes, a big-endian size, the payload), or
/// `None` when the body is not made of well-formed frames from end to end.
fn frames(body: &[u8]) -> Option<Vec<(bool, &[u8])>> {
    let mut rest = body;
    let mut out = Vec::new();
    while !rest.is_empty() {
        let header = rest.get(..8)?;
        if header[0] > 2 || header[1..4] != [0, 0, 0] {
            return None;
        }
        let size = u32::from_be_bytes([header[4], header[5], header[6], header[7]]) as usize;
        let payload = rest.get(8..8 + size)?;
        out.push((header[0] == 2, payload));
        rest = &rest[8 + size..];
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(stream: u8, text: &str) -> Vec<u8> {
        let mut out = vec![stream, 0, 0, 0];
        out.extend_from_slice(&(text.len() as u32).to_be_bytes());
        out.extend_from_slice(text.as_bytes());
        out
    }

    #[test]
    fn frames_carry_the_output_stream() {
        let mut body = frame(1, "2026-12-03T22:47:01.5Z hello\n");
        body.extend(frame(2, "2026-12-03T22:47:02Z oops\n"));
        let found = parse(&body, true).expect("frames");
        assert_eq!(found.len(), 2);
        assert_eq!(
            found[0],
            Line {
                at: 1_796_338_021_500_000_000,
                stderr: false,
                text: "hello".into()
            }
        );
        assert!(found[1].stderr && found[1].text == "oops" && found[1].at == 1_796_338_022_000_000_000);
    }

    #[test]
    fn frames_are_recognised_without_the_content_type() {
        let body = frame(1, "2026-12-03T22:47:01Z a\n2026-12-03T22:47:02Z b\n");
        let found = parse(&body, false).expect("frames");
        assert_eq!(found.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(), ["a", "b"]);
    }

    #[test]
    fn a_terminal_gives_plain_text() {
        let found = parse(b"2026-12-03T22:47:01Z one\r\n2026-12-03T22:47:02Z two\n", false).expect("text");
        assert_eq!(
            found.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(),
            ["one", "two"]
        );
        assert!(found.iter().all(|l| !l.stderr));
    }

    #[test]
    fn a_line_without_a_time_takes_the_previous_one() {
        let found = parse(b"2026-12-03T22:47:01Z one\nno stamp here\n", false).expect("text");
        assert_eq!(found[1].text, "no stamp here");
        assert_eq!(found[1].at, found[0].at);
    }

    #[test]
    fn truncated_or_broken_frames_are_not_trusted() {
        let mut body = frame(1, "2026-12-03T22:47:01Z whole\n");
        body.truncate(body.len() - 3);
        assert!(frames(&body).is_none());
        assert!(frames(b"2026-12-03T22:47:01Z text").is_none());
        assert_eq!(frames(b"").map(|f| f.len()), Some(0));
        assert_eq!(parse(b"", true), Ok(Vec::new()));
        assert!(parse(&body, true).unwrap_err().contains("malformed"));
    }

    #[test]
    fn a_long_line_is_cut() {
        let long = format!("2026-12-03T22:47:01Z {}\n", "x".repeat(MAX_LINE_CHARS + 50));
        let found = parse(long.as_bytes(), false).expect("text");
        assert_eq!(found[0].text.chars().count(), MAX_LINE_CHARS + 1);
        assert!(found[0].text.ends_with('…'));
    }

    #[test]
    fn the_allowlist_takes_exact_names_and_prefixes() {
        let client = Client::new(
            crate::docker::Endpoint::Unix("/nonexistent".into()),
            Duration::from_secs(1),
        );
        let logs = Logs::new(client, vec!["exact".into(), "lockheed-*".into()]);
        assert!(logs.allowed("exact") && logs.allowed("lockheed-banc") && logs.allowed("lockheed-"));
        assert!(!logs.allowed("exactly") && !logs.allowed("other") && !logs.allowed("lock"));
    }

    #[test]
    fn engine_statuses_become_messages() {
        let reply = |status| Reply {
            status,
            content_type: String::new(),
            body: Vec::new(),
        };
        assert_eq!(lines(&reply(200)), Ok(Vec::new()));
        assert_eq!(lines(&reply(404)), Ok(Vec::new()));
        assert!(lines(&reply(403)).unwrap_err().contains("socket proxy"));
        assert!(lines(&reply(501)).unwrap_err().contains("logging driver"));
        assert!(lines(&reply(503)).unwrap_err().contains("swarm manager"));
        assert!(lines(&reply(500)).unwrap_err().contains("500"));
    }
}
