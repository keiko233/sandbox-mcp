# syntax=docker/dockerfile:1
# General-purpose Debian Trixie dev sandbox (Node.js 26 + pnpm + Python 3 + uv + build tools)
FROM node:26-trixie-slim

ENV DEBIAN_FRONTEND=noninteractive

# Install uv & uvx from the official image
COPY --from=ghcr.io/astral-sh/uv:latest /uv /uvx /usr/local/bin/

RUN apt-get update && apt-get install -y --no-install-recommends \
    bash \
    build-essential \
    ca-certificates \
    coreutils \
    curl \
    fd-find \
    git \
    jq \
    less \
    openssh-client \
    pkg-config \
    procps \
    python3 \
    python3-pip \
    python3-venv \
    ripgrep \
    tar \
    tmux \
    unzip \
    wget \
    xz-utils \
    zip \
    && ln -sf "$(command -v fdfind)" /usr/local/bin/fd \
    && rm -rf /var/lib/apt/lists/*

ENV PNPM_HOME=/usr/local/share/pnpm \
    PATH=/usr/local/share/pnpm:$PATH \
    UV_CACHE_DIR=/tmp/uv-cache

RUN mkdir -p "$PNPM_HOME" && npm install -g pnpm@latest && npm cache clean --force

RUN mkdir -p /workspace
WORKDIR /workspace

CMD ["sleep", "infinity"]
