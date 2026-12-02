//! The Swarm as a manager sees it: nodes, services and tasks, read with `GET /nodes`, `GET /services?status=true`
//! and `GET /tasks`, and written as `swarm_*` series next to the container ones.
//!
//! A manager answers for every node of the swarm, so one relay on the manager shows a task that runs, fails or
//! cannot be placed on any node, with the engine's own error message. Only names, states, counts, timestamps and
//! error messages are read. The `Spec` of a service or a task holds its environment variables, so nothing is read
//! from it beyond a service's name, mode and stack label, and a task's template is never looked at.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::metrics::Page;

/// Tasks that failed or carry an error, newest first, written to one page.
const MAX_ERRORS: usize = 20;
/// Longest error message kept in a label, in characters.
const MAX_ERROR_CHARS: usize = 200;
/// Characters kept from the start of a long message; the rest of the budget is the end of it.
const HEAD_CHARS: usize = 70;
/// Characters of a task identifier kept in a label (the length `docker service ps` shows).
const TASK_ID_CHARS: usize = 12;

/// Whether `GET /info` says this node is a manager of an active swarm, so that it can answer swarm reads.
pub fn is_manager(info: &Value) -> bool {
    info["Swarm"]["ControlAvailable"].as_bool().unwrap_or(false)
}

/// Writes the swarm series for one scrape from the three documents a manager returns.
pub fn add(page: &mut Page, nodes: &Value, services: &Value, tasks: &Value) {
    let hosts = add_nodes(page, nodes);
    let names = add_services(page, services);
    add_tasks(page, tasks, &names, &hosts);
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn list(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

/// One `swarm_node_up` per node, by host name. Returns the host name of every node identifier.
fn add_nodes(page: &mut Page, nodes: &Value) -> BTreeMap<String, String> {
    let mut hosts = BTreeMap::new();
    let mut found: Vec<(String, &Value)> = Vec::new();
    for node in list(nodes) {
        let host = match text(&node["Description"]["Hostname"]) {
            "" => text(&node["ID"]).to_owned(),
            host => host.to_owned(),
        };
        hosts.insert(text(&node["ID"]).to_owned(), host.clone());
        found.push((host, node));
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    for (host, node) in found {
        let state = text(&node["Status"]["State"]);
        page.add(
            "swarm_node_up",
            &[
                ("node", &host),
                ("role", text(&node["Spec"]["Role"])),
                ("availability", text(&node["Spec"]["Availability"])),
                ("state", state),
            ],
            if state == "ready" { 1.0 } else { 0.0 },
        );
    }
    hosts
}

/// The mode of a service: the key present in `Spec.Mode`.
fn mode(spec_mode: &Value) -> &'static str {
    [
        ("Replicated", "replicated"),
        ("Global", "global"),
        ("ReplicatedJob", "replicated-job"),
        ("GlobalJob", "global-job"),
    ]
    .into_iter()
    .find(|(key, _)| !spec_mode[*key].is_null())
    .map_or("", |(_, name)| name)
}

/// Replica counts and update state per service, by name. Returns the name of every service identifier.
fn add_services(page: &mut Page, services: &Value) -> BTreeMap<String, String> {
    let mut names = BTreeMap::new();
    let mut found: Vec<(String, &Value)> = Vec::new();
    for service in list(services) {
        let name = text(&service["Spec"]["Name"]).to_owned();
        names.insert(text(&service["ID"]).to_owned(), name.clone());
        found.push((name, service));
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, service) in found {
        let stack = text(&service["Spec"]["Labels"]["com.docker.stack.namespace"]);
        let labels = [
            ("swarm_service", name.as_str()),
            ("swarm_stack", stack),
            ("mode", mode(&service["Spec"]["Mode"])),
        ];
        let status = &service["ServiceStatus"];
        page.add_some(
            "swarm_service_tasks_desired",
            &labels,
            status["DesiredTasks"].as_u64().map(|n| n as f64),
        );
        page.add_some(
            "swarm_service_tasks_running",
            &labels,
            status["RunningTasks"].as_u64().map(|n| n as f64),
        );
        let update = text(&service["UpdateStatus"]["State"]);
        if !update.is_empty() {
            page.add(
                "swarm_service_update_state",
                &[("swarm_service", &name), ("swarm_stack", stack), ("state", update)],
                1.0,
            );
        }
    }
    names
}

/// A task that failed, was rejected or lost, or carries an error message.
struct Failed {
    at: f64,
    service: String,
    node: String,
    slot: String,
    task: String,
    state: String,
    desired: String,
    error: String,
    exit_code: String,
}

fn add_tasks(page: &mut Page, tasks: &Value, names: &BTreeMap<String, String>, hosts: &BTreeMap<String, String>) {
    let mut counts: BTreeMap<(String, String, String, String), u32> = BTreeMap::new();
    let mut failed: Vec<Failed> = Vec::new();
    for task in list(tasks) {
        let service = names.get(text(&task["ServiceID"])).cloned().unwrap_or_default();
        let node = hosts.get(text(&task["NodeID"])).cloned().unwrap_or_default();
        let status = &task["Status"];
        let (state, desired) = (text(&status["State"]), text(&task["DesiredState"]));
        *counts
            .entry((service.clone(), node.clone(), state.to_owned(), desired.to_owned()))
            .or_default() += 1;
        let message = match (text(&status["Err"]), state) {
            ("", "failed" | "rejected" | "orphaned") => text(&status["Message"]),
            (err, _) => err,
        };
        if message.is_empty() && !matches!(state, "failed" | "rejected" | "orphaned") {
            continue;
        }
        failed.push(Failed {
            at: unix_seconds(text(&status["Timestamp"]))
                .or_else(|| unix_seconds(text(&task["UpdatedAt"])))
                .unwrap_or_default(),
            service,
            node,
            slot: task["Slot"].as_u64().map(|n| n.to_string()).unwrap_or_default(),
            task: text(&task["ID"]).chars().take(TASK_ID_CHARS).collect(),
            state: state.to_owned(),
            desired: desired.to_owned(),
            error: clean(message),
            exit_code: status["ContainerStatus"]["ExitCode"]
                .as_i64()
                .map(|n| n.to_string())
                .unwrap_or_default(),
        });
    }
    for ((service, node, state, desired), count) in &counts {
        page.add(
            "swarm_tasks",
            &[
                ("swarm_service", service),
                ("node", node),
                ("state", state),
                ("desired_state", desired),
            ],
            f64::from(*count),
        );
    }
    // Newest first; ties keep a stable order.
    failed.sort_by(|a, b| b.at.total_cmp(&a.at).then_with(|| a.task.cmp(&b.task)));
    for task in failed.iter().take(MAX_ERRORS) {
        page.add(
            "swarm_task_error_timestamp_seconds",
            &[
                ("swarm_service", &task.service),
                ("node", &task.node),
                ("slot", &task.slot),
                ("task", &task.task),
                ("state", &task.state),
                ("desired_state", &task.desired),
                ("exit_code", &task.exit_code),
                ("error", &task.error),
            ],
            task.at,
        );
    }
}

/// A message on one line, without control characters, cut to [`MAX_ERROR_CHARS`] characters. The engine puts the cause
/// last ("failed to extract layer (…) to overlayfs as …: no space left on device"), so a long message keeps its
/// beginning (what was attempted) and its end (why it failed), joined by `…`.
fn clean(message: &str) -> String {
    let flat: Vec<char> = message
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if flat.len() <= MAX_ERROR_CHARS {
        return flat.into_iter().collect();
    }
    let tail = MAX_ERROR_CHARS - HEAD_CHARS - 1;
    let mut cut: String = flat[..HEAD_CHARS].iter().collect();
    cut.push('…');
    cut.extend(&flat[flat.len() - tail..]);
    cut
}

/// Days since 1970-01-01 of a proleptic Gregorian date.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Unix seconds of an RFC 3339 timestamp (`2026-12-02T21:55:01.123456789Z`, or with a numeric offset). The engine's
/// "unset" value, `0001-01-01T00:00:00Z`, and anything malformed give `None`.
fn unix_seconds(timestamp: &str) -> Option<f64> {
    let (date, rest) = timestamp.split_once('T')?;
    let mut parts = date.splitn(3, '-');
    let year: i64 = parts.next()?.parse().ok()?;
    let month: i64 = parts.next()?.parse().ok()?;
    let day: i64 = parts.next()?.parse().ok()?;
    let (clock, offset) = match rest.strip_suffix('Z') {
        Some(clock) => (clock, 0),
        None => {
            let (clock, zone) = rest.split_at(rest.rfind(['+', '-'])?);
            let sign = if zone.starts_with('-') { -1 } else { 1 };
            let (hours, minutes) = zone[1..].split_once(':')?;
            (
                clock,
                sign * (hours.parse::<i64>().ok()? * 3600 + minutes.parse::<i64>().ok()? * 60),
            )
        }
    };
    let (whole, fraction) = clock.split_once('.').unwrap_or((clock, "0"));
    if fraction.is_empty() || !fraction.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let mut clock = whole.splitn(3, ':');
    let hour: i64 = clock.next()?.parse().ok()?;
    let minute: i64 = clock.next()?.parse().ok()?;
    let second: i64 = clock.next()?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let seconds = days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second - offset;
    let value = seconds as f64 + format!("0.{fraction}").parse::<f64>().ok()?;
    (value > 0.0).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn lines(nodes: &Value, services: &Value, tasks: &Value) -> Vec<String> {
        let mut page = Page::default();
        add(&mut page, nodes, services, tasks);
        page.render().lines().map(str::to_owned).collect()
    }

    fn nodes() -> Value {
        json!([
            {"ID": "n2", "Description": {"Hostname": "inference"}, "Spec": {"Role": "worker", "Availability": "active"},
             "Status": {"State": "ready", "Addr": "192.168.26.54"}},
            {"ID": "n1", "Description": {"Hostname": "dokploy"}, "Spec": {"Role": "manager", "Availability": "active"},
             "Status": {"State": "ready"}, "ManagerStatus": {"Leader": true, "Reachability": "reachable"}},
            {"ID": "n3", "Description": {"Hostname": "spare"}, "Spec": {"Role": "worker", "Availability": "drain"},
             "Status": {"State": "down"}}
        ])
    }

    fn services() -> Value {
        json!([{
            "ID": "s1",
            "Spec": {
                "Name": "engine_moteur",
                "Labels": {"com.docker.stack.namespace": "engine"},
                "Mode": {"Replicated": {"Replicas": 1}},
                "TaskTemplate": {"ContainerSpec": {"Env": ["API_KEY=hunter2", "TOKEN=s3cret"]}}
            },
            "UpdateStatus": {"State": "completed", "Message": "update completed"},
            "ServiceStatus": {"RunningTasks": 1, "DesiredTasks": 1, "CompletedTasks": 0}
        }])
    }

    fn tasks() -> Value {
        json!([
            {"ID": "t3aaaaaaaaaaaaaaaaaaaaaaa", "ServiceID": "s1", "NodeID": "n2", "Slot": 1, "DesiredState": "running",
             "Status": {"Timestamp": "2026-12-02T21:23:40.5Z", "State": "running", "Message": "started"},
             "Spec": {"ContainerSpec": {"Env": ["API_KEY=hunter2"]}}},
            {"ID": "t2bbbbbbbbbbbbbbbbbbbbbbb", "ServiceID": "s1", "NodeID": "n2", "Slot": 1, "DesiredState": "shutdown",
             "Status": {"Timestamp": "2026-12-02T21:23:30Z", "State": "shutdown", "Message": "shutdown"}},
            {"ID": "t1ccccccccccccccccccccccc", "ServiceID": "s1", "NodeID": "n2", "Slot": 1, "DesiredState": "shutdown",
             "Status": {"Timestamp": "2026-12-02T20:50:00Z", "State": "failed", "Message": "started",
                        "Err": "task: non-zero exit (1)\nsee logs", "ContainerStatus": {"ExitCode": 1}}},
            {"ID": "t0ddddddddddddddddddddddd", "ServiceID": "s1", "Slot": 2, "DesiredState": "running",
             "Status": {"Timestamp": "2026-12-02T21:00:00Z", "State": "pending",
                        "Err": "no suitable node (scheduling constraints not satisfied on 2 nodes)"}}
        ])
    }

    #[test]
    fn nodes_services_and_task_counts() {
        let page = lines(&nodes(), &services(), &tasks());
        for expected in [
            r#"swarm_node_up{node="dokploy",role="manager",availability="active",state="ready"} 1"#,
            r#"swarm_node_up{node="inference",role="worker",availability="active",state="ready"} 1"#,
            r#"swarm_node_up{node="spare",role="worker",availability="drain",state="down"} 0"#,
            r#"swarm_service_tasks_desired{swarm_service="engine_moteur",swarm_stack="engine",mode="replicated"} 1"#,
            r#"swarm_service_tasks_running{swarm_service="engine_moteur",swarm_stack="engine",mode="replicated"} 1"#,
            r#"swarm_service_update_state{swarm_service="engine_moteur",swarm_stack="engine",state="completed"} 1"#,
            r#"swarm_tasks{swarm_service="engine_moteur",node="inference",state="running",desired_state="running"} 1"#,
            r#"swarm_tasks{swarm_service="engine_moteur",node="inference",state="failed",desired_state="shutdown"} 1"#,
            r#"swarm_tasks{swarm_service="engine_moteur",state="pending",desired_state="running"} 1"#,
        ] {
            assert!(page.iter().any(|l| l == expected), "{expected}\n{}", page.join("\n"));
        }
    }

    #[test]
    fn failed_and_unplaced_tasks_carry_their_message_newest_first() {
        let page = lines(&nodes(), &services(), &tasks());
        let errors: Vec<&String> = page
            .iter()
            .filter(|l| l.starts_with("swarm_task_error_timestamp_seconds{"))
            .collect();
        assert_eq!(errors.len(), 2, "{errors:?}");
        // 21:00:00 (pending, unplaced) is newer than 20:50:00 (failed).
        assert_eq!(
            errors[0],
            r#"swarm_task_error_timestamp_seconds{swarm_service="engine_moteur",slot="2",task="t0dddddddddd",state="pending",desired_state="running",error="no suitable node (scheduling constraints not satisfied on 2 nodes)"} 1796245200"#
        );
        assert_eq!(
            errors[1],
            r#"swarm_task_error_timestamp_seconds{swarm_service="engine_moteur",node="inference",slot="1",task="t1cccccccccc",state="failed",desired_state="shutdown",exit_code="1",error="task: non-zero exit (1) see logs"} 1796244600"#
        );
    }

    #[test]
    fn a_running_task_without_error_is_not_an_error() {
        let page = lines(&nodes(), &services(), &tasks()).join("\n");
        assert!(!page.contains("t3aaaaaaaaaa"), "{page}");
        assert!(!page.contains("t2bbbbbbbbbb"), "{page}");
    }

    #[test]
    fn environment_variables_never_reach_the_page() {
        let page = lines(&nodes(), &services(), &tasks()).join("\n");
        for secret in ["hunter2", "s3cret", "API_KEY", "TOKEN"] {
            assert!(!page.contains(secret), "{secret}\n{page}");
        }
    }

    #[test]
    fn at_most_twenty_errors_are_kept() {
        let many: Vec<Value> = (0..30)
            .map(|i| {
                json!({"ID": format!("task{i:02}xxxxxxxxxxxx"), "ServiceID": "s1", "NodeID": "n2", "Slot": 1,
                       "DesiredState": "shutdown",
                       "Status": {"Timestamp": format!("2026-12-02T20:00:{i:02}Z"), "State": "failed", "Err": "boom"}})
            })
            .collect();
        let page = lines(&nodes(), &services(), &Value::Array(many));
        let errors: Vec<&String> = page
            .iter()
            .filter(|l| l.starts_with("swarm_task_error_timestamp_seconds{"))
            .collect();
        assert_eq!(errors.len(), MAX_ERRORS);
        assert!(errors[0].contains("task29xxxxxx"), "{}", errors[0]);
    }

    #[test]
    fn empty_swarm_writes_nothing() {
        assert!(lines(&json!([]), &json!([]), &json!([])).is_empty());
        assert!(lines(&Value::Null, &Value::Null, &Value::Null).is_empty());
    }

    #[test]
    fn manager_detection() {
        assert!(is_manager(
            &json!({"Swarm": {"LocalNodeState": "active", "ControlAvailable": true}})
        ));
        assert!(!is_manager(
            &json!({"Swarm": {"LocalNodeState": "active", "ControlAvailable": false}})
        ));
        assert!(!is_manager(&json!({"Swarm": {"LocalNodeState": "inactive"}})));
        assert!(!is_manager(&json!({})));
    }

    #[test]
    fn service_modes() {
        assert_eq!(mode(&json!({"Replicated": {"Replicas": 2}})), "replicated");
        assert_eq!(mode(&json!({"Global": {}})), "global");
        assert_eq!(mode(&json!({"ReplicatedJob": {}})), "replicated-job");
        assert_eq!(mode(&json!({"GlobalJob": {}})), "global-job");
        assert_eq!(mode(&json!({})), "");
    }

    #[test]
    fn messages_are_one_short_line() {
        assert_eq!(clean("a\n\tb \r\n  c"), "a b c");
        assert_eq!(clean("x\u{7}y"), "x y");
        let long = "é".repeat(500);
        let cut = clean(&long);
        assert_eq!(cut.chars().count(), MAX_ERROR_CHARS);
        assert_eq!(cut.chars().nth(HEAD_CHARS), Some('…'));
        assert_eq!(clean(&"a".repeat(MAX_ERROR_CHARS)).chars().count(), MAX_ERROR_CHARS);
    }

    #[test]
    fn long_messages_keep_their_cause() {
        let message = format!(
            "failed to extract layer {} to overlayfs: write /var/lib/x: no space left on device",
            "a".repeat(400)
        );
        let cut = clean(&message);
        assert_eq!(cut.chars().count(), MAX_ERROR_CHARS);
        assert!(cut.starts_with("failed to extract layer a"), "{cut}");
        assert!(cut.ends_with("write /var/lib/x: no space left on device"), "{cut}");
    }

    #[test]
    fn timestamps() {
        assert_eq!(unix_seconds("1970-01-01T00:00:01Z"), Some(1.0));
        assert_eq!(unix_seconds("2026-12-02T21:55:01Z"), Some(1_796_248_501.0));
        assert_eq!(unix_seconds("2026-12-02T21:55:01.5Z"), Some(1_796_248_501.5));
        assert_eq!(unix_seconds("2026-12-02T22:55:01+01:00"), Some(1_796_248_501.0));
        assert_eq!(unix_seconds("2026-12-02T16:55:01-05:00"), Some(1_796_248_501.0));
        assert_eq!(unix_seconds("2024-02-29T12:00:00Z"), Some(1_709_208_000.0));
        let nanos = unix_seconds("2024-02-29T12:00:00.123456789Z").expect("nanoseconds");
        assert!((nanos - 1_709_208_000.123_456_8).abs() < 1e-3, "{nanos}");
        // Unset, malformed or impossible.
        for bad in [
            "0001-01-01T00:00:00Z",
            "",
            "yesterday",
            "2026-13-02T00:00:00Z",
            "2026-12-02T25:00:00Z",
            "2026-12-02T21:55:01.Z",
            "2026-12-02T21:55:01.5x",
        ] {
            assert_eq!(unix_seconds(bad), None, "{bad}");
        }
    }
}
