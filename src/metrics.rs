//! Turning Docker Engine API documents into the Prometheus text exposition format, under cAdvisor's metric names.
//!
//! The names, units and meanings follow cAdvisor, so existing dashboards and alerts keep working. Docker gives
//! cumulative counters in nanoseconds and bytes; they are written in seconds and bytes as cAdvisor does.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde_json::Value;

/// Above this, a memory or pids limit announced by the engine is "no limit".
const NO_LIMIT: u64 = 1 << 40;

/// Every family this exporter writes, in page order: (name, type, help).
pub const FAMILIES: &[(&str, &str, &str)] = &[
    (
        "relay_build_info",
        "gauge",
        "Version of dokploy-grafana-relay exporting these metrics.",
    ),
    (
        "relay_engine_up",
        "gauge",
        "1 when the Docker engine answered the container list for this scrape, 0 otherwise.",
    ),
    (
        "relay_containers_unread",
        "gauge",
        "Running containers whose statistics could not be read for this scrape.",
    ),
    (
        "relay_collect_duration_seconds",
        "gauge",
        "Time spent reading the Docker engine for this page.",
    ),
    (
        "relay_swarm_up",
        "gauge",
        "1 when the swarm nodes, services and tasks were read for this scrape, 0 when they could not be; written only on a manager node with swarm reads enabled.",
    ),
    (
        "swarm_node_up",
        "gauge",
        "1 when the node's status is ready, 0 otherwise; the labels hold its role, availability and state.",
    ),
    (
        "swarm_service_tasks_desired",
        "gauge",
        "Tasks the service should be running.",
    ),
    (
        "swarm_service_tasks_running",
        "gauge",
        "Tasks of the service currently in the running state.",
    ),
    (
        "swarm_service_update_state",
        "gauge",
        "1 for the state of the service's last update (updating, paused, completed, rollback_started, ...); absent before any update.",
    ),
    (
        "swarm_tasks",
        "gauge",
        "Tasks (current and kept history) per service, node, state and desired state.",
    ),
    (
        "swarm_task_error_timestamp_seconds",
        "gauge",
        "Unix time of the latest status of a task that failed, was rejected or lost, or carries an error; newest 20, the message is in the error label.",
    ),
    ("machine_cpu_cores", "gauge", "Logical CPUs seen by the Docker engine."),
    (
        "machine_memory_bytes",
        "gauge",
        "Memory seen by the Docker engine, in bytes.",
    ),
    (
        "container_last_seen",
        "gauge",
        "Last time the container was seen running, in Unix seconds.",
    ),
    (
        "container_start_time_seconds",
        "gauge",
        "Unix time the container was created (the engine's Created); a restart in place keeps it.",
    ),
    (
        "container_compose_depends_on",
        "gauge",
        "1 per Compose dependency of a container, running or stopped (label com.docker.compose.depends_on): depends_on is the service waited for, condition how.",
    ),
    (
        "container_exit_code",
        "gauge",
        "Exit code of a stopped container from the engine's list; 0 after a one-shot task (init, migration) that finished well.",
    ),
    (
        "container_cpu_usage_seconds_total",
        "counter",
        "Cumulative CPU time consumed by the container, in seconds.",
    ),
    (
        "container_cpu_user_seconds_total",
        "counter",
        "Cumulative user CPU time consumed by the container, in seconds.",
    ),
    (
        "container_cpu_system_seconds_total",
        "counter",
        "Cumulative system CPU time consumed by the container, in seconds.",
    ),
    (
        "container_cpu_cfs_throttled_seconds_total",
        "counter",
        "Total time the container was throttled by its CPU limit, in seconds.",
    ),
    (
        "container_memory_usage_bytes",
        "gauge",
        "Memory used by the container, file cache included, in bytes.",
    ),
    (
        "container_memory_working_set_bytes",
        "gauge",
        "Memory used by the container without reclaimable cache (what docker stats shows), in bytes.",
    ),
    (
        "container_memory_rss",
        "gauge",
        "Anonymous memory of the container, in bytes.",
    ),
    (
        "container_memory_cache",
        "gauge",
        "File cache of the container, in bytes.",
    ),
    (
        "container_spec_memory_limit_bytes",
        "gauge",
        "Memory limit of the container in bytes; 0 when unlimited.",
    ),
    (
        "container_network_receive_bytes_total",
        "counter",
        "Cumulative bytes received, per interface.",
    ),
    (
        "container_network_transmit_bytes_total",
        "counter",
        "Cumulative bytes transmitted, per interface.",
    ),
    (
        "container_network_receive_errors_total",
        "counter",
        "Cumulative receive errors, per interface.",
    ),
    (
        "container_network_transmit_errors_total",
        "counter",
        "Cumulative transmit errors, per interface.",
    ),
    (
        "container_fs_reads_bytes_total",
        "counter",
        "Cumulative bytes read from block devices.",
    ),
    (
        "container_fs_writes_bytes_total",
        "counter",
        "Cumulative bytes written to block devices.",
    ),
    (
        "container_threads",
        "gauge",
        "Number of tasks (processes and threads) in the container.",
    ),
    (
        "container_threads_max",
        "gauge",
        "Maximum number of tasks of the container; 0 when unlimited.",
    ),
];

/// A page being written: samples grouped by family, rendered in [`FAMILIES`] order.
#[derive(Default)]
pub struct Page {
    samples: BTreeMap<&'static str, Vec<String>>,
}

impl Page {
    /// Adds one sample. `family` must be listed in [`FAMILIES`]; non-finite values are dropped.
    pub fn add(&mut self, family: &'static str, labels: &[(&str, &str)], value: f64) {
        debug_assert!(
            FAMILIES.iter().any(|(name, _, _)| *name == family),
            "unknown family {family}"
        );
        if !value.is_finite() {
            return;
        }
        let mut line = String::from(family);
        let mut labels = labels.iter().filter(|(_, v)| !v.is_empty()).peekable();
        if labels.peek().is_some() {
            line.push('{');
            for (i, (name, value)) in labels.enumerate() {
                if i > 0 {
                    line.push(',');
                }
                let _ = write!(line, "{name}=\"{}\"", escape(value));
            }
            line.push('}');
        }
        let _ = write!(line, " {value}");
        self.samples.entry(family).or_default().push(line);
    }

    pub fn add_some(&mut self, family: &'static str, labels: &[(&str, &str)], value: Option<f64>) {
        if let Some(v) = value {
            self.add(family, labels, v);
        }
    }

    pub fn render(self) -> String {
        let mut out = String::new();
        for (name, kind, help) in FAMILIES {
            let Some(lines) = self.samples.get(name) else { continue };
            let _ = writeln!(out, "# HELP {name} {help}");
            let _ = writeln!(out, "# TYPE {name} {kind}");
            for line in lines {
                out.push_str(line);
                out.push('\n');
            }
        }
        out
    }
}

fn escape(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n")
}

/// The identity of a running container, from `GET /containers/json`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Container {
    pub id: String,
    pub name: String,
    pub image: String,
    pub compose_project: String,
    pub compose_service: String,
    pub swarm_service: String,
    pub swarm_stack: String,
    /// False when the container has no network of its own (`none`, `host`, or `container:<other>`): its counters
    /// would be nothing or somebody else's.
    pub own_network: bool,
    /// Creation time from the engine's list, in Unix seconds; a deploy recreates the container, so it dates the
    /// running version.
    pub created: Option<u64>,
}

impl Container {
    pub fn labels(&self) -> [(&'static str, &str); 7] {
        [
            ("id", &self.id),
            ("name", &self.name),
            ("image", &self.image),
            ("compose_project", &self.compose_project),
            ("compose_service", &self.compose_service),
            ("swarm_service", &self.swarm_service),
            ("swarm_stack", &self.swarm_stack),
        ]
    }
}

/// Running containers from the engine's container list.
pub fn running(list: &Value) -> Vec<Container> {
    let Some(items) = list.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .filter(|c| c["State"].as_str().is_none_or(|s| s == "running"))
        .filter_map(|c| {
            let id = c["Id"].as_str()?.to_owned();
            let name = c["Names"][0].as_str().unwrap_or(&id).trim_start_matches('/').to_owned();
            let label = |key: &str| c["Labels"][key].as_str().unwrap_or_default().to_owned();
            let mode = c["HostConfig"]["NetworkMode"].as_str().unwrap_or_default();
            Some(Container {
                name,
                image: readable_image(c["Image"].as_str().unwrap_or_default()).to_owned(),
                compose_project: label("com.docker.compose.project"),
                compose_service: label("com.docker.compose.service"),
                swarm_service: label("com.docker.swarm.service.name"),
                swarm_stack: label("com.docker.stack.namespace"),
                own_network: !(mode == "none" || mode == "host" || mode.starts_with("container:")),
                created: c["Created"].as_u64().filter(|t| *t > 0),
                id,
            })
        })
        .collect()
}

/// Compose facts of every listed container, running or stopped (one list, no extra call): each dependency it waits
/// for, and the exit code of a stopped one. A reader tells a one-shot task that finished (exit 0, waited for with
/// `service_completed_successfully`) from a service that fell, and draws the links a Compose file declares.
pub fn add_compose(page: &mut Page, list: &Value) {
    let Some(items) = list.as_array() else {
        return;
    };
    for c in items {
        let label = |key: &str| c["Labels"][key].as_str().unwrap_or_default();
        let name = c["Names"][0].as_str().unwrap_or_default().trim_start_matches('/');
        if name.is_empty() {
            continue;
        }
        let (project, service) = (label("com.docker.compose.project"), label("com.docker.compose.service"));
        // « db:service_healthy:false,droits:service_completed_successfully:true »
        for dependency in label("com.docker.compose.depends_on")
            .split(',')
            .filter(|d| !d.is_empty())
        {
            let mut parts = dependency.split(':');
            let target = parts.next().unwrap_or_default();
            let condition = parts.next().unwrap_or_default();
            page.add(
                "container_compose_depends_on",
                &[
                    ("name", name),
                    ("compose_project", project),
                    ("compose_service", service),
                    ("depends_on", target),
                    ("condition", condition),
                ],
                1.0,
            );
        }
        let code = (c["State"].as_str() == Some("exited"))
            .then(|| exit_code(c["Status"].as_str().unwrap_or_default()))
            .flatten();
        if let Some(code) = code {
            let image = readable_image(c["Image"].as_str().unwrap_or_default());
            page.add(
                "container_exit_code",
                &[
                    ("name", name),
                    ("image", image),
                    ("compose_project", project),
                    ("compose_service", service),
                ],
                f64::from(code),
            );
        }
    }
}

/// The code in the engine's status line, « Exited (0) 2 hours ago » → 0.
fn exit_code(status: &str) -> Option<i32> {
    let rest = status.strip_prefix("Exited (")?;
    rest.split_once(')')?.0.trim().parse().ok()
}

/// The image without its digest (`postgres:17@sha256:…` → `postgres:17`), so the label stays readable and stable.
fn readable_image(image: &str) -> &str {
    image.split_once('@').map_or(image, |(name, _)| name)
}

fn seconds(v: &Value) -> Option<f64> {
    v.as_u64().map(|ns| ns as f64 / 1e9)
}

fn number(v: &Value) -> Option<f64> {
    v.as_u64().map(|n| n as f64)
}

/// A limit announced by the engine; 0 when it is not one (huge, or the whole machine's memory).
fn limit(v: &Value, machine: Option<u64>) -> Option<f64> {
    let l = v.as_u64()?;
    let none = l >= NO_LIMIT || machine.is_some_and(|m| l >= m);
    Some(if none { 0.0 } else { l as f64 })
}

/// Reclaimable page cache: `inactive_file` on cgroup v2, `total_inactive_file` on cgroup v1.
fn reclaimable(memory: &Value) -> u64 {
    memory["stats"]["inactive_file"]
        .as_u64()
        .filter(|c| *c > 0)
        .or_else(|| memory["stats"]["total_inactive_file"].as_u64())
        .unwrap_or(0)
}

/// Writes one container's statistics (`GET /containers/{id}/stats?stream=false`). Returns false, writing nothing,
/// when the document is empty: a container that stopped between the list and the read comes back with zeroed
/// counters dated year 1, and a false zero would look like a counter reset.
pub fn add_container(page: &mut Page, c: &Container, stats: &Value, machine_memory: Option<u64>, now: f64) -> bool {
    if stats["read"].as_str().is_none_or(|r| r.starts_with("0001-")) {
        return false;
    }
    let labels = c.labels();
    let l = &labels[..];
    page.add("container_last_seen", l, now.floor());
    page.add_some("container_start_time_seconds", l, c.created.map(|t| t as f64));

    let cpu = &stats["cpu_stats"]["cpu_usage"];
    page.add_some("container_cpu_usage_seconds_total", l, seconds(&cpu["total_usage"]));
    page.add_some(
        "container_cpu_user_seconds_total",
        l,
        seconds(&cpu["usage_in_usermode"]),
    );
    page.add_some(
        "container_cpu_system_seconds_total",
        l,
        seconds(&cpu["usage_in_kernelmode"]),
    );
    page.add_some(
        "container_cpu_cfs_throttled_seconds_total",
        l,
        seconds(&stats["cpu_stats"]["throttling_data"]["throttled_time"]),
    );

    let memory = &stats["memory_stats"];
    if let Some(usage) = memory["usage"].as_u64() {
        page.add("container_memory_usage_bytes", l, usage as f64);
        page.add(
            "container_memory_working_set_bytes",
            l,
            usage.saturating_sub(reclaimable(memory)) as f64,
        );
    }
    // cgroup v2 names first (`anon`, `file`), then cgroup v1 (`rss`, `cache`).
    let detail = &memory["stats"];
    let first = |names: [&str; 2]| names.iter().find_map(|n| number(&detail[*n]));
    page.add_some("container_memory_rss", l, first(["anon", "rss"]));
    page.add_some("container_memory_cache", l, first(["file", "cache"]));
    page.add_some(
        "container_spec_memory_limit_bytes",
        l,
        limit(&memory["limit"], machine_memory),
    );

    if c.own_network {
        for (interface, n) in stats["networks"].as_object().into_iter().flatten() {
            let with: Vec<(&str, &str)> = l.iter().copied().chain([("interface", interface.as_str())]).collect();
            page.add_some("container_network_receive_bytes_total", &with, number(&n["rx_bytes"]));
            page.add_some("container_network_transmit_bytes_total", &with, number(&n["tx_bytes"]));
            page.add_some("container_network_receive_errors_total", &with, number(&n["rx_errors"]));
            page.add_some(
                "container_network_transmit_errors_total",
                &with,
                number(&n["tx_errors"]),
            );
        }
    }

    // All block devices together; "read"/"write" on cgroup v2, "Read"/"Write" on cgroup v1.
    if let Some(rows) = stats["blkio_stats"]["io_service_bytes_recursive"]
        .as_array()
        .filter(|r| !r.is_empty())
    {
        let total = |op: &str| {
            rows.iter()
                .filter(|r| r["op"].as_str().is_some_and(|o| o.eq_ignore_ascii_case(op)))
                .filter_map(|r| r["value"].as_u64())
                .sum::<u64>() as f64
        };
        page.add("container_fs_reads_bytes_total", l, total("read"));
        page.add("container_fs_writes_bytes_total", l, total("write"));
    }

    let pids = &stats["pids_stats"];
    page.add_some("container_threads", l, number(&pids["current"]));
    page.add_some("container_threads_max", l, limit(&pids["limit"], None));
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn lines(page: Page) -> Vec<String> {
        page.render().lines().map(str::to_owned).collect()
    }

    fn web() -> Container {
        Container {
            id: "abc".into(),
            name: "shop-web-1".into(),
            image: "nginx:1.27".into(),
            compose_project: "shop".into(),
            compose_service: "web".into(),
            own_network: true,
            ..Container::default()
        }
    }

    #[test]
    fn families_are_unique_and_well_formed() {
        let mut seen = std::collections::BTreeSet::new();
        for (name, kind, help) in FAMILIES {
            assert!(seen.insert(*name), "{name} twice");
            assert!(
                name.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
            );
            assert!(matches!(*kind, "gauge" | "counter"));
            assert_eq!(name.ends_with("_total"), *kind == "counter", "{name}");
            assert!(!help.contains('\n'));
        }
    }

    #[test]
    fn compose_dependencies_and_finished_tasks() {
        let list = json!([
            {"Id": "a1", "Names": ["/lockheed-synapse"], "Image": "synapse:1.142@sha256:01", "State": "running",
             "Status": "Up 3 hours", "Labels": {"com.docker.compose.project": "matrix",
                "com.docker.compose.service": "synapse",
                "com.docker.compose.depends_on": "postgres:service_healthy:false,droits:service_completed_successfully:true"}},
            {"Id": "b2", "Names": ["/lockheed-matrix-droits"], "Image": "alpine:3", "State": "exited",
             "Status": "Exited (0) 3 hours ago", "Labels": {"com.docker.compose.project": "matrix",
                "com.docker.compose.service": "droits"}},
            {"Id": "c3", "Names": ["/tombe"], "Image": "x", "State": "exited", "Status": "Exited (137) 1 minute ago",
             "Labels": {}},
            {"Id": "d4", "Names": ["/neuf"], "Image": "x", "State": "created", "Status": "Created", "Labels": {}}
        ]);
        let mut page = Page::default();
        add_compose(&mut page, &list);
        let got = lines(page);
        for want in [
            r#"container_compose_depends_on{name="lockheed-synapse",compose_project="matrix",compose_service="synapse",depends_on="postgres",condition="service_healthy"} 1"#,
            r#"container_compose_depends_on{name="lockheed-synapse",compose_project="matrix",compose_service="synapse",depends_on="droits",condition="service_completed_successfully"} 1"#,
            r#"container_exit_code{name="lockheed-matrix-droits",image="alpine:3",compose_project="matrix",compose_service="droits"} 0"#,
            r#"container_exit_code{name="tombe",image="x"} 137"#,
        ] {
            assert!(got.iter().any(|l| l == want), "missing {want}\n{got:#?}");
        }
        assert!(!got.iter().any(|l| l.contains("neuf")));
        assert_eq!(exit_code("Exited (2) 5 seconds ago"), Some(2));
        assert_eq!(exit_code("Up 2 hours"), None);
    }

    #[test]
    fn container_list() {
        let list = json!([
            {"Id": "a1", "Names": ["/shop-web-1"], "Image": "nginx:1.27@sha256:0123", "State": "running",
             "Created": 1764190000,
             "Labels": {"com.docker.compose.project": "shop", "com.docker.compose.service": "web"},
             "HostConfig": {"NetworkMode": "shop_default"}},
            {"Id": "b2", "Names": ["/api.1.xyz"], "Image": "api:2", "State": "running",
             "Labels": {"com.docker.swarm.service.name": "api", "com.docker.stack.namespace": "prod"},
             "HostConfig": {"NetworkMode": "container:a1"}},
            {"Id": "c3", "Names": ["/old"], "Image": "x", "State": "exited", "Labels": {}}
        ]);
        let found = running(&list);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].image, "nginx:1.27");
        assert_eq!(found[0].compose_project, "shop");
        assert!(found[0].own_network);
        assert_eq!(found[0].created, Some(1_764_190_000));
        assert_eq!(found[1].created, None);
        assert_eq!(found[1].name, "api.1.xyz");
        assert_eq!(found[1].swarm_stack, "prod");
        assert!(!found[1].own_network);
    }

    #[test]
    fn cgroup_v2_statistics_under_cadvisor_names() {
        let stats = json!({
            "read": "2026-11-26T22:00:00.5Z",
            "cpu_stats": {"cpu_usage": {"total_usage": 2_500_000_000u64, "usage_in_usermode": 1_500_000_000u64,
                "usage_in_kernelmode": 1_000_000_000u64}, "throttling_data": {"throttled_time": 250_000_000u64}},
            "memory_stats": {"usage": 1000, "limit": 4000,
                "stats": {"anon": 600, "file": 300, "inactive_file": 200}},
            "pids_stats": {"current": 12, "limit": 256},
            "blkio_stats": {"io_service_bytes_recursive": [
                {"major": 8, "minor": 0, "op": "read", "value": 10}, {"major": 8, "minor": 16, "op": "read", "value": 5},
                {"major": 8, "minor": 0, "op": "write", "value": 7}]},
            "networks": {"eth0": {"rx_bytes": 111, "tx_bytes": 222, "rx_errors": 0, "tx_errors": 1}}
        });
        let mut page = Page::default();
        let started = Container {
            created: Some(1_764_190_000),
            ..web()
        };
        assert!(add_container(
            &mut page,
            &started,
            &stats,
            Some(1 << 30),
            1_764_194_400.7
        ));
        let got = lines(page);
        let e = r#"{id="abc",name="shop-web-1",image="nginx:1.27",compose_project="shop",compose_service="web""#;
        for want in [
            format!("container_last_seen{e}}} 1764194400"),
            format!("container_start_time_seconds{e}}} 1764190000"),
            format!("container_cpu_usage_seconds_total{e}}} 2.5"),
            format!("container_cpu_user_seconds_total{e}}} 1.5"),
            format!("container_cpu_system_seconds_total{e}}} 1"),
            format!("container_cpu_cfs_throttled_seconds_total{e}}} 0.25"),
            format!("container_memory_usage_bytes{e}}} 1000"),
            format!("container_memory_working_set_bytes{e}}} 800"),
            format!("container_memory_rss{e}}} 600"),
            format!("container_memory_cache{e}}} 300"),
            format!("container_spec_memory_limit_bytes{e}}} 4000"),
            format!("container_network_receive_bytes_total{e},interface=\"eth0\"}} 111"),
            format!("container_network_transmit_errors_total{e},interface=\"eth0\"}} 1"),
            format!("container_fs_reads_bytes_total{e}}} 15"),
            format!("container_fs_writes_bytes_total{e}}} 7"),
            format!("container_threads{e}}} 12"),
            format!("container_threads_max{e}}} 256"),
            "# TYPE container_cpu_usage_seconds_total counter".to_owned(),
        ] {
            assert!(got.contains(&want), "missing {want}\n{got:#?}");
        }
    }

    #[test]
    fn cgroup_v1_without_limits_and_shared_network() {
        let stats = json!({
            "read": "2026-11-26T22:00:00Z",
            "cpu_stats": {"cpu_usage": {"total_usage": 1_000_000_000u64}},
            "memory_stats": {"usage": 500, "limit": 8000,
                "stats": {"rss": 300, "cache": 150, "total_inactive_file": 100}},
            "pids_stats": {"current": 2, "limit": u64::MAX},
            "blkio_stats": {"io_service_bytes_recursive": [{"op": "Read", "value": 7}, {"op": "Write", "value": 8}]},
            "networks": {"eth0": {"rx_bytes": 1, "tx_bytes": 2}}
        });
        let c = Container {
            own_network: false,
            ..web()
        };
        let mut page = Page::default();
        assert!(add_container(&mut page, &c, &stats, Some(8000), 0.0));
        let text = page.render();
        assert!(text.contains("container_memory_working_set_bytes{id=\"abc\",name=\"shop-web-1\",image=\"nginx:1.27\",compose_project=\"shop\",compose_service=\"web\"} 400"));
        assert!(text.contains("container_memory_rss{") && text.contains("} 300\n"));
        assert!(text.contains("container_spec_memory_limit_bytes{id=\"abc\",name=\"shop-web-1\",image=\"nginx:1.27\",compose_project=\"shop\",compose_service=\"web\"} 0"));
        assert!(text.contains("container_threads_max{id=\"abc\",name=\"shop-web-1\",image=\"nginx:1.27\",compose_project=\"shop\",compose_service=\"web\"} 0"));
        assert!(text.contains("container_fs_reads_bytes_total{") && text.contains("} 7\n"));
        assert!(!text.contains("container_network_"), "{text}");
    }

    #[test]
    fn stopped_container_writes_nothing() {
        let stats =
            json!({"read": "0001-01-01T00:00:00Z", "memory_stats": {}, "cpu_stats": {"cpu_usage": {"total_usage": 0}}});
        let mut page = Page::default();
        assert!(!add_container(&mut page, &web(), &stats, None, 1.0));
        assert!(page.render().is_empty());
    }

    #[test]
    fn label_values_are_escaped() {
        let mut page = Page::default();
        page.add("relay_engine_up", &[("name", "a\"b\\c\nd"), ("empty", "")], 1.0);
        page.add("relay_engine_up", &[], f64::NAN);
        assert_eq!(
            lines(page),
            [
                "# HELP relay_engine_up 1 when the Docker engine answered the container list for this scrape, 0 otherwise.",
                "# TYPE relay_engine_up gauge",
                r#"relay_engine_up{name="a\"b\\c\nd"} 1"#,
            ]
        );
    }
}
