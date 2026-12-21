# syntax=docker/dockerfile:1
# Node.js + pnpm sandbox image (based on Debian Bookworm Slim)
FROM node:22-bookworm-slim

ENV DEBIAN_FRONTEND=noninteractive \
    PNPM_HOME=/usr/local/share/pnpm \
    PATH=/usr/local/share/pnpm:$PATH

RUN apt-get update && apt-get install -y --no-install-recommends \
    bash \
    build-essential \
    ca-certificates \
    curl \
    git \
    jq \
    openssh-client \
    procps \
    python3 \
    ripgrep \
    && rm -rf /var/lib/apt/lists/*

RUN mkdir -p "$PNPM_HOME" && npm install -g pnpm && npm cache clean --force

RUN mkdir -p /workspace
WORKDIR /workspace

CMD ["sleep", "infinity"]
