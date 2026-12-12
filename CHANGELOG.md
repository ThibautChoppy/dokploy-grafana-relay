# Changelog

## 0.5.0 (unreleased)

- `container_compose_depends_on{name, compose_project, compose_service, depends_on, condition}`: one series per
  dependency in the `com.docker.compose.depends_on` label Compose puts on every container, running or stopped.
- `container_exit_code{name, image, compose_project, compose_service}`: the exit code of a stopped container, read
  from the engine's status line. A one-shot task (rights, migration) that finished well shows 0.
- The container list is asked with `all=1` (same single call) so stopped containers are seen; statistics are still
  read for running containers only, and `container_last_seen` keeps its meaning.

## 0.4.0 (unreleased)

- `container_start_time_seconds` (cAdvisor's name): the Unix time the container was created, from the engine's
  `Created` in the container list, so a dashboard can say since when the running version is up. No extra call to
  the engine. A restart in place keeps the creation time; a deploy recreates the container.

## 0.3.1 (unreleased)

- Grafana's data source check (« Save & test ») passes: the instant query `vector(1)+vector(1)` it sends now gets one
  sample worth 2, at the asked `time`, instead of an empty vector that Grafana reported as a failed check. Other metric
  queries still get an empty result.

## 0.3.0

- Service logs on demand, opt-in with `RELAY_LOGS=<names>` on a manager: the read side of Loki's HTTP API under
  `/loki/api/v1/` (`labels`, `label/{name}/values`, `series`, `index/stats`, `query_range`, `query`), so a Grafana
  `loki` data source shows the logs of the named Swarm services, every node included. Labels `service` and `stream`;
  selectors with `=`, `!=`, `=~` (alternatives of exact names) and `!~`; line filters `|=` and `!=`. Nothing is stored;
  only the allowed services are listed or read; a query reads 8 services and 1000 lines at most. Needs
  `GET /services/{id}/logs` in the socket proxy.
- `/loki/api/v1/` requires the bearer token too when `RELAY_TOKEN_FILE` is set.
- Timestamps live in one module, with exact nanoseconds.

## 0.2.1 (unreleased)

- A task error message longer than 200 characters keeps its first 70 and its last 129 characters instead of its first
  199: the engine states the cause last (`… to overlayfs as …: no space left on device`), which the cut used to hide.

## 0.2.0 (unreleased)

- Swarm view, opt-in with `RELAY_SWARM=1` on a manager node: `swarm_node_up`, `swarm_service_tasks_desired`,
  `swarm_service_tasks_running`, `swarm_service_update_state`, `swarm_tasks` and `swarm_task_error_timestamp_seconds`
  (newest 20 failed or unplaced tasks, with the engine's error message), and `relay_swarm_up`. Reads `/nodes`,
  `/services?status=true` and `/tasks` only; environment variables are never read.
- `compose.yaml`: `RELAY_SWARM` and `RELAY_SWARM_ROUTES` (`|nodes|services|tasks`) turn it on, with the proxy allowlist
  widened to match. Off by default.

## 0.1.0 (unreleased)

- First version: read-only Docker statistics under cAdvisor metric names, with Compose and Swarm labels.
- Compose file for Dokploy with a hardened socket proxy that allows three GET requests only.
- Grafana dashboard and Prometheus / VictoriaMetrics scrape examples.
