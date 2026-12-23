# syntax=docker/dockerfile:1

# ---- Shared runtime base ----
FROM debian:trixie-slim AS runtime-base

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    && rm -rf /var/lib/apt/lists/*

ENV MCP_BIND=0.0.0.0:8080 \
    MCP_OAUTH_ENABLED=true \
    MCP_OAUTH_STATE_FILE=/var/lib/sandbox-mcp/oauth-state.json

# Keeps OAuth logins across container recreation.
VOLUME ["/var/lib/sandbox-mcp"]

EXPOSE 8080

ENTRYPOINT ["/usr/local/bin/sandbox-mcp"]

# ---- CI fast-path stage (uses natively built binary from runner) ----
FROM runtime-base AS runtime-prebuilt
ARG TARGETARCH
COPY --chmod=0755 dist/${TARGETARCH}/sandbox-mcp /usr/local/bin/sandbox-mcp

# ---- Builder stage (self-contained local docker build) ----
FROM rust:trixie AS builder
WORKDIR /build

# Cache dependencies first
COPY Cargo.toml Cargo.lock ./
RUN mkdir -p src && echo "fn main() {}" > src/main.rs
RUN --mount=type=cache,id=cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=cargo-git,target=/usr/local/cargo/git \
    cargo build --release --locked || cargo build --release

# Build actual binary (clear dummy stub binary/deps/fingerprint and refresh mtime)
COPY src ./src
RUN --mount=type=cache,id=cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=cargo-git,target=/usr/local/cargo/git \
    rm -rf target/release/sandbox-mcp \
           target/release/deps/sandbox_mcp* \
           target/release/.fingerprint/sandbox-mcp* \
    && touch src/main.rs \
    && cargo build --release \
    && test -s target/release/sandbox-mcp

# ---- Default runtime stage (zero Node.js / Python / Docker CLI required) ----
FROM runtime-base AS runtime
COPY --from=builder /build/target/release/sandbox-mcp /usr/local/bin/sandbox-mcp
