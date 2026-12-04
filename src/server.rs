//! A deliberately small HTTP server: `GET /metrics`, `GET /healthz`, and, when `RELAY_LOGS` names services, the read
//! side of Loki's API under `/loki/api/v1/`. Requests are read with a size and time bound, every response closes the
//! connection, and only a bounded number of connections are served at once.

use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

use crate::collect::Collector;
use crate::logs::Logs;
use crate::loki;

const MAX_REQUEST: usize = 8 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CONNECTIONS: usize = 32;
const METRICS_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

pub struct Server {
    collector: Collector,
    token: Option<String>,
    logs: Option<Logs>,
}

struct Response {
    status: &'static str,
    content_type: &'static str,
    body: Arc<String>,
    extra: &'static str,
}

impl Response {
    fn text(status: &'static str, body: &str) -> Self {
        Self {
            status,
            content_type: "text/plain; charset=utf-8",
            body: Arc::new(body.to_owned()),
            extra: "",
        }
    }
}

impl Server {
    pub fn new(collector: Collector, token: Option<String>) -> Self {
        Self {
            collector,
            token,
            logs: None,
        }
    }

    /// Also answers Loki's read API for the services this reader is allowed to show.
    pub fn with_logs(mut self, logs: Option<Logs>) -> Self {
        self.logs = logs;
        self
    }

    pub async fn run(self, listen: &str) -> Result<(), String> {
        let listener = TcpListener::bind(listen)
            .await
            .map_err(|e| format!("cannot listen on {listen}: {e}"))?;
        let this = Arc::new(self);
        let gate = Arc::new(Semaphore::new(MAX_CONNECTIONS));
        let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .map_err(|e| format!("cannot watch SIGTERM: {e}"))?;
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { continue };
                    let Ok(permit) = Arc::clone(&gate).try_acquire_owned() else {
                        drop(stream);
                        continue;
                    };
                    let this = Arc::clone(&this);
                    tokio::spawn(async move {
                        this.serve(stream).await;
                        drop(permit);
                    });
                }
                _ = terminate.recv() => return Ok(()),
                _ = tokio::signal::ctrl_c() => return Ok(()),
            }
        }
    }

    async fn serve(&self, mut stream: TcpStream) {
        let Ok(Some(head)) = tokio::time::timeout(READ_TIMEOUT, read_head(&mut stream)).await else {
            return;
        };
        let response = self.answer(&head).await;
        let only_head = head.starts_with("HEAD ");
        let mut out = format!(
            "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n{}\r\n",
            response.status,
            response.content_type,
            response.body.len(),
            response.extra
        )
        .into_bytes();
        if !only_head {
            out.extend_from_slice(response.body.as_bytes());
        }
        let _ = tokio::time::timeout(READ_TIMEOUT, stream.write_all(&out)).await;
        let _ = stream.shutdown().await;
    }

    async fn answer(&self, head: &str) -> Response {
        let mut request_line = head.lines().next().unwrap_or_default().split_whitespace();
        let (method, target) = (
            request_line.next().unwrap_or_default(),
            request_line.next().unwrap_or_default(),
        );
        if method != "GET" && method != "HEAD" {
            return Response {
                extra: "Allow: GET, HEAD\r\n",
                ..Response::text("405 Method Not Allowed", "method not allowed\n")
            };
        }
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        match path {
            "/healthz" => Response::text("200 OK", "ok\n"),
            _ if path.starts_with("/loki/api/v1/") => {
                let Some(logs) = &self.logs else {
                    return Response::text("404 Not Found", "not found\n");
                };
                if !self.authorized(head) {
                    return unauthorized();
                }
                let answer = loki::answer(logs, path, query).await;
                Response {
                    status: answer.status,
                    content_type: answer.content_type,
                    body: Arc::new(answer.body),
                    extra: "",
                }
            }
            "/metrics" => {
                if !self.authorized(head) {
                    return unauthorized();
                }
                Response {
                    status: "200 OK",
                    content_type: METRICS_TYPE,
                    body: self.collector.page().await,
                    extra: "",
                }
            }
            "/" => Response::text("200 OK", "dokploy-grafana-relay: metrics at /metrics\n"),
            _ => Response::text("404 Not Found", "not found\n"),
        }
    }

    fn authorized(&self, head: &str) -> bool {
        let Some(expected) = &self.token else { return true };
        head.lines().skip(1).any(|line| {
            let Some((name, value)) = line.split_once(':') else {
                return false;
            };
            if !name.trim().eq_ignore_ascii_case("authorization") {
                return false;
            }
            let value = value.trim();
            let given = value
                .get(..7)
                .filter(|s| s.eq_ignore_ascii_case("bearer "))
                .map(|_| value[7..].trim());
            given.is_some_and(|g| same(g.as_bytes(), expected.as_bytes()))
        })
    }
}

fn unauthorized() -> Response {
    Response {
        extra: "WWW-Authenticate: Bearer\r\n",
        ..Response::text("401 Unauthorized", "unauthorized\n")
    }
}

/// Constant-time comparison, so the token cannot be guessed byte by byte from response times.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Reads the request head (up to the blank line), or nothing if it is too large or not text.
async fn read_head(stream: &mut TcpStream) -> Option<String> {
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..n]);
        if let Some(end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            buffer.truncate(end);
            return String::from_utf8(buffer).ok();
        }
        if buffer.len() > MAX_REQUEST {
            return None;
        }
    }
}

/// `healthcheck`: GET /healthz on the local listener; success when it answers 200.
pub async fn healthcheck(listen: &str) -> ExitCode {
    let target = match listen.rsplit_once(':') {
        Some(("0.0.0.0", port)) => format!("127.0.0.1:{port}"),
        Some(("[::]", port)) => format!("[::1]:{port}"),
        _ => listen.to_owned(),
    };
    let probe = async {
        let mut stream = TcpStream::connect(&target).await.ok()?;
        stream.write_all(b"GET /healthz HTTP/1.0\r\n\r\n").await.ok()?;
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).await.ok()?;
        Some(answer.starts_with(b"HTTP/1.1 200"))
    };
    match tokio::time::timeout(READ_TIMEOUT, probe).await {
        Ok(Some(true)) => ExitCode::SUCCESS,
        _ => ExitCode::FAILURE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docker::{Client, Endpoint};

    fn server(token: Option<&str>) -> Server {
        let client = Client::new(
            Endpoint::Unix("/nonexistent/docker.sock".into()),
            Duration::from_secs(1),
        );
        let collector = Collector::new(client, 1, Duration::from_secs(1), Duration::ZERO);
        Server::new(collector, token.map(str::to_owned))
    }

    #[tokio::test]
    async fn routes() {
        let s = server(None);
        assert_eq!(s.answer("GET /healthz HTTP/1.1\r\nHost: x").await.status, "200 OK");
        assert_eq!(s.answer("GET /nope HTTP/1.1").await.status, "404 Not Found");
        assert_eq!(
            s.answer("POST /metrics HTTP/1.1").await.status,
            "405 Method Not Allowed"
        );
        let page = s.answer("GET /metrics?x=1 HTTP/1.1").await;
        assert_eq!(page.status, "200 OK");
        assert!(page.body.contains("relay_engine_up 0\n"), "{}", page.body);
    }

    #[tokio::test]
    async fn loki_routes_exist_only_when_logs_are_enabled() {
        let off = server(None);
        assert_eq!(
            off.answer("GET /loki/api/v1/labels HTTP/1.1").await.status,
            "404 Not Found"
        );
        let client = Client::new(
            Endpoint::Unix("/nonexistent/docker.sock".into()),
            Duration::from_secs(1),
        );
        let on = server(Some("0123456789abcdef")).with_logs(Some(Logs::new(client, vec!["x*".into()])));
        assert_eq!(
            on.answer("GET /loki/api/v1/labels HTTP/1.1").await.status,
            "401 Unauthorized"
        );
        let page = on
            .answer("GET /loki/api/v1/labels?start=1 HTTP/1.1\r\nAuthorization: Bearer 0123456789abcdef")
            .await;
        assert_eq!((page.status, page.content_type), ("200 OK", "application/json"));
        assert!(page.body.contains("service"), "{}", page.body);
    }

    #[tokio::test]
    async fn bearer_token() {
        let s = server(Some("0123456789abcdef"));
        assert_eq!(s.answer("GET /metrics HTTP/1.1").await.status, "401 Unauthorized");
        assert_eq!(
            s.answer("GET /metrics HTTP/1.1\r\nAuthorization: Bearer wrong")
                .await
                .status,
            "401 Unauthorized"
        );
        assert_eq!(
            s.answer("GET /metrics HTTP/1.1\r\nauthorization: bearer 0123456789abcdef")
                .await
                .status,
            "200 OK"
        );
        assert_eq!(s.answer("GET /healthz HTTP/1.1").await.status, "200 OK");
    }
}
