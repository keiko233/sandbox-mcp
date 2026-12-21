# sandbox-mcp (Rust)

A lightweight, single-binary Rust MCP server that manages multi-environment Docker sandbox containers via the Docker Engine API (`bollard`), with built-in **OAuth 2.1** (RFC 9728 Protected Resource Metadata, RFC 8414 Authorization Server Metadata, PKCE `S256`, Dynamic Client Registration) and optional static Bearer token authentication.

`docker-compose.yml` pulls pre-built multi-arch images published to **GHCR** by GitHub Actions — no local Docker build required. All configuration lives in `.env`, with optional **Cloudflare Tunnel** support for public HTTPS exposure.

## Built-in Sandbox Templates

Images are built by GitHub CI (`linux/amd64` + `linux/arm64`) and pushed to `ghcr.io/keiko233/sandbox-mcp/<variant>:<tag>`:

| Template ID | Description | Preinstalled Tools |
| --- | --- | --- |
| `debian-slim` | Minimal Debian Trixie Slim sandbox | `bash`, `coreutils`, `curl`, `git`, `jq`, `less`, `procps` |
| `debian-dev` | General-purpose Debian Trixie dev sandbox | `node` 26, `pnpm`, `python3`, `uv`/`uvx`, `build-essential`, `git`, `ripgrep`, `fd`, `tmux`, `openssh-client` |
| `node-pnpm` | Node.js 26 + pnpm sandbox | `node` 26, `npm`, `pnpm`, `git`, `curl`, `jq`, `ripgrep`, `build-essential` |
| `python-uv` | Python 3.15 + uv sandbox | `python3.15`, `uv`, `uvx`, `git`, `curl`, `jq`, `ripgrep`, `build-essential` |
| `rust-dev` | Rust stable development sandbox (Debian Trixie) | `rustc`, `cargo`, `rustfmt`, `clippy`, `pkg-config`, `libssl-dev`, `git`, `ripgrep` |

Override the image prefix/tag via `SANDBOX_IMAGE_PREFIX` / `SANDBOX_IMAGE_TAG` in `.env`, or supply a JSON file via `SANDBOX_TEMPLATES_FILE` to override or add custom templates.

## MCP Tools

- **Templates & images**: `list_templates`, `list_images`, `pull_image`
- **Container lifecycle**: `list_containers`, `create_container`, `start_container`, `stop_container`, `restart_container`, `remove_container`, `inspect_container`, `container_logs`
- **In-container operations**: `exec_command`, `read_file`, `write_file`, `list_dir`

`read_file` and `write_file` use the Docker archive API (tar streams) instead of shell escaping.

By default `MCP_DOCKER_MANAGED_ONLY=true` restricts container inspection and mutations to containers labeled `sandbox-mcp.managed=true` to avoid touching unrelated host containers.

## Quick Start

```bash
cp .env.example .env
# Edit MCP_PUBLIC_URL and MCP_OAUTH_PASSWORD in .env
docker compose up -d
```

### Optional: Cloudflare Tunnel

1. Create a Tunnel in the Cloudflare Zero Trust Dashboard and route your public hostname (e.g. `mcp.example.com`) to `http://sandbox-mcp:8080`.
2. Update `.env`:
   ```env
   MCP_PUBLIC_URL=https://mcp.example.com
   CLOUDFLARE_TUNNEL_TOKEN=<your-tunnel-token>
   # Uncomment to start cloudflared automatically with `docker compose up -d`:
   # COMPOSE_PROFILES=tunnel
   ```
3. Start the stack:
   ```bash
   docker compose --profile tunnel up -d
   ```

## GitHub CI & GHCR Publishing

Workflow: [.github/workflows/ci.yml](.github/workflows/ci.yml)

- **Pull requests**: runs `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`, and build-checks the server and all 5 sandbox images (without pushing).
- **Push to `main` or `v*` tags**: builds and pushes multi-arch images to GHCR:
  - `ghcr.io/keiko233/sandbox-mcp:latest`
  - `ghcr.io/keiko233/sandbox-mcp/debian-slim:latest`
  - `ghcr.io/keiko233/sandbox-mcp/debian-dev:latest`
  - `ghcr.io/keiko233/sandbox-mcp/node-pnpm:latest`
  - `ghcr.io/keiko233/sandbox-mcp/python-uv:latest`
  - `ghcr.io/keiko233/sandbox-mcp/rust-dev:latest`

## HTTP Endpoints

- Health check: `GET /healthz` (reports Docker daemon ping status and template count)
- MCP Streamable HTTP: `POST/GET/DELETE /mcp`
- OAuth 2.1 metadata: `GET /.well-known/oauth-protected-resource`, `GET /.well-known/oauth-authorization-server`
- OAuth 2.1 flow: `POST /oauth/register`, `GET/POST /oauth/authorize`, `POST /oauth/token`

## Security Notes

- Always set a strong `MCP_OAUTH_PASSWORD` (or disable OAuth and set a strong `MCP_BEARER_TOKEN`) before exposing publicly.
- Mounting `/var/run/docker.sock` grants high privileges; for stricter isolation use a `docker-socket-proxy` and set `MCP_DOCKER_HOST=tcp://docker-proxy:2375`.
- `MCP_HOST_BIND` defaults to `127.0.0.1` so port `8080` is not exposed directly when using Cloudflare Tunnel.
