use clap::Parser;
use std::path::PathBuf;

#[derive(Parser, Debug, Clone)]
#[command(
    name = "sandbox-mcp",
    about = "Single-binary Rust MCP server for managing Docker sandbox containers with OAuth 2.1 support"
)]
pub struct Config {
    /// HTTP bind address
    #[arg(long, env = "MCP_BIND", default_value = "0.0.0.0:8080")]
    pub bind: String,

    /// Public base URL (required for OAuth 2.1 metadata discovery, e.g. https://mcp.example.com)
    #[arg(long, env = "MCP_PUBLIC_URL", default_value = "http://localhost:8080")]
    pub public_url: String,

    /// Default command execution timeout in seconds
    #[arg(long, env = "MCP_TIMEOUT_SECS", default_value_t = 30)]
    pub timeout_secs: u64,

    /// Maximum stdout/stderr/file output bytes returned per tool call
    #[arg(long, env = "MCP_MAX_OUTPUT_BYTES", default_value_t = 65_536)]
    pub max_output_bytes: usize,

    /// Enable built-in OAuth 2.1 Authorization Server (RFC 9728 / RFC 8414 / PKCE S256)
    #[arg(long, env = "MCP_OAUTH_ENABLED", default_value_t = true)]
    pub oauth_enabled: bool,

    /// Admin password required on the OAuth /authorize consent screen (strongly recommended)
    #[arg(long, env = "MCP_OAUTH_PASSWORD")]
    pub oauth_password: Option<String>,

    /// Optional static Bearer token (works alongside OAuth for CLI/automated clients)
    #[arg(long, env = "MCP_BEARER_TOKEN")]
    pub bearer_token: Option<String>,

    /// Access token TTL in seconds
    #[arg(long, env = "MCP_ACCESS_TOKEN_TTL_SECS", default_value_t = 3600)]
    pub access_token_ttl_secs: u64,

    /// Refresh token TTL in seconds
    #[arg(long, env = "MCP_REFRESH_TOKEN_TTL_SECS", default_value_t = 2_592_000)]
    pub refresh_token_ttl_secs: u64,

    /// Docker daemon host URI (e.g. unix:///var/run/docker.sock or tcp://docker-proxy:2375)
    #[arg(long, env = "MCP_DOCKER_HOST")]
    pub docker_host: Option<String>,

    /// Restrict mutating container operations to containers labeled `sandbox-mcp.managed=true`
    #[arg(long, env = "MCP_DOCKER_MANAGED_ONLY", default_value_t = true)]
    pub docker_managed_only: bool,

    /// Image prefix used by built-in sandbox templates (e.g. ghcr.io/keiko233/sandbox-mcp)
    #[arg(
        long,
        env = "SANDBOX_IMAGE_PREFIX",
        default_value = "ghcr.io/keiko233/sandbox-mcp"
    )]
    pub sandbox_image_prefix: String,

    /// Image tag used by built-in sandbox templates
    #[arg(long, env = "SANDBOX_IMAGE_TAG", default_value = "latest")]
    pub sandbox_image_tag: String,

    /// Optional path to a JSON file defining or overriding sandbox templates
    #[arg(long, env = "SANDBOX_TEMPLATES_FILE")]
    pub sandbox_templates_file: Option<PathBuf>,

    /// Default template id when `create_container` is called without `template` or `image`
    #[arg(long, env = "SANDBOX_DEFAULT_TEMPLATE", default_value = "debian-slim")]
    pub sandbox_default_template: String,

    /// Default working directory inside created sandbox containers
    #[arg(long, env = "SANDBOX_DEFAULT_WORKDIR", default_value = "/workspace")]
    pub sandbox_default_workdir: String,

    /// Default Docker network for created sandbox containers
    #[arg(long, env = "SANDBOX_DEFAULT_NETWORK", default_value = "bridge")]
    pub sandbox_default_network: String,

    /// Default memory limit (MB) for created sandbox containers (0 = unlimited)
    #[arg(long, env = "SANDBOX_DEFAULT_MEMORY_MB", default_value_t = 2048)]
    pub sandbox_default_memory_mb: u64,

    /// Default CPU quota for created sandbox containers (0 = unlimited)
    #[arg(long, env = "SANDBOX_DEFAULT_CPUS", default_value_t = 2.0)]
    pub sandbox_default_cpus: f64,

    /// Default PIDs limit for created sandbox containers (0 = unlimited)
    #[arg(long, env = "SANDBOX_DEFAULT_PIDS_LIMIT", default_value_t = 512)]
    pub sandbox_default_pids_limit: i64,

    /// Default auto-remove flag when a created sandbox container stops
    #[arg(long, env = "SANDBOX_DEFAULT_AUTO_REMOVE", default_value_t = false)]
    pub sandbox_default_auto_remove: bool,

    /// Optional base directory on the Docker host allowed for bind mounts
    #[arg(long, env = "SANDBOX_WORKSPACE_HOST_DIR")]
    pub sandbox_workspace_host_dir: Option<String>,
}

impl Config {
    /// Trim whitespace and convert blank optional env values (e.g. `MCP_BEARER_TOKEN=`) to `None`.
    pub fn normalized(mut self) -> Self {
        self.oauth_password = normalize_opt(self.oauth_password);
        self.bearer_token = normalize_opt(self.bearer_token);
        self.docker_host = normalize_opt(self.docker_host);
        self.sandbox_workspace_host_dir = normalize_opt(self.sandbox_workspace_host_dir);
        self.sandbox_image_prefix = self
            .sandbox_image_prefix
            .trim()
            .trim_end_matches('/')
            .to_string();
        self.sandbox_image_tag = self.sandbox_image_tag.trim().to_string();
        self.public_url = self.public_url.trim().trim_end_matches('/').to_string();
        if let Some(p) = &self.sandbox_templates_file
            && p.as_os_str().is_empty()
        {
            self.sandbox_templates_file = None;
        }
        self
    }
}

fn normalize_opt(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalized_strips_blank_env_values() {
        let cfg = Config::parse_from([
            "sandbox-mcp",
            "--oauth-password=",
            "--bearer-token=   ",
            "--docker-host=",
            "--public-url=https://mcp.example.com/",
            "--sandbox-image-prefix=ghcr.io/org/repo/",
        ])
        .normalized();

        assert_eq!(cfg.oauth_password, None);
        assert_eq!(cfg.bearer_token, None);
        assert_eq!(cfg.docker_host, None);
        assert_eq!(cfg.public_url, "https://mcp.example.com");
        assert_eq!(cfg.sandbox_image_prefix, "ghcr.io/org/repo");
    }
}
