# dokploy-grafana-relay

Per-container CPU, memory, network and disk metrics for a [Dokploy](https://dokploy.com) host (or any Docker host),
for Prometheus or VictoriaMetrics and Grafana, **without giving anything write access to Docker**.

- **Read-only by construction.** A socket proxy holds the Docker socket, mounted read-only, and lets through three
  `GET` requests only: `/info`, `/containers/json` and `/containers/{id}/stats`. Starting, stopping, `exec` and
  every other request are refused before they reach Docker. The relay itself never sees the socket.
- **No privileges.** No `privileged`, no `/`, `/sys` or `/var/lib/docker` mounts, no added capabilities. Both
  containers run as non-root, read-only, with every capability dropped.
- **cAdvisor names.** `container_cpu_usage_seconds_total`, `container_memory_working_set_bytes`,
  `container_network_receive_bytes_total`… with cAdvisor's units, so existing dashboards and alerts keep working.
- **Compose facts.** The container list is read with `all=1`, once: each container's Compose dependencies and the
  exit code of stopped ones, so a reader can draw the links a Compose file declares and tell a finished one-shot
  task from a fallen service. Statistics are still read for running containers only.
- **Labelled for Dokploy.** Every series carries `compose_project` and `compose_service` (a Dokploy Compose
  service's app name), or `swarm_service` and `swarm_stack` (a Dokploy Application), plus `name`, `image` and `id`.
- **Swarm tasks, opt-in.** On a manager node, `RELAY_SWARM=1` adds the swarm's nodes, services and tasks, with the
  engine's own error message for a task that fails or cannot be placed. A manager reports for every node, so a failure
  on a worker is visible from one relay. Service and task definitions (environment variables included) are never read.
- **Service logs on demand, opt-in.** On a manager, `RELAY_LOGS=<service names>` answers the read side of
  [Loki's HTTP API](https://grafana.com/docs/loki/latest/reference/loki-http-api/), so a Grafana `loki` data source
  shows the logs of the named Swarm services, on every node, as the engine holds them. Nothing is stored and nothing
  else is installed.
- **Small.** One static binary of about 0.5 MB on an empty image, about 1 MB of memory. Runs on a Raspberry Pi.

## Why not cAdvisor?

cAdvisor needs the host's `/`, `/sys` and `/var/lib/docker`, and often `privileged`. That is a lot of trust for a
dashboard. Docker already computes every container's statistics; this project only reads them through a filter
and publishes them under the names Grafana dashboards already know.

## Install on Dokploy

1. **Create Service › Compose**, provider **Git**, this repository, compose path `./compose.yaml`.
2. In **Environment**, set the docker group id of the host. On the host:
   ```sh
   getent group docker | cut -d: -f3
   ```
   ```env
   DOCKER_GID=999
   ```
   If your Prometheus, VictoriaMetrics or Grafana is not on `dokploy-network`, add
   `RELAY_METRICS_NETWORK=<that network>`.
3. **Deploy.** Both containers should turn healthy within a few seconds.
4. Scrape `http://relay:9338/metrics` from that network: see [`examples/prometheus.yml`](examples/prometheus.yml)
   or [`examples/vmagent.yml`](examples/vmagent.yml).
5. In Grafana, **Dashboards › New › Import** and upload [`grafana/dashboard.json`](grafana/dashboard.json), or
   provision it with [`examples/grafana-provisioning.yml`](examples/grafana-provisioning.yml).

No port is published on the host. The relay is reachable only from the metrics network.

Elsewhere than Dokploy, the same `compose.yaml` works with plain Docker Compose: create the network first
(`docker network create dokploy-network`) or point `RELAY_METRICS_NETWORK` at an existing one.

On a multi-node Swarm, run one relay per node: each one sees only its own node's containers. The swarm series
(below) are the exception: a manager reports on every node, so enable them on the manager only.

To enable them, set two variables in the Compose environment: `RELAY_SWARM=1` for the relay, and
`RELAY_SWARM_ROUTES=|nodes|services|tasks` so that the socket proxy lets those three `GET` requests through.

## Service logs on demand

For a Swarm stack that is hard to follow from `docker service logs` on the right node, `RELAY_LOGS` makes the relay a
read-only Loki: Grafana asks, the relay asks the manager's engine (`GET /services/{id}/logs`, which gathers the tasks
of every node), and nothing is kept. Logs are lost with the service, and nothing older than the engine still holds can
be asked for; for history, run Loki or VictoriaLogs instead.

1. Allow the one more request in the socket proxy: add `|services/[a-zA-Z0-9_.-]+/logs` to `RELAY_SWARM_ROUTES`
   (the relay lists the services with `/services`, already allowed there; without `RELAY_SWARM`, add `|services` too).
2. Set `RELAY_LOGS` to the service names that may be read: exact names or prefixes ending in `*`, separated by
   commas (`RELAY_LOGS=mystack_*,other_service`). Nothing else is listed or read. `*` allows every service.
3. **Run this as its own instance, on a network that only Grafana shares.** Logs are more sensitive than metrics:
   whoever reaches the port reads them, and `RELAY_TOKEN_FILE` (also required on `/loki/api/v1/`) is the other lock.
4. In Grafana, add a **Loki** data source whose URL is the relay's (`http://relay:9338`).

Supported: labels `service` and `stream` (`stdout` or `stderr`), `{service="a"}`, `{service=~"a|b"}`, `{service=~".+"}`,
`!=`, `!~` on those labels, and the line filters `|= "text"` and `!= "text"`. Anything else is refused with a message
that says what is not supported: regular expressions beyond alternatives of exact names, parsers (`| json`), label
filters. A metric query (the volume histogram of Explore) answers with no data. A query reads at most 8 services and
returns at most 1000 lines; with a line filter or `direction=forward`, it looks at the last 5000 lines of each service.

The routes: `GET /loki/api/v1/labels`, `…/label/{name}/values`, `…/series`, `…/index/stats`, `…/query_range` and
`…/query`.

## Configuration

The relay reads its environment:

| Variable | Default | Meaning |
| --- | --- | --- |
| `RELAY_DOCKER_HOST` | `DOCKER_HOST`, then `unix:///var/run/docker.sock` | Docker API to read: `tcp://host:port` or `unix:///path` |
| `RELAY_LISTEN` | `0.0.0.0:9338` | Address to serve on |
| `RELAY_TOKEN_FILE` | unset | File holding a bearer token (16 characters or more); `/metrics` then requires `Authorization: Bearer <token>` |
| `RELAY_CONCURRENCY` | `4` | Container statistics read at the same time |
| `RELAY_DEADLINE_SECONDS` | `10` | A page is answered within this delay, with what was read by then; keep it under the scrape timeout |
| `RELAY_SWARM` | off | `1` also reads `/nodes`, `/services` and `/tasks` when the engine is a manager; the socket proxy must allow them |
| `RELAY_LOGS` | off | Comma-separated Swarm service names (or prefixes ending in `*`) whose logs are served at `/loki/api/v1/`, on a manager; the socket proxy must allow `GET /services/{id}/logs` |
| `RELAY_CACHE_SECONDS` | `5` | A page is served again for this long, so several scrapers do not double the load |

Routes: `GET /metrics`, `GET /healthz` (always 200 while the process runs), and `/loki/api/v1/…` when `RELAY_LOGS` is set. The image has no shell, so its health
check is the binary itself: `dokploy-grafana-relay healthcheck`.

## Metrics

| Metric | Type | Meaning |
| --- | --- | --- |
| `container_cpu_usage_seconds_total`, `_user_`, `_system_` | counter | CPU time, seconds |
| `container_cpu_cfs_throttled_seconds_total` | counter | Time held back by the CPU limit, seconds |
| `container_memory_working_set_bytes` | gauge | Memory without reclaimable cache (what `docker stats` shows) |
| `container_memory_usage_bytes`, `_rss`, `_cache` | gauge | Memory with cache, anonymous memory, file cache |
| `container_spec_memory_limit_bytes` | gauge | Memory limit; 0 when unlimited |
| `container_network_{receive,transmit}_{bytes,errors}_total` | counter | Per `interface`; absent for containers without their own network |
| `container_fs_{reads,writes}_bytes_total` | counter | Block device I/O |
| `container_threads`, `container_threads_max` | gauge | Tasks and their limit (0 when unlimited) |
| `container_last_seen` | gauge | Unix time the container was last seen running |
| `container_start_time_seconds` | gauge | Unix time the container was created (engine `Created`); a restart in place keeps it |
| `container_compose_depends_on` | gauge | 1 per Compose dependency of a container, running or stopped: `depends_on` (the service waited for) and `condition` |
| `container_exit_code` | gauge | Exit code of a stopped container (0 after a one-shot task that finished well) |
| `machine_cpu_cores`, `machine_memory_bytes` | gauge | The host, as Docker sees it |
| `relay_engine_up` | gauge | 1 when Docker answered at this scrape |
| `relay_containers_unread` | gauge | Running containers not read in time; expected 0 |
| `relay_collect_duration_seconds`, `relay_build_info` | gauge | The relay itself |
| `relay_swarm_up` | gauge | 1 when the swarm was read at this scrape, 0 when it could not be; written on a manager with `RELAY_SWARM=1` only |
| `swarm_node_up` | gauge | 1 when the node is `ready`; labels `node`, `role`, `availability`, `state` |
| `swarm_service_tasks_desired`, `swarm_service_tasks_running` | gauge | Replicas wanted and running, per `swarm_service`, `swarm_stack`, `mode` |
| `swarm_service_update_state` | gauge | 1 for the state of a service's last update (`updating`, `paused`, `completed`, `rollback_*`) |
| `swarm_tasks` | gauge | Tasks (current and kept history) per `swarm_service`, `node`, `state`, `desired_state` |
| `swarm_task_error_timestamp_seconds` | gauge | Unix time of the latest status of the 20 newest tasks that failed, were rejected or lost, or carry an error; the message is in the `error` label (one line, 200 characters at most: a longer message keeps its start and its end, where the engine states the cause), with `slot`, `task` and `exit_code` |

`swarm_tasks{state="running",desired_state="running"}` below `swarm_service_tasks_desired` means a replica is missing;
`swarm_task_error_timestamp_seconds` says why (for example "no suitable node", "No such image", "non-zero exit (1)").

Both cgroup v1 and v2 hosts are supported.

## Security notes

- The proxy accepts connections from the `relay` service only, on a private `internal` network with no route out.
- Its allowlist is the single `-allowGET` line of [`compose.yaml`](compose.yaml). Container statistics and the
  container list reveal container names, images and labels to whoever can read `/metrics`: keep the metrics network
  private, or set `RELAY_TOKEN_FILE`.
- Allowing `/nodes`, `/services` and `/tasks` lets the relay read service and task definitions, which hold environment
  variables. The relay reads names, states, counts, timestamps and error messages only (a test checks that an
  environment variable never reaches a page), but it is one more reason to keep it unprivileged and without a route out.
- Allowing `/services/{id}/logs` lets the relay read the output of every service. It serves only the services named in
  `RELAY_LOGS`, but a log line can hold anything the service printed: name only services whose logs may be seen by
  whoever reaches the port, and keep that port on a network of its own.
- The socket proxy is [wollomatic/socket-proxy](https://github.com/wollomatic/socket-proxy), pinned by digest.

## Build

```sh
cargo test
cargo build --release
docker build -t dokploy-grafana-relay .
```

## License

[MIT](LICENSE).
