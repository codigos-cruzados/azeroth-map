# syntax=docker/dockerfile:1
# wowmap-import (crates/cli). Build context is the repository root: the Cargo workspace and its tracked Cargo.lock.
FROM rust:1.96.0-slim-trixie@sha256:c37af730be4fd8104cbf9aedbd6ab259e51ca2d5437817a0f8680edf66ac6c28 AS build
RUN apt-get update \
    && apt-get install -y --no-install-recommends g++ \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates/ crates/
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p cli && cp target/release/wowmap-import /wowmap-import

FROM debian:trixie-20261123-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0 AS runtime
# uid 10001 is shared with the router image, so the router reads what this image writes.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates libvulkan1 mesa-vulkan-drivers \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 wowmap \
    && mkdir -p /wow /tiles /cache /logs /data/routing /npcs3d \
    && chown wowmap /tiles /cache /npcs3d
COPY --from=build /wowmap-import /usr/local/bin/wowmap-import
USER wowmap
ENTRYPOINT ["wowmap-import"]
