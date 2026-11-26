//! A minimal, read-only Docker Engine API client.
//!
//! It only ever sends `GET` requests, over a Unix socket or plain TCP (typically a socket proxy that allows nothing
//! else). Requests are HTTP/1.0, so the engine answers once and closes the connection: no keep-alive, no chunked
//! bodies to decode in the common case. Every response is bounded in size and in time.

use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpStream, UnixStream};

/// Largest response body accepted from the engine.
const MAX_RESPONSE: u64 = 8 * 1024 * 1024;

/// Where the engine (or the proxy in front of it) listens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Endpoint {
    Unix(String),
    Tcp(String),
}

impl Endpoint {
    /// Parses a `DOCKER_HOST`-style address: `unix:///path`, `tcp://host:port`, or a bare socket path.
    pub fn parse(address: &str) -> Result<Self, String> {
        let address = address.trim();
        if let Some(path) = address.strip_prefix("unix://") {
            if path.is_empty() {
                return Err("empty unix socket path".into());
            }
            return Ok(Self::Unix(path.to_owned()));
        }
        if let Some(host) = address.strip_prefix("tcp://") {
            let host = host.trim_end_matches('/');
            if host.is_empty() || !host.contains(':') {
                return Err(format!("expected tcp://host:port, got {address}"));
            }
            return Ok(Self::Tcp(host.to_owned()));
        }
        if address.starts_with('/') {
            return Ok(Self::Unix(address.to_owned()));
        }
        Err(format!(
            "unsupported Docker address {address:?} (use unix:///path or tcp://host:port)"
        ))
    }
}

#[derive(Clone, Debug)]
pub struct Client {
    endpoint: Endpoint,
    timeout: Duration,
}

impl Client {
    pub fn new(endpoint: Endpoint, timeout: Duration) -> Self {
        Self { endpoint, timeout }
    }

    /// `GET path` and parse the JSON body. Any non-2xx status is an error.
    pub async fn get(&self, path: &str) -> Result<Value, String> {
        let raw = tokio::time::timeout(self.timeout, self.exchange(path))
            .await
            .map_err(|_| format!("GET {path}: timed out after {:?}", self.timeout))??;
        let (status, body) = split_response(&raw).ok_or_else(|| format!("GET {path}: malformed response"))?;
        if !(200..300).contains(&status) {
            return Err(format!("GET {path}: HTTP {status}"));
        }
        serde_json::from_slice(&body).map_err(|e| format!("GET {path}: invalid JSON: {e}"))
    }

    async fn exchange(&self, path: &str) -> Result<Vec<u8>, String> {
        match &self.endpoint {
            Endpoint::Unix(socket) => {
                let stream = UnixStream::connect(socket)
                    .await
                    .map_err(|e| format!("cannot connect to {socket}: {e}"))?;
                request(stream, "localhost", path).await
            }
            Endpoint::Tcp(host) => {
                let stream = TcpStream::connect(host)
                    .await
                    .map_err(|e| format!("cannot connect to {host}: {e}"))?;
                request(stream, host, path).await
            }
        }
    }
}

async fn request<S: AsyncRead + AsyncWrite + Unpin>(mut stream: S, host: &str, path: &str) -> Result<Vec<u8>, String> {
    let head = format!("GET {path} HTTP/1.0\r\nHost: {host}\r\nAccept: application/json\r\n\r\n");
    stream
        .write_all(head.as_bytes())
        .await
        .map_err(|e| format!("GET {path}: {e}"))?;
    let mut raw = Vec::new();
    // One byte more than allowed, to tell a full response from a truncated one.
    (&mut stream)
        .take(MAX_RESPONSE + 1)
        .read_to_end(&mut raw)
        .await
        .map_err(|e| format!("GET {path}: {e}"))?;
    if raw.len() as u64 > MAX_RESPONSE {
        return Err(format!("GET {path}: response larger than {MAX_RESPONSE} bytes"));
    }
    Ok(raw)
}

/// Splits a raw HTTP response into its status code and body, decoding a chunked body if the server sent one.
fn split_response(raw: &[u8]) -> Option<(u16, Vec<u8>)> {
    let end = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&raw[..end]).ok()?;
    let mut lines = head.split("\r\n");
    let status = lines.next()?.split_whitespace().nth(1)?.parse().ok()?;
    let chunked = lines.any(|line| {
        line.split_once(':').is_some_and(|(name, value)| {
            name.trim().eq_ignore_ascii_case("transfer-encoding") && value.trim().eq_ignore_ascii_case("chunked")
        })
    });
    let body = &raw[end + 4..];
    let body = if chunked { dechunk(body)? } else { body.to_vec() };
    Some((status, body))
}

fn dechunk(mut body: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line_end = body.windows(2).position(|w| w == b"\r\n")?;
        let size_text = std::str::from_utf8(&body[..line_end]).ok()?;
        let size = usize::from_str_radix(size_text.split(';').next()?.trim(), 16).ok()?;
        body = &body[line_end + 2..];
        if size == 0 {
            return Some(out);
        }
        out.extend_from_slice(body.get(..size)?);
        body = body.get(size + 2..)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses() {
        assert_eq!(
            Endpoint::parse("unix:///var/run/docker.sock"),
            Ok(Endpoint::Unix("/var/run/docker.sock".into()))
        );
        assert_eq!(
            Endpoint::parse("/run/proxy.sock"),
            Ok(Endpoint::Unix("/run/proxy.sock".into()))
        );
        assert_eq!(
            Endpoint::parse("tcp://socket-proxy:2375"),
            Ok(Endpoint::Tcp("socket-proxy:2375".into()))
        );
        assert!(Endpoint::parse("tcp://socket-proxy").is_err());
        assert!(Endpoint::parse("unix://").is_err());
        assert!(Endpoint::parse("http://x:1").is_err());
    }

    #[test]
    fn plain_response() {
        let raw = b"HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n{\"a\":1}";
        assert_eq!(split_response(raw), Some((200, b"{\"a\":1}".to_vec())));
    }

    #[test]
    fn chunked_response() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\n{\"a\r\n4\r\n\":1}\r\n0\r\n\r\n";
        assert_eq!(split_response(raw), Some((200, b"{\"a\":1}".to_vec())));
    }

    #[test]
    fn refused_and_malformed() {
        assert_eq!(
            split_response(b"HTTP/1.0 403 Forbidden\r\n\r\n"),
            Some((403, Vec::new()))
        );
        assert_eq!(split_response(b"garbage"), None);
        assert_eq!(
            split_response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n"),
            None
        );
    }
}
