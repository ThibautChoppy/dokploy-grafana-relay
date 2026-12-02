# Changelog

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
