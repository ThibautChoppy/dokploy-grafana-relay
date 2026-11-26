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
- **Labelled for Dokploy.** Every series carries `compose_project` and `compose_service` (a Dokploy Compose
  service's app name), or `swarm_service` and `swarm_stack` (a Dokploy Application), plus `name`, `image` and `id`.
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

On a multi-node Swarm, run one relay per node: each one sees only its own node's containers.

## Configuration

The relay reads its environment:

| Variable | Default | Meaning |
| --- | --- | --- |
| `RELAY_DOCKER_HOST` | `DOCKER_HOST`, then `unix:///var/run/docker.sock` | Docker API to read: `tcp://host:port` or `unix:///path` |
| `RELAY_LISTEN` | `0.0.0.0:9338` | Address to serve on |
| `RELAY_TOKEN_FILE` | unset | File holding a bearer token (16 characters or more); `/metrics` then requires `Authorization: Bearer <token>` |
| `RELAY_CONCURRENCY` | `4` | Container statistics read at the same time |
| `RELAY_DEADLINE_SECONDS` | `10` | A page is answered within this delay, with what was read by then; keep it under the scrape timeout |
| `RELAY_CACHE_SECONDS` | `5` | A page is served again for this long, so several scrapers do not double the load |

Routes: `GET /metrics`, `GET /healthz` (always 200 while the process runs). The image has no shell, so its health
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
| `machine_cpu_cores`, `machine_memory_bytes` | gauge | The host, as Docker sees it |
| `relay_engine_up` | gauge | 1 when Docker answered at this scrape |
| `relay_containers_unread` | gauge | Running containers not read in time; expected 0 |
| `relay_collect_duration_seconds`, `relay_build_info` | gauge | The relay itself |

Both cgroup v1 and v2 hosts are supported.

## Security notes

- The proxy accepts connections from the `relay` service only, on a private `internal` network with no route out.
- Its allowlist is the single `-allowGET` line of [`compose.yaml`](compose.yaml). Container statistics and the
  container list reveal container names, images and labels to whoever can read `/metrics`: keep the metrics network
  private, or set `RELAY_TOKEN_FILE`.
- The socket proxy is [wollomatic/socket-proxy](https://github.com/wollomatic/socket-proxy), pinned by digest.

## Build

```sh
cargo test
cargo build --release
docker build -t dokploy-grafana-relay .
```

## License

[MIT](LICENSE).
