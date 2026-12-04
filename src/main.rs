//! dokploy-grafana-relay: read-only container metrics for Dokploy hosts (and any Docker host), in cAdvisor format.
//!
//! It reads the Docker Engine API with `GET` requests only, ideally through a socket proxy that allows nothing
//! else, and serves `GET /metrics` for Prometheus or VictoriaMetrics. No privileges, no host mounts.
//!
//! Configuration (environment):
//! - `RELAY_DOCKER_HOST`: `unix:///path` or `tcp://host:port`; falls back to `DOCKER_HOST`, then to
//!   `unix:///var/run/docker.sock`.
//! - `RELAY_LISTEN`: address to serve on, default `0.0.0.0:9338`.
//! - `RELAY_TOKEN_FILE`: optional file holding a bearer token; when set, `/metrics` requires
//!   `Authorization: Bearer <token>`.
//! - `RELAY_CONCURRENCY` (default 4), `RELAY_DEADLINE_SECONDS` (default 10), `RELAY_CACHE_SECONDS` (default 5).
//! - `RELAY_SWARM`: `1` also reads the swarm's nodes, services and tasks (`/nodes`, `/services`, `/tasks`) when the
//!   engine is a manager; the socket proxy must then allow those three requests. Default: off.
//! - `RELAY_LOGS`: comma-separated names of the Swarm services whose logs may be read, each an exact name or a prefix
//!   ending in `*`. It turns on the read side of Loki's API under `/loki/api/v1/` (on a manager; the socket proxy
//!   must allow `GET /services/{id}/logs`). Nothing is stored. Default: off.
//!
//! `dokploy-grafana-relay healthcheck` probes `/healthz` on the local listener, for images without a shell.

mod collect;
mod docker;
mod logql;
mod logs;
mod loki;
mod metrics;
mod server;
mod swarm;
mod timestamp;

use std::process::ExitCode;
use std::time::Duration;

const DEFAULT_LISTEN: &str = "0.0.0.0:9338";
const DEFAULT_DOCKER: &str = "unix:///var/run/docker.sock";

fn env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn env_number(name: &str, default: u64) -> Result<u64, String> {
    match env(name) {
        None => Ok(default),
        Some(v) => v
            .parse()
            .map_err(|_| format!("{name}: expected a whole number, got {v:?}")),
    }
}

fn flag(name: &str) -> Result<bool, String> {
    match env(name).as_deref() {
        None | Some("0" | "false" | "no" | "off") => Ok(false),
        Some("1" | "true" | "yes" | "on") => Ok(true),
        Some(other) => Err(format!("{name}: expected 1 or 0, got {other:?}")),
    }
}

fn token() -> Result<Option<String>, String> {
    let Some(path) = env("RELAY_TOKEN_FILE") else {
        return Ok(None);
    };
    let token = std::fs::read_to_string(&path).map_err(|e| format!("RELAY_TOKEN_FILE {path}: {e}"))?;
    let token = token.trim().to_owned();
    if token.len() < 16 {
        return Err(format!("RELAY_TOKEN_FILE {path}: token shorter than 16 characters"));
    }
    Ok(Some(token))
}

/// `RELAY_LOGS`: the names of the services whose logs may be read, or `None` when it is unset.
fn logs_allowlist() -> Result<Option<Vec<String>>, String> {
    let Some(list) = env("RELAY_LOGS") else {
        return Ok(None);
    };
    let rules: Vec<String> = list
        .split(',')
        .map(str::trim)
        .filter(|rule| !rule.is_empty())
        .map(str::to_owned)
        .collect();
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-');
    for rule in &rules {
        if !rule.strip_suffix('*').unwrap_or(rule).chars().all(plain) {
            return Err(format!(
                "RELAY_LOGS: {rule:?} is not a service name (letters, digits, _ . -, with a trailing * for a prefix)"
            ));
        }
    }
    if rules.is_empty() {
        return Err("RELAY_LOGS: no service name (use * to allow every service)".into());
    }
    Ok(Some(rules))
}

fn configure() -> Result<(server::Server, String), String> {
    let address = env("RELAY_DOCKER_HOST")
        .or_else(|| env("DOCKER_HOST"))
        .unwrap_or_else(|| DEFAULT_DOCKER.into());
    let endpoint = docker::Endpoint::parse(&address)?;
    let deadline = Duration::from_secs(env_number("RELAY_DEADLINE_SECONDS", 10)?.max(1));
    let client = docker::Client::new(endpoint, deadline);
    let logs = logs_allowlist()?.map(|allow| logs::Logs::new(client.clone(), allow));
    let collector = collect::Collector::new(
        client,
        env_number("RELAY_CONCURRENCY", 4)? as usize,
        deadline,
        Duration::from_secs(env_number("RELAY_CACHE_SECONDS", 5)?),
    )
    .with_swarm(flag("RELAY_SWARM")?);
    let listen = env("RELAY_LISTEN").unwrap_or_else(|| DEFAULT_LISTEN.into());
    Ok((
        server::Server::new(collector, token()?).with_logs(logs),
        format!("{listen} (engine: {address})"),
    ))
}

fn main() -> ExitCode {
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("cannot start: {e}");
            return ExitCode::FAILURE;
        }
    };
    if std::env::args().nth(1).as_deref() == Some("healthcheck") {
        let listen = env("RELAY_LISTEN").unwrap_or_else(|| DEFAULT_LISTEN.into());
        return runtime.block_on(server::healthcheck(&listen));
    }
    let (server, description) = match configure() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("configuration: {e}");
            return ExitCode::FAILURE;
        }
    };
    let listen = env("RELAY_LISTEN").unwrap_or_else(|| DEFAULT_LISTEN.into());
    eprintln!(
        "dokploy-grafana-relay {} listening on {description}",
        env!("CARGO_PKG_VERSION")
    );
    match runtime.block_on(server.run(&listen)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}
