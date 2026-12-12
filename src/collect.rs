//! One scrape: the engine's machine info and container list, then every running container's statistics, read a
//! few at a time and bounded by a deadline. A page is kept for a short while so that several scrapers (or a
//! scraper retrying) do not make the engine compute the same statistics twice.

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::{Mutex, Semaphore};
use tokio::task::JoinSet;

use crate::docker::Client;
use crate::metrics::{self, Page};
use crate::swarm;

pub struct Collector {
    client: Client,
    /// Also read the swarm's nodes, services and tasks, when this engine is a manager (`RELAY_SWARM`).
    swarm: bool,
    /// Statistics read at the same time, at most.
    concurrency: usize,
    /// The whole page is answered within this delay, with whatever was read by then.
    deadline: Duration,
    /// A page is served again, unchanged, for this long.
    cache_for: Duration,
    cache: Mutex<Option<(Instant, Arc<String>)>>,
}

impl Collector {
    pub fn new(client: Client, concurrency: usize, deadline: Duration, cache_for: Duration) -> Self {
        Self {
            client,
            swarm: false,
            concurrency: concurrency.max(1),
            deadline,
            cache_for,
            cache: Mutex::new(None),
        }
    }

    /// Reads the swarm's nodes, services and tasks too, on a manager node.
    pub fn with_swarm(mut self, enabled: bool) -> Self {
        self.swarm = enabled;
        self
    }

    /// The current page, from the cache when it is fresh. Concurrent callers wait for a single collection.
    pub async fn page(&self) -> Arc<String> {
        let mut cache = self.cache.lock().await;
        if let Some((at, page)) = cache.as_ref()
            && at.elapsed() < self.cache_for
        {
            return Arc::clone(page);
        }
        let page = Arc::new(self.collect().await);
        *cache = Some((Instant::now(), Arc::clone(&page)));
        page
    }

    async fn collect(&self) -> String {
        let started = Instant::now();
        let until = tokio::time::Instant::now() + self.deadline;
        let mut page = Page::default();
        page.add("relay_build_info", &[("version", env!("CARGO_PKG_VERSION"))], 1.0);

        let info = tokio::time::timeout_at(until, self.client.get("/info")).await;
        let mut manager = false;
        let machine_memory = match info {
            Ok(Ok(info)) => {
                page.add_some("machine_cpu_cores", &[], info["NCPU"].as_u64().map(|n| n as f64));
                page.add_some("machine_memory_bytes", &[], info["MemTotal"].as_u64().map(|n| n as f64));
                manager = self.swarm && swarm::is_manager(&info);
                info["MemTotal"].as_u64()
            }
            Ok(Err(e)) => {
                eprintln!("engine info: {e}");
                None
            }
            Err(_) => None,
        };

        let list = match tokio::time::timeout_at(until, self.client.get("/containers/json?all=1")).await {
            Ok(Ok(list)) => list,
            Ok(Err(e)) => return engine_down(page, started, &e),
            Err(_) => return engine_down(page, started, "container list: deadline reached"),
        };
        page.add("relay_engine_up", &[], 1.0);
        if manager {
            self.add_swarm(&mut page, until).await;
        }
        metrics::add_compose(&mut page, &list);
        let containers = metrics::running(&list);

        let gate = Arc::new(Semaphore::new(self.concurrency));
        let mut reads = JoinSet::new();
        for (index, container) in containers.iter().enumerate() {
            let client = self.client.clone();
            let gate = Arc::clone(&gate);
            let path = format!("/containers/{}/stats?stream=false&one-shot=true", container.id);
            reads.spawn(async move {
                let _permit = gate.acquire_owned().await.ok()?;
                client
                    .get(&path)
                    .await
                    .map_err(|e| eprintln!("{e}"))
                    .ok()
                    .map(|s| (index, s))
            });
        }
        let mut stats = Vec::with_capacity(containers.len());
        while let Ok(Some(done)) = tokio::time::timeout_at(until, reads.join_next()).await {
            if let Ok(Some(read)) = done {
                stats.push(read);
            }
        }
        reads.abort_all();
        // Keep the engine's order, so the page is stable from one scrape to the next.
        stats.sort_by_key(|(index, _)| *index);

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64();
        let written = stats
            .iter()
            .filter(|(index, s)| metrics::add_container(&mut page, &containers[*index], s, machine_memory, now))
            .count();
        page.add(
            "relay_containers_unread",
            &[],
            containers.len().saturating_sub(written) as f64,
        );
        page.add("relay_collect_duration_seconds", &[], started.elapsed().as_secs_f64());
        page.render()
    }
}

impl Collector {
    /// The swarm's nodes, services (with their task counts) and tasks, read together within the page's deadline.
    /// A failed read is logged and shows as `relay_swarm_up 0`; the container series are unaffected.
    async fn add_swarm(&self, page: &mut Page, until: tokio::time::Instant) {
        let reads = async {
            tokio::join!(
                self.client.get("/nodes"),
                self.client.get("/services?status=true"),
                self.client.get("/tasks")
            )
        };
        match tokio::time::timeout_at(until, reads).await {
            Ok((Ok(nodes), Ok(services), Ok(tasks))) => {
                page.add("relay_swarm_up", &[], 1.0);
                swarm::add(page, &nodes, &services, &tasks);
            }
            Ok((nodes, services, tasks)) => {
                for error in [nodes.err(), services.err(), tasks.err()].into_iter().flatten() {
                    eprintln!("swarm: {error}");
                }
                page.add("relay_swarm_up", &[], 0.0);
            }
            Err(_) => {
                eprintln!("swarm: deadline reached");
                page.add("relay_swarm_up", &[], 0.0);
            }
        }
    }
}

fn engine_down(mut page: Page, started: Instant, reason: &str) -> String {
    eprintln!("{reason}");
    page.add("relay_engine_up", &[], 0.0);
    page.add("relay_collect_duration_seconds", &[], started.elapsed().as_secs_f64());
    page.render()
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex as StdMutex;

    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::docker::Endpoint;

    /// A fake engine on a local port: answers each `GET` from `routes` (path without query, status, body) and
    /// records the paths asked, query included.
    async fn engine(routes: Vec<(&'static str, u16, String)>) -> (String, Arc<StdMutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("address").to_string();
        let asked = Arc::new(StdMutex::new(Vec::new()));
        let log = Arc::clone(&asked);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let mut buffer = vec![0u8; 4096];
                let n = stream.read(&mut buffer).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buffer[..n]).into_owned();
                let target = head.split_whitespace().nth(1).unwrap_or_default().to_owned();
                let route = target.split('?').next().unwrap_or_default().to_owned();
                log.lock().expect("log").push(target);
                let (status, body) = routes
                    .iter()
                    .find(|(path, _, _)| *path == route)
                    .map_or((404, "{}".to_owned()), |(_, status, body)| (*status, body.clone()));
                let answer = format!("HTTP/1.0 {status} X\r\nContent-Length: {}\r\n\r\n{body}", body.len());
                let _ = stream.write_all(answer.as_bytes()).await;
            }
        });
        (address, asked)
    }

    fn collector(address: &str, swarm: bool) -> Collector {
        let client = Client::new(Endpoint::Tcp(address.to_owned()), Duration::from_secs(2));
        Collector::new(client, 2, Duration::from_secs(5), Duration::ZERO).with_swarm(swarm)
    }

    fn routes(manager: bool, tasks_status: u16) -> Vec<(&'static str, u16, String)> {
        vec![
            (
                "/info",
                200,
                json!({"NCPU": 4, "MemTotal": 8_000_000_000u64, "Swarm": {"ControlAvailable": manager}}).to_string(),
            ),
            ("/containers/json", 200, "[]".to_owned()),
            (
                "/nodes",
                200,
                json!([{"ID": "n1", "Description": {"Hostname": "dokploy"}, "Spec": {"Role": "manager",
                    "Availability": "active"}, "Status": {"State": "ready"}}])
                .to_string(),
            ),
            ("/services", 200, "[]".to_owned()),
            ("/tasks", tasks_status, "[]".to_owned()),
        ]
    }

    #[tokio::test]
    async fn manager_with_swarm_reads_writes_swarm_series() {
        let (address, asked) = engine(routes(true, 200)).await;
        let page = collector(&address, true).page().await;
        assert!(page.contains("relay_engine_up 1\n"), "{page}");
        assert!(page.contains("relay_swarm_up 1\n"), "{page}");
        assert!(
            page.contains(r#"swarm_node_up{node="dokploy",role="manager",availability="active",state="ready"} 1"#),
            "{page}"
        );
        let asked = asked.lock().expect("log").clone();
        for path in ["/nodes", "/services?status=true", "/tasks"] {
            assert!(asked.iter().any(|a| a == path), "{path} in {asked:?}");
        }
    }

    #[tokio::test]
    async fn swarm_reads_are_off_by_default() {
        let (address, asked) = engine(routes(true, 200)).await;
        let page = collector(&address, false).page().await;
        assert!(page.contains("relay_engine_up 1\n"), "{page}");
        assert!(!page.contains("swarm"), "{page}");
        let asked = asked.lock().expect("log").clone();
        assert!(
            !asked.iter().any(|a| a.starts_with("/nodes") || a.starts_with("/tasks")),
            "{asked:?}"
        );
    }

    #[tokio::test]
    async fn a_worker_is_never_asked_about_the_swarm() {
        let (address, asked) = engine(routes(false, 200)).await;
        let page = collector(&address, true).page().await;
        assert!(page.contains("relay_engine_up 1\n"), "{page}");
        assert!(!page.contains("swarm"), "{page}");
        let asked = asked.lock().expect("log").clone();
        assert!(
            !asked.iter().any(|a| a.starts_with("/nodes") || a.starts_with("/tasks")),
            "{asked:?}"
        );
    }

    #[tokio::test]
    async fn a_failed_swarm_read_shows_as_down_and_keeps_the_containers() {
        let (address, _) = engine(routes(true, 503)).await;
        let page = collector(&address, true).page().await;
        assert!(page.contains("relay_engine_up 1\n"), "{page}");
        assert!(page.contains("relay_swarm_up 0\n"), "{page}");
        assert!(!page.contains("swarm_node_up"), "{page}");
    }
}
