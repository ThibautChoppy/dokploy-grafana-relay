# syntax=docker/dockerfile:1
# Static musl binary on an empty image: no shell, no package manager, nothing to patch but the binary itself.
FROM rust:1.99.1-alpine3.22@sha256:9a744dc47d1ac2a7d17fc3cedfc8b4928b1696dfcba3274ab25bfb40988a9ff0 AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked && cp target/release/dokploy-grafana-relay /relay

FROM scratch
COPY --from=build /relay /dokploy-grafana-relay
USER 65534:65534
EXPOSE 9338
HEALTHCHECK --interval=30s --timeout=5s --start-period=5s CMD ["/dokploy-grafana-relay", "healthcheck"]
ENTRYPOINT ["/dokploy-grafana-relay"]
