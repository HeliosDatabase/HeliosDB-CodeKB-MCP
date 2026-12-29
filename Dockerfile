# syntax=docker/dockerfile:1
#
# Multi-stage source build for heliosdb-codekb-mcp.
# Uses rust:1-trixie so static ort-sys prebuilts link against glibc >= 2.38.

FROM rust:1-trixie AS builder

WORKDIR /build

RUN apt-get update && apt-get install -y --no-install-recommends \
        cmake \
        clang \
        libclang-dev \
        pkg-config \
        libssl-dev \
        g++ \
    && rm -rf /var/lib/apt/lists/*

COPY . .

ENV CXXFLAGS="-include cstdint"
RUN cargo build --release --locked && strip target/release/heliosdb-codekb-mcp

FROM debian:trixie-slim

ARG VERSION=dev
ARG REVISION=unknown
ARG CREATED=unknown

LABEL org.opencontainers.image.title="HeliosDB CodeKB MCP" \
      org.opencontainers.image.description="Local code+docs knowledge-base MCP server powered by HeliosDB-Nano (LSP, GraphRAG, persistent PQ-HNSW vector search)" \
      org.opencontainers.image.source="https://github.com/HeliosDatabase/HeliosDB-CodeKB-MCP" \
      org.opencontainers.image.url="https://www.heliosdb.com/codekb-mcp.html" \
      org.opencontainers.image.vendor="HeliosDB" \
      org.opencontainers.image.licenses="Apache-2.0" \
      org.opencontainers.image.version="${VERSION}" \
      org.opencontainers.image.revision="${REVISION}" \
      org.opencontainers.image.created="${CREATED}" \
      io.modelcontextprotocol.server.name="io.github.HeliosDatabase/heliosdb-codekb-mcp"

RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates \
        curl \
        git \
    && rm -rf /var/lib/apt/lists/*

RUN groupadd -r -g 999 heliosdb \
    && useradd -r -u 999 -g heliosdb -d /data -s /usr/sbin/nologin heliosdb \
    && mkdir -p /data/config /data/kb /data/cache/models /data/xdg-data /workspace \
    && chown -R heliosdb:heliosdb /data /workspace

COPY --from=builder --chmod=755 /build/target/release/heliosdb-codekb-mcp /usr/local/bin/heliosdb-codekb-mcp
COPY --chmod=755 docker/docker-entrypoint.sh /usr/local/bin/docker-entrypoint.sh

USER heliosdb
WORKDIR /workspace
VOLUME ["/data"]

ENV XDG_CONFIG_HOME=/data/config \
    XDG_DATA_HOME=/data/xdg-data \
    XDG_CACHE_HOME=/data/cache \
    FASTEMBED_CACHE_DIR=/data/cache/models \
    HELIOS_SOURCE=/workspace \
    HELIOS_KB_DIR=/data/kb

EXPOSE 8765

HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
    CMD curl -fsS http://127.0.0.1:8765/info >/dev/null || exit 1

ENTRYPOINT ["docker-entrypoint.sh"]
CMD ["serve", "--http", "0.0.0.0:8765"]
