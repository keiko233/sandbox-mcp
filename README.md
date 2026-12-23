# sandbox-mcp (Rust)

A lightweight, single-binary Rust MCP server for operating sandbox containers via the Docker Engine API (`bollard`), with:

- **Explicit runtime modes**: `fixed` (`single` or `multi` pre-provisioned targets, no lifecycle mutations) and `dynamic` (full container/image lifecycle management)
- **Mode-aware dynamic tool router**: hides unnecessary tools and omits the `sandbox` parameter in `fixed-single` mode
- **Persistent interactive PTY sessions**: `pty_open`, `pty_write`, `pty_read`, `pty_resize`, `pty_close` (plus `pty_list` in multi/dynamic modes) with ring buffering, ANSI stripping, session limits, idle reaping, and graceful shutdown
- **Persistent `rootfs` volumes (Docker + Compose, `fixed` mode)**: any OCI image can persist installed packages (`apt`, `apk`, etc.), `/etc`, `/usr`, and `/workspace` across container recreations via `init-rootfs.sh` + `pivot_root` (`boot-rootfs.sh`)
- **Least-privilege HAProxy Docker socket proxy**: isolates `sandbox-mcp` from raw `/var/run/docker.sock` and blocks container lifecycle mutations in `fixed` mode
- **Flexible authentication**: built-in **OAuth 2.1** (RFC 9728 / RFC 8414 / PKCE `S256` / DCR), optional static **Bearer token**, and **IP/CIDR allowlist passwordless mode** for intranet environments
- **Kubernetes-ready backend boundary**: backend-agnostic `TargetTransport` and `LifecycleProvider` traits with `SANDBOX_BACKEND=k8s` reserved for future `kube-rs` support

## Runtime Modes & Tool Matrix

| Category | Tools | `dynamic` | `fixed` + `multi` | `fixed` + `single` |
| --- | --- | :---: | :---: | :---: |
| Templates & Images | `list_templates`, `list_images`, `pull_image` | Yes | No | No |
| Lifecycle | `create_sandbox`, `start_sandbox`, `stop_sandbox`, `restart_sandbox`, `remove_sandbox`, `inspect_sandbox`, `sandbox_logs` | Yes | No | No |
| Discovery | `list_sandboxes` | Yes (runtime) | Yes (allowlisted targets + reachability) | No |
| Exec | `exec_command` | Yes (`sandbox`) | Yes (`sandbox`) | Yes (no `sandbox` param) |
| Interactive PTY | `pty_open`, `pty_write`, `pty_read`, `pty_resize`, `pty_close` | Yes (`sandbox`) | Yes (`sandbox`) | Yes (no `sandbox` param) |
| PTY List | `pty_list` | Yes | Yes | No |
| Filesystem | `read_file`, `write_file`, `list_dir` | Yes (`sandbox`) | Yes (`sandbox`) | Yes (no `sandbox` param) |

`read_file` and `write_file` stream raw bytes over `docker exec` with positional arguments (no shell escaping, full `pivot_root` and in-namespace mount compatibility, falling back to the Docker archive API only when `exec` is unavailable on stopped or shell-less containers). `list_dir` supports both GNU and BusyBox/Alpine `ls`. `inspect_sandbox` in `dynamic` mode redacts sensitive environment variables (`PASSWORD`, `TOKEN`, `SECRET`, `API_KEY`, etc.).

## Quick Start

### Fixed mode with persistent `rootfs` (default)

```bash
cp .env.example .env
# Edit MCP_PUBLIC_URL and MCP_OAUTH_PASSWORD (or configure MCP_AUTH_ALLOWLIST_CIDRS for intranet)
docker compose up -d
```

The default [docker-compose.yml](docker-compose.yml) runs:
1. `docker-proxy` (`haproxy:alpine` + [docker/proxy/haproxy-fixed.cfg](docker/proxy/haproxy-fixed.cfg)) on internal `ctrl-net` — only allows `_ping`, `version`, container inspect/exec, exec start/resize/inspect, and archive GET/PUT.
2. `sandbox-dev-init` — runs [docker/rootfs/init-rootfs.sh](docker/rootfs/init-rootfs.sh) once to unpack `SANDBOX_DEV_IMAGE` (any OCI image works) into the `sandbox-dev-rootfs` volume and writes `/.sandbox-rootfs-ready`.
3. `sandbox-dev` — runs [docker/rootfs/boot-rootfs.sh](docker/rootfs/boot-rootfs.sh) with `cap_add: [SYS_ADMIN]` (no `privileged: true`) to `pivot_root` into `sandbox-dev-rootfs` on isolated `sandbox-net`. Because `pivot_root` runs in PID 1's mount namespace, `docker exec` (used by `exec_command`, `pty_*`, `read_file`, `write_file`, and `list_dir`) operates directly on the persistent rootfs.
4. `sandbox-mcp` — connects only to `tcp://docker-proxy:2375` with zero raw Docker socket mount.

To switch to `fixed-multi` or customize targets/PTY/CORS/allowlist settings, copy [config.example.toml](config.example.toml) to `config.toml` and uncomment the volume mount in [docker-compose.yml](docker-compose.yml).

### Dynamic mode

```bash
docker compose -f docker-compose.dynamic.yml up -d
```

Uses [docker/proxy/haproxy-dynamic.cfg](docker/proxy/haproxy-dynamic.cfg) and sets `SANDBOX_MODE=dynamic`.

### Optional: Cloudflare Tunnel

1. Create a Tunnel in the Cloudflare Zero Trust Dashboard and route your public hostname to `http://sandbox-mcp:8080`.
2. Set `MCP_PUBLIC_URL` and `CLOUDFLARE_TUNNEL_TOKEN` in `.env`, then run:
   ```bash
   docker compose --profile tunnel up -d
   ```

## Configuration Precedence

`CLI flags > Environment variables > config.toml > built-in defaults`

`MCP_CONFIG_FILE` defaults to `/etc/sandbox-mcp/config.toml` (silently skipped if absent; fails fast if explicitly set and missing). See [config.example.toml](config.example.toml) and [.env.example](.env.example).

## Authentication & Intranet IP/CIDR Allowlist

- **OAuth 2.1**: enabled by default (`MCP_OAUTH_ENABLED=true`). Set a strong `MCP_OAUTH_PASSWORD` for public deployments.
- **Persistent logins**: registered clients and hashed tokens are saved to `MCP_OAUTH_STATE_FILE` (set by the Docker image; mount `/var/lib/sandbox-mcp` as a volume). Changing `MCP_OAUTH_PASSWORD` revokes all issued tokens.
- **Static Bearer Token**: optional `MCP_BEARER_TOKEN` for CLI/scripted clients.
- **IP/CIDR Allowlist (no-auth intranet mode)**:
  - Set `MCP_AUTH_ALLOWLIST_CIDRS` (or `oauth.allowlist_cidrs` in TOML), e.g. `127.0.0.1/32,10.0.0.0/8,172.16.0.0/12,192.168.0.0/16,::1/128`.
  - **Hybrid mode** (`MCP_AUTH_ALLOWLIST_ONLY=false`, default): allowlisted IPs access `/mcp` without auth; all other IPs must present a valid OAuth 2.1 or Bearer token.
  - **Strict intranet mode** (`MCP_AUTH_ALLOWLIST_ONLY=true`): allowlisted IPs access `/mcp` without auth; all other IPs receive `403 Forbidden` even if they send a token.
  - `MCP_TRUST_PROXY_HEADERS=false` by default; enable **only** behind a trusted reverse proxy that overwrites `X-Forwarded-For` / `X-Real-IP`.

## Built-in Sandbox Templates

Starter templates use standard upstream OCI images (no custom sandbox images are built or pushed to GHCR):

| Template ID | Image |
| --- | --- |
| `debian` | `debian:trixie-slim` |
| `ubuntu` | `ubuntu:24.04` |
| `alpine` | `alpine:3.21` |

Supply `SANDBOX_TEMPLATES_FILE` (JSON) to override or add custom templates, pass any `image` directly in `dynamic` mode, or set any OCI image via `SANDBOX_DEV_IMAGE` / [docker-compose.yml](docker-compose.yml) in `fixed` mode.

## HTTP Endpoints

- Liveness: `GET /healthz` (mode, backend, configured target/template counts)
- Readiness: `GET /readyz` (backend ping and live target reachability in `fixed` mode)
- MCP Streamable HTTP: `POST/GET/DELETE /mcp`
- OAuth 2.1 metadata: `GET /.well-known/oauth-protected-resource`, `GET /.well-known/oauth-authorization-server`
- OAuth 2.1 flow: `POST /oauth/register`, `GET/POST /oauth/authorize`, `POST /oauth/token`

## Security Notes

- Keep `docker-proxy` on an `internal: true` network (`ctrl-net`) unreachable from sandbox containers (`sandbox-net`).
- For even tighter `fixed` mode isolation, tighten the container-name regex in [docker/proxy/haproxy-fixed.cfg](docker/proxy/haproxy-fixed.cfg) to your exact sandbox container name(s).
- `MCP_CORS_ALLOWED_ORIGINS` is empty by default (no wildcard CORS); set explicit origins or `*` only if needed.
- `SANDBOX_BACKEND=k8s` is reserved; the `TargetTransport`/`LifecycleProvider` traits isolate Docker details under `src/backend/docker/` for future `kube-rs` implementation.
