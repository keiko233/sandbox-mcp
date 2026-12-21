# syntax=docker/dockerfile:1
# Rust development sandbox image (based on Debian Bookworm)
FROM rust:bookworm

ENV DEBIAN_FRONTEND=noninteractive

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    git \
    jq \
    libssl-dev \
    pkg-config \
    procps \
    ripgrep \
    && rm -rf /var/lib/apt/lists/*

RUN rustup component add rustfmt clippy

RUN mkdir -p /workspace
WORKDIR /workspace

CMD ["sleep", "infinity"]
