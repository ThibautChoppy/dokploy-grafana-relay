//! One scrape: the engine's machine info and container list, then every running container's statistics, read a
//! few at a time and bounded by a deadline. A page is kept for a short while so that several scrapers (or a
//! scraper retrying) do not make the engine compute the same statistics twice.

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::{Mutex, Semaphore};
use tokio::task::JoinSet;

use crate::docker::Client;
use crate::metrics::{self, Page};

pub struct Collector {
    client: Client,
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
            concurrency: concurrency.max(1),
            deadline,
            cache_for,
            cache: Mutex::new(None),
        }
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
        let machine_memory = match info {
            Ok(Ok(info)) => {
                page.add_some("machine_cpu_cores", &[], info["NCPU"].as_u64().map(|n| n as f64));
                page.add_some("machine_memory_bytes", &[], info["MemTotal"].as_u64().map(|n| n as f64));
                info["MemTotal"].as_u64()
            }
            Ok(Err(e)) => {
                eprintln!("engine info: {e}");
                None
            }
            Err(_) => None,
        };

        let list = match tokio::time::timeout_at(until, self.client.get("/containers/json")).await {
            Ok(Ok(list)) => list,
            Ok(Err(e)) => return engine_down(page, started, &e),
            Err(_) => return engine_down(page, started, "container list: deadline reached"),
        };
        page.add("relay_engine_up", &[], 1.0);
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

fn engine_down(mut page: Page, started: Instant, reason: &str) -> String {
    eprintln!("{reason}");
    page.add("relay_engine_up", &[], 0.0);
    page.add("relay_collect_duration_seconds", &[], started.elapsed().as_secs_f64());
    page.render()
}
