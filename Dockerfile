# syntax=docker/dockerfile:1

# ---- Builder stage ----
FROM rust:1.88-bookworm AS builder
WORKDIR /build

# Cache dependencies first
COPY Cargo.toml ./
RUN mkdir -p src && echo "fn main() {}" > src/main.rs
RUN cargo build --release || true

# Build actual binary
COPY src ./src
RUN rm -rf target/release/deps/sandbox_mcp* && cargo build --release

# ---- Runtime stage (zero Node.js / Python / Docker CLI required) ----
FROM debian:bookworm-slim AS runtime

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /build/target/release/sandbox-mcp /usr/local/bin/sandbox-mcp

ENV MCP_BIND=0.0.0.0:8080 \
    MCP_OAUTH_ENABLED=true

EXPOSE 8080

ENTRYPOINT ["/usr/local/bin/sandbox-mcp"]
