use anyhow::{Context, Result, anyhow};
use clap::{CommandFactory, FromArgMatches, Parser, ValueEnum, parser::ValueSource};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

pub const DEFAULT_CONFIG_FILE: &str = "/etc/sandbox-mcp/config.toml";
pub const DEFAULT_MAX_TIMEOUT_SECS: u64 = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedTimeout {
    pub effective_secs: u64,
    pub requested_secs: Option<u64>,
    pub clamped: bool,
}

/// Resolve effective one-shot execution timeout, treating `0` as unset and clamping
/// to `max_secs` (when `max_secs > 0`) so responses complete before ~60s MCP RPC limits.
pub fn resolve_exec_timeout(
    default_secs: u64,
    max_secs: u64,
    requested: Option<u64>,
) -> ResolvedTimeout {
    let base = requested
        .filter(|s| *s > 0)
        .unwrap_or_else(|| default_secs.max(1));
    if max_secs > 0 && base > max_secs {
        ResolvedTimeout {
            effective_secs: max_secs,
            requested_secs: requested,
            clamped: true,
        }
    } else {
        ResolvedTimeout {
            effective_secs: base,
            requested_secs: requested,
            clamped: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum SandboxMode {
    /// Control plane manages sandbox lifecycle (create/start/stop/remove/inspect/logs).
    #[default]
    Dynamic,
    /// Control plane only accesses pre-provisioned sandbox targets (no lifecycle mutations).
    Fixed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum FixedTopology {
    /// Single fixed sandbox (target parameter omitted from tool schemas).
    Single,
    /// Multiple fixed sandboxes (target parameter selects from allowlisted targets).
    Multi,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum BackendKind {
    #[default]
    Docker,
    /// Reserved for future Kubernetes backend (`pods/exec` & lifecycle).
    K8s,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetSpec {
    pub id: String,
    pub container: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub workdir: Option<String>,
    #[serde(default)]
    pub default_user: Option<String>,
    #[serde(default)]
    pub shell: Option<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default)]
    pub backend: Option<BackendKind>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PtyConfig {
    pub max_sessions_per_target: usize,
    pub idle_timeout_secs: u64,
    pub buffer_bytes: usize,
    pub default_cols: u16,
    pub default_rows: u16,
}

impl Default for PtyConfig {
    fn default() -> Self {
        Self {
            max_sessions_per_target: 4,
            idle_timeout_secs: 1800,
            buffer_bytes: 262_144,
            default_cols: 120,
            default_rows: 32,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    mode: Option<SandboxMode>,
    topology: Option<FixedTopology>,
    backend: Option<BackendKind>,
    default_target: Option<String>,
    #[serde(default)]
    server: FileServerConfig,
    #[serde(default)]
    oauth: FileOAuthConfig,
    #[serde(default)]
    docker: FileDockerConfig,
    #[serde(default)]
    pty: FilePtyConfig,
    #[serde(default)]
    sandbox_defaults: FileSandboxDefaults,
    #[serde(default)]
    targets: Vec<TargetSpec>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileServerConfig {
    bind: Option<String>,
    public_url: Option<String>,
    timeout_secs: Option<u64>,
    max_timeout_secs: Option<u64>,
    max_output_bytes: Option<usize>,
    cors_allowed_origins: Option<Vec<String>>,
    stateless_mode: Option<bool>,
    json_response: Option<bool>,
    session_keep_alive_secs: Option<u64>,
    sse_keep_alive_secs: Option<u64>,
    max_request_body_bytes: Option<usize>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileOAuthConfig {
    enabled: Option<bool>,
    password: Option<String>,
    bearer_token: Option<String>,
    access_token_ttl_secs: Option<u64>,
    refresh_token_ttl_secs: Option<u64>,
    state_file: Option<PathBuf>,
    allowlist_cidrs: Option<Vec<String>>,
    allowlist_only: Option<bool>,
    trust_proxy_headers: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileDockerConfig {
    host: Option<String>,
    managed_only: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FilePtyConfig {
    max_sessions_per_target: Option<usize>,
    idle_timeout_secs: Option<u64>,
    buffer_bytes: Option<usize>,
    default_cols: Option<u16>,
    default_rows: Option<u16>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileSandboxDefaults {
    templates_file: Option<PathBuf>,
    template: Option<String>,
    workdir: Option<String>,
    network: Option<String>,
    memory_mb: Option<u64>,
    cpus: Option<f64>,
    pids_limit: Option<i64>,
    auto_remove: Option<bool>,
    workspace_host_dir: Option<String>,
}

#[derive(Parser, Debug, Clone)]
#[command(
    name = "sandbox-mcp",
    about = "Single-binary Rust MCP server for managing sandbox containers with OAuth 2.1 support"
)]
pub struct Config {
    /// Path to TOML configuration file (defaults to /etc/sandbox-mcp/config.toml if present)
    #[arg(long, env = "MCP_CONFIG_FILE")]
    pub config_file: Option<PathBuf>,

    /// Runtime mode: `dynamic` (manage lifecycle) or `fixed` (pre-provisioned targets only)
    #[arg(long, env = "SANDBOX_MODE", value_enum, default_value_t = SandboxMode::Dynamic)]
    pub mode: SandboxMode,

    /// Topology for `fixed` mode: `single` or `multi`
    #[arg(long, env = "SANDBOX_TOPOLOGY", value_enum)]
    pub topology: Option<FixedTopology>,

    /// Sandbox backend: `docker` (active) or `k8s` (reserved)
    #[arg(long, env = "SANDBOX_BACKEND", value_enum, default_value_t = BackendKind::Docker)]
    pub backend: BackendKind,

    /// Default target id when `mode=fixed` and `topology=multi`
    #[arg(long, env = "SANDBOX_DEFAULT_TARGET")]
    pub default_target: Option<String>,

    /// Convenience env/CLI target container name for `fixed` + `single` deployments
    #[arg(long, env = "SANDBOX_TARGET_CONTAINER")]
    pub target_container: Option<String>,

    /// Optional target id for the env/CLI single target (defaults to `default`)
    #[arg(long, env = "SANDBOX_TARGET_ID")]
    pub target_id: Option<String>,

    /// Optional description for the env/CLI single target
    #[arg(long, env = "SANDBOX_TARGET_DESCRIPTION")]
    pub target_description: Option<String>,

    /// Optional default working directory for the env/CLI single target
    #[arg(long, env = "SANDBOX_TARGET_WORKDIR")]
    pub target_workdir: Option<String>,

    /// Optional default user for the env/CLI single target
    #[arg(long, env = "SANDBOX_TARGET_USER")]
    pub target_user: Option<String>,

    /// Optional default shell for the env/CLI single target
    #[arg(long, env = "SANDBOX_TARGET_SHELL")]
    pub target_shell: Option<String>,

    /// HTTP bind address
    #[arg(long, env = "MCP_BIND", default_value = "0.0.0.0:8080")]
    pub bind: String,

    /// Public base URL (required for OAuth 2.1 metadata discovery, e.g. https://mcp.example.com)
    #[arg(long, env = "MCP_PUBLIC_URL", default_value = "http://localhost:8080")]
    pub public_url: String,

    /// Default command execution timeout in seconds
    #[arg(long, env = "MCP_TIMEOUT_SECS", default_value_t = 30)]
    pub timeout_secs: u64,

    /// Maximum one-shot command execution timeout in seconds (defaults to 50s to stay below ~60s MCP client RPC deadlines; 0 = uncapped)
    #[arg(long, env = "MCP_MAX_TIMEOUT_SECS", default_value_t = DEFAULT_MAX_TIMEOUT_SECS)]
    pub max_timeout_secs: u64,

    /// Maximum stdout/stderr/file output bytes returned per tool call
    #[arg(long, env = "MCP_MAX_OUTPUT_BYTES", default_value_t = 65_536)]
    pub max_output_bytes: usize,

    /// Allowed CORS origins (comma-separated in env; `*` allows any origin; empty disables wildcard CORS)
    #[arg(long, env = "MCP_CORS_ALLOWED_ORIGINS", value_delimiter = ',')]
    pub cors_allowed_origins: Vec<String>,

    /// Serve MCP Streamable HTTP statelessly (no Mcp-Session-Id expiration or idle GET SSE stream)
    #[arg(
        long,
        env = "MCP_STATELESS_MODE",
        default_value_t = true,
        action = clap::ArgAction::Set
    )]
    pub stateless_mode: bool,

    /// Return application/json instead of text/event-stream for simple stateless request-response calls
    #[arg(
        long,
        env = "MCP_JSON_RESPONSE",
        default_value_t = true,
        action = clap::ArgAction::Set
    )]
    pub json_response: bool,

    /// Idle timeout in seconds for stateful MCP sessions when stateless_mode=false (0 = disabled)
    #[arg(long, env = "MCP_SESSION_KEEP_ALIVE_SECS", default_value_t = 3600)]
    pub session_keep_alive_secs: u64,

    /// SSE keep-alive comment interval in seconds when streaming SSE responses (0 = disabled)
    #[arg(long, env = "MCP_SSE_KEEP_ALIVE_SECS", default_value_t = 15)]
    pub sse_keep_alive_secs: u64,

    /// Maximum MCP HTTP POST request body size in bytes (defaults to 16 MiB)
    #[arg(long, env = "MCP_MAX_REQUEST_BODY_BYTES", default_value_t = 16_777_216)]
    pub max_request_body_bytes: usize,

    /// Enable built-in OAuth 2.1 Authorization Server (RFC 9728 / RFC 8414 / PKCE S256)
    #[arg(long, env = "MCP_OAUTH_ENABLED", default_value_t = true)]
    pub oauth_enabled: bool,

    /// Admin password required on the OAuth /authorize consent screen (strongly recommended)
    #[arg(long, env = "MCP_OAUTH_PASSWORD")]
    pub oauth_password: Option<String>,

    /// Optional static Bearer token (works alongside OAuth for CLI/automated clients)
    #[arg(long, env = "MCP_BEARER_TOKEN")]
    pub bearer_token: Option<String>,

    /// IP/CIDR allowlist allowed to access `/mcp` without authentication (for intranet use)
    #[arg(long, env = "MCP_AUTH_ALLOWLIST_CIDRS", value_delimiter = ',')]
    pub auth_allowlist_cidrs: Vec<String>,

    /// Enforce strict allowlist-only mode: allowlisted IPs bypass auth, all other IPs get 403
    #[arg(long, env = "MCP_AUTH_ALLOWLIST_ONLY", default_value_t = false)]
    pub auth_allowlist_only: bool,

    /// Trust `X-Forwarded-For` / `X-Real-IP` when evaluating the IP allowlist (only behind a trusted reverse proxy)
    #[arg(long, env = "MCP_TRUST_PROXY_HEADERS", default_value_t = false)]
    pub trust_proxy_headers: bool,

    /// Access token TTL in seconds
    #[arg(long, env = "MCP_ACCESS_TOKEN_TTL_SECS", default_value_t = 3600)]
    pub access_token_ttl_secs: u64,

    /// Refresh token TTL in seconds
    #[arg(long, env = "MCP_REFRESH_TOKEN_TTL_SECS", default_value_t = 2_592_000)]
    pub refresh_token_ttl_secs: u64,

    /// File that keeps OAuth clients and tokens across restarts (in-memory only when unset)
    #[arg(long, env = "MCP_OAUTH_STATE_FILE")]
    pub oauth_state_file: Option<PathBuf>,

    /// Docker daemon host URI (e.g. unix:///var/run/docker.sock or tcp://docker-proxy:2375)
    #[arg(long, env = "MCP_DOCKER_HOST")]
    pub docker_host: Option<String>,

    /// Restrict mutating container operations to containers labeled `sandbox-mcp.managed=true`
    #[arg(long, env = "MCP_DOCKER_MANAGED_ONLY", default_value_t = true)]
    pub docker_managed_only: bool,

    /// Optional path to a JSON file defining or overriding sandbox templates
    #[arg(long, env = "SANDBOX_TEMPLATES_FILE")]
    pub sandbox_templates_file: Option<PathBuf>,

    /// Default template id when `create_sandbox` is called without `template` or `image`
    #[arg(long, env = "SANDBOX_DEFAULT_TEMPLATE", default_value = "debian")]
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

    /// Maximum concurrent PTY sessions per target
    #[arg(long, env = "SANDBOX_PTY_MAX_SESSIONS", default_value_t = 4)]
    pub pty_max_sessions_per_target: usize,

    /// Idle timeout in seconds for inactive PTY sessions
    #[arg(long, env = "SANDBOX_PTY_IDLE_TIMEOUT_SECS", default_value_t = 1800)]
    pub pty_idle_timeout_secs: u64,

    /// Ring buffer size in bytes per PTY session
    #[arg(long, env = "SANDBOX_PTY_BUFFER_BYTES", default_value_t = 262_144)]
    pub pty_buffer_bytes: usize,

    /// Default PTY terminal columns
    #[arg(long, env = "SANDBOX_PTY_DEFAULT_COLS", default_value_t = 120)]
    pub pty_default_cols: u16,

    /// Default PTY terminal rows
    #[arg(long, env = "SANDBOX_PTY_DEFAULT_ROWS", default_value_t = 32)]
    pub pty_default_rows: u16,

    /// Configured targets (populated from `config.toml` or `SANDBOX_TARGET_CONTAINER`)
    #[arg(skip)]
    pub targets: Vec<TargetSpec>,
}

impl Config {
    /// Load configuration with precedence: CLI flags > ENV vars > config.toml > defaults.
    pub fn load() -> Result<Self> {
        let matches = Self::command().get_matches();
        Self::from_matches(&matches)
    }

    fn from_matches(matches: &clap::ArgMatches) -> Result<Self> {
        let mut cfg = Self::from_arg_matches(matches)?;

        let explicit_config_file = is_explicit(matches, "config_file")
            && cfg
                .config_file
                .as_ref()
                .is_some_and(|p| !p.as_os_str().is_empty());

        let config_path = if explicit_config_file {
            cfg.config_file.clone()
        } else {
            let default_path = PathBuf::from(DEFAULT_CONFIG_FILE);
            if default_path.exists() {
                Some(default_path)
            } else {
                None
            }
        };

        if let Some(path) = config_path {
            let file_cfg = read_file_config(&path)?;
            cfg.apply_file_config(file_cfg, matches);
            cfg.config_file = Some(path);
        } else if cfg
            .config_file
            .as_ref()
            .is_some_and(|p| p.as_os_str().is_empty())
        {
            cfg.config_file = None;
        }

        let cfg = cfg.normalized();
        cfg.validate()?;
        Ok(cfg)
    }

    fn apply_file_config(&mut self, file: FileConfig, matches: &clap::ArgMatches) {
        macro_rules! set_if_default {
            ($arg_id:expr, $field:expr, $val:expr) => {
                if !is_explicit(matches, $arg_id) {
                    if let Some(v) = $val {
                        $field = v;
                    }
                }
            };
        }

        macro_rules! set_opt_if_default {
            ($arg_id:expr, $field:expr, $val:expr) => {
                if !is_explicit(matches, $arg_id) {
                    if let Some(v) = $val {
                        $field = Some(v);
                    }
                }
            };
        }

        set_if_default!("mode", self.mode, file.mode);
        set_opt_if_default!("topology", self.topology, file.topology);
        set_if_default!("backend", self.backend, file.backend);
        set_opt_if_default!("default_target", self.default_target, file.default_target);

        set_if_default!("bind", self.bind, file.server.bind);
        set_if_default!("public_url", self.public_url, file.server.public_url);
        set_if_default!("timeout_secs", self.timeout_secs, file.server.timeout_secs);
        set_if_default!(
            "max_timeout_secs",
            self.max_timeout_secs,
            file.server.max_timeout_secs
        );
        set_if_default!(
            "max_output_bytes",
            self.max_output_bytes,
            file.server.max_output_bytes
        );
        set_if_default!(
            "cors_allowed_origins",
            self.cors_allowed_origins,
            file.server.cors_allowed_origins
        );
        set_if_default!(
            "stateless_mode",
            self.stateless_mode,
            file.server.stateless_mode
        );
        set_if_default!(
            "json_response",
            self.json_response,
            file.server.json_response
        );
        set_if_default!(
            "session_keep_alive_secs",
            self.session_keep_alive_secs,
            file.server.session_keep_alive_secs
        );
        set_if_default!(
            "sse_keep_alive_secs",
            self.sse_keep_alive_secs,
            file.server.sse_keep_alive_secs
        );
        set_if_default!(
            "max_request_body_bytes",
            self.max_request_body_bytes,
            file.server.max_request_body_bytes
        );

        set_if_default!("oauth_enabled", self.oauth_enabled, file.oauth.enabled);
        set_opt_if_default!("oauth_password", self.oauth_password, file.oauth.password);
        set_opt_if_default!("bearer_token", self.bearer_token, file.oauth.bearer_token);
        set_if_default!(
            "access_token_ttl_secs",
            self.access_token_ttl_secs,
            file.oauth.access_token_ttl_secs
        );
        set_if_default!(
            "refresh_token_ttl_secs",
            self.refresh_token_ttl_secs,
            file.oauth.refresh_token_ttl_secs
        );
        set_opt_if_default!(
            "oauth_state_file",
            self.oauth_state_file,
            file.oauth.state_file
        );
        set_if_default!(
            "auth_allowlist_cidrs",
            self.auth_allowlist_cidrs,
            file.oauth.allowlist_cidrs
        );
        set_if_default!(
            "auth_allowlist_only",
            self.auth_allowlist_only,
            file.oauth.allowlist_only
        );
        set_if_default!(
            "trust_proxy_headers",
            self.trust_proxy_headers,
            file.oauth.trust_proxy_headers
        );

        set_opt_if_default!("docker_host", self.docker_host, file.docker.host);
        set_if_default!(
            "docker_managed_only",
            self.docker_managed_only,
            file.docker.managed_only
        );

        set_if_default!(
            "pty_max_sessions_per_target",
            self.pty_max_sessions_per_target,
            file.pty.max_sessions_per_target
        );
        set_if_default!(
            "pty_idle_timeout_secs",
            self.pty_idle_timeout_secs,
            file.pty.idle_timeout_secs
        );
        set_if_default!(
            "pty_buffer_bytes",
            self.pty_buffer_bytes,
            file.pty.buffer_bytes
        );
        set_if_default!(
            "pty_default_cols",
            self.pty_default_cols,
            file.pty.default_cols
        );
        set_if_default!(
            "pty_default_rows",
            self.pty_default_rows,
            file.pty.default_rows
        );

        set_opt_if_default!(
            "sandbox_templates_file",
            self.sandbox_templates_file,
            file.sandbox_defaults.templates_file
        );
        set_if_default!(
            "sandbox_default_template",
            self.sandbox_default_template,
            file.sandbox_defaults.template
        );
        set_if_default!(
            "sandbox_default_workdir",
            self.sandbox_default_workdir,
            file.sandbox_defaults.workdir
        );
        set_if_default!(
            "sandbox_default_network",
            self.sandbox_default_network,
            file.sandbox_defaults.network
        );
        set_if_default!(
            "sandbox_default_memory_mb",
            self.sandbox_default_memory_mb,
            file.sandbox_defaults.memory_mb
        );
        set_if_default!(
            "sandbox_default_cpus",
            self.sandbox_default_cpus,
            file.sandbox_defaults.cpus
        );
        set_if_default!(
            "sandbox_default_pids_limit",
            self.sandbox_default_pids_limit,
            file.sandbox_defaults.pids_limit
        );
        set_if_default!(
            "sandbox_default_auto_remove",
            self.sandbox_default_auto_remove,
            file.sandbox_defaults.auto_remove
        );
        set_opt_if_default!(
            "sandbox_workspace_host_dir",
            self.sandbox_workspace_host_dir,
            file.sandbox_defaults.workspace_host_dir
        );

        if !file.targets.is_empty() {
            self.targets = file.targets;
        }
    }

    /// Trim whitespace, drop blank optional env values, and synthesize a single target from ENV/CLI.
    pub fn normalized(mut self) -> Self {
        self.oauth_password = normalize_opt(self.oauth_password);
        self.bearer_token = normalize_opt(self.bearer_token);
        self.docker_host = normalize_opt(self.docker_host);
        self.default_target = normalize_opt(self.default_target);
        self.target_container = normalize_opt(self.target_container);
        self.target_id = normalize_opt(self.target_id);
        self.target_description = normalize_opt(self.target_description);
        self.target_workdir = normalize_opt(self.target_workdir);
        self.target_user = normalize_opt(self.target_user);
        self.target_shell = normalize_opt(self.target_shell);
        self.sandbox_workspace_host_dir = normalize_opt(self.sandbox_workspace_host_dir);
        self.public_url = self.public_url.trim().trim_end_matches('/').to_string();
        self.cors_allowed_origins = self
            .cors_allowed_origins
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        self.auth_allowlist_cidrs = self
            .auth_allowlist_cidrs
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if let Some(p) = &self.oauth_state_file
            && p.as_os_str().is_empty()
        {
            self.oauth_state_file = None;
        }
        if let Some(p) = &self.sandbox_templates_file
            && p.as_os_str().is_empty()
        {
            self.sandbox_templates_file = None;
        }
        if let Some(p) = &self.config_file
            && p.as_os_str().is_empty()
        {
            self.config_file = None;
        }

        // Normalize configured targets
        for target in &mut self.targets {
            target.id = target.id.trim().to_string();
            target.container = target.container.trim().to_string();
            target.description = normalize_opt(target.description.take());
            target.workdir = normalize_opt(target.workdir.take());
            target.default_user = normalize_opt(target.default_user.take());
            target.shell = normalize_opt(target.shell.take());
        }

        // Pure ENV / CLI convenience for fixed-single deployments
        if let Some(container) = self.target_container.clone()
            && self.targets.is_empty()
        {
            let id = self
                .target_id
                .clone()
                .unwrap_or_else(|| "default".to_string());
            self.targets.push(TargetSpec {
                id,
                container,
                description: self.target_description.clone(),
                workdir: self.target_workdir.clone(),
                default_user: self.target_user.clone(),
                shell: self.target_shell.clone(),
                env: HashMap::new(),
                backend: None,
            });
        }

        self
    }

    pub fn validate(&self) -> Result<()> {
        if self.backend == BackendKind::K8s {
            return Err(anyhow!(
                "SANDBOX_BACKEND=k8s is reserved and not implemented yet; use `docker` for now"
            ));
        }

        if self.timeout_secs == 0 {
            return Err(anyhow!("server.timeout_secs must be >= 1"));
        }
        if self.max_request_body_bytes == 0 {
            return Err(anyhow!("server.max_request_body_bytes must be >= 1"));
        }
        if self.pty_max_sessions_per_target == 0 {
            return Err(anyhow!("pty.max_sessions_per_target must be >= 1"));
        }
        if self.pty_buffer_bytes == 0 {
            return Err(anyhow!("pty.buffer_bytes must be >= 1"));
        }
        if self.pty_default_cols == 0 || self.pty_default_rows == 0 {
            return Err(anyhow!("pty default dimensions (cols/rows) must be >= 1"));
        }

        // Eagerly validate allowlist CIDR entries and strict allowlist-only mode.
        let allowlist = crate::ip_allowlist::IpAllowlist::parse(&self.auth_allowlist_cidrs)?;
        if self.auth_allowlist_only && allowlist.is_empty() {
            return Err(anyhow!(
                "MCP_AUTH_ALLOWLIST_ONLY=true requires at least one entry in MCP_AUTH_ALLOWLIST_CIDRS / oauth.allowlist_cidrs"
            ));
        }

        match self.mode {
            SandboxMode::Dynamic => Ok(()),
            SandboxMode::Fixed => {
                let topology = self.topology.ok_or_else(|| {
                    anyhow!(
                        "SANDBOX_TOPOLOGY (or `topology` in config.toml) is required when mode=fixed (expected `single` or `multi`)"
                    )
                })?;

                if self.targets.is_empty() {
                    return Err(anyhow!(
                        "mode=fixed requires at least one target in config.toml `[[targets]]` or SANDBOX_TARGET_CONTAINER"
                    ));
                }

                let mut seen = HashSet::new();
                for target in &self.targets {
                    if target.id.is_empty() {
                        return Err(anyhow!("target id cannot be empty"));
                    }
                    if target.container.is_empty() {
                        return Err(anyhow!(
                            "target '{}' must specify a non-empty container name/id",
                            target.id
                        ));
                    }
                    if !seen.insert(target.id.as_str()) {
                        return Err(anyhow!("duplicate target id '{}'", target.id));
                    }
                    if target.backend == Some(BackendKind::K8s) {
                        return Err(anyhow!(
                            "target '{}' uses reserved backend 'k8s', which is not implemented yet",
                            target.id
                        ));
                    }
                }

                match topology {
                    FixedTopology::Single => {
                        if self.targets.len() != 1 {
                            return Err(anyhow!(
                                "mode=fixed with topology=single requires exactly 1 target, found {}",
                                self.targets.len()
                            ));
                        }
                    }
                    FixedTopology::Multi => {
                        if let Some(default_id) = &self.default_target
                            && !seen.contains(default_id.as_str())
                        {
                            return Err(anyhow!(
                                "default_target '{}' does not match any configured target id",
                                default_id
                            ));
                        }
                    }
                }
                Ok(())
            }
        }
    }

    pub fn pty_config(&self) -> PtyConfig {
        PtyConfig {
            max_sessions_per_target: self.pty_max_sessions_per_target,
            idle_timeout_secs: self.pty_idle_timeout_secs,
            buffer_bytes: self.pty_buffer_bytes,
            default_cols: self.pty_default_cols,
            default_rows: self.pty_default_rows,
        }
    }

    pub fn is_fixed(&self) -> bool {
        self.mode == SandboxMode::Fixed
    }

    pub fn is_dynamic(&self) -> bool {
        self.mode == SandboxMode::Dynamic
    }

    pub fn is_fixed_single(&self) -> bool {
        self.mode == SandboxMode::Fixed && self.topology == Some(FixedTopology::Single)
    }

    pub fn is_fixed_multi(&self) -> bool {
        self.mode == SandboxMode::Fixed && self.topology == Some(FixedTopology::Multi)
    }

    pub fn mode_label(&self) -> &'static str {
        match (self.mode, self.topology) {
            (SandboxMode::Dynamic, _) => "dynamic",
            (SandboxMode::Fixed, Some(FixedTopology::Single)) => "fixed-single",
            (SandboxMode::Fixed, Some(FixedTopology::Multi)) => "fixed-multi",
            (SandboxMode::Fixed, None) => "fixed",
        }
    }

    pub fn single_target(&self) -> Option<&TargetSpec> {
        if self.is_fixed_single() {
            self.targets.first()
        } else {
            None
        }
    }

    pub fn resolve_target(&self, requested: Option<&str>) -> Result<&TargetSpec> {
        if self.is_fixed_single() {
            return self
                .targets
                .first()
                .ok_or_else(|| anyhow!("no target configured for fixed-single mode"));
        }

        let target_id = requested
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(self.default_target.as_deref())
            .ok_or_else(|| {
                let ids = self
                    .targets
                    .iter()
                    .map(|t| t.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                anyhow!("missing `sandbox` target id; configured targets: [{ids}]")
            })?;

        self.targets
            .iter()
            .find(|t| t.id == target_id)
            .ok_or_else(|| {
                let ids = self
                    .targets
                    .iter()
                    .map(|t| t.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                anyhow!("unknown sandbox target '{target_id}'; allowed targets: [{ids}]")
            })
    }
}

fn read_file_config(path: &Path) -> Result<FileConfig> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read config file {}", path.display()))?;
    toml::from_str(&raw).with_context(|| format!("failed to parse TOML config {}", path.display()))
}

fn is_explicit(matches: &clap::ArgMatches, id: &str) -> bool {
    matches!(
        matches.value_source(id),
        Some(ValueSource::CommandLine | ValueSource::EnvVariable)
    )
}

fn normalize_opt(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load_from_args(args: &[&str]) -> Result<Config> {
        let matches = Config::command()
            .try_get_matches_from(args)
            .map_err(|e| anyhow!(e.to_string()))?;
        Config::from_matches(&matches)
    }

    fn write_temp_toml(name: &str, content: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "sandbox-mcp-cfg-test-{}-{}.toml",
            std::process::id(),
            name
        ));
        std::fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn normalized_strips_blank_env_values() {
        let cfg = Config::parse_from([
            "sandbox-mcp",
            "--oauth-password=",
            "--bearer-token=   ",
            "--docker-host=",
            "--public-url=https://mcp.example.com/",
        ])
        .normalized();

        assert_eq!(cfg.oauth_password, None);
        assert_eq!(cfg.bearer_token, None);
        assert_eq!(cfg.docker_host, None);
        assert_eq!(cfg.public_url, "https://mcp.example.com");
        assert_eq!(cfg.mode, SandboxMode::Dynamic);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn loads_toml_and_cli_overrides_toml() {
        let path = write_temp_toml(
            "layering",
            r#"
mode = "fixed"
topology = "multi"
backend = "docker"
default_target = "dev"

[server]
bind = "127.0.0.1:9090"
public_url = "https://toml.example.com/"
timeout_secs = 45
cors_allowed_origins = ["https://app.example.com"]

[docker]
host = "tcp://docker-proxy:2375"
managed_only = false

[pty]
max_sessions_per_target = 6
idle_timeout_secs = 600
buffer_bytes = 131072
default_cols = 100
default_rows = 40

[[targets]]
id = "dev"
container = "sandbox-dev"
workdir = "/workspace"

[[targets]]
id = "alpine"
container = "sandbox-alpine"
shell = "/bin/sh"
"#,
        );

        let cfg = load_from_args(&[
            "sandbox-mcp",
            "--config-file",
            path.to_str().unwrap(),
            "--public-url",
            "https://cli.example.com/",
        ])
        .unwrap();
        std::fs::remove_file(&path).ok();

        assert_eq!(cfg.mode_label(), "fixed-multi");
        assert_eq!(cfg.bind, "127.0.0.1:9090");
        assert_eq!(cfg.public_url, "https://cli.example.com");
        assert_eq!(cfg.timeout_secs, 45);
        assert_eq!(cfg.cors_allowed_origins, vec!["https://app.example.com"]);
        assert_eq!(cfg.docker_host.as_deref(), Some("tcp://docker-proxy:2375"));
        assert!(!cfg.docker_managed_only);
        assert_eq!(cfg.pty_max_sessions_per_target, 6);
        assert_eq!(cfg.pty_idle_timeout_secs, 600);
        assert_eq!(cfg.pty_buffer_bytes, 131_072);
        assert_eq!(cfg.pty_default_cols, 100);
        assert_eq!(cfg.pty_default_rows, 40);
        assert_eq!(cfg.targets.len(), 2);
        assert_eq!(cfg.resolve_target(None).unwrap().id, "dev");
        assert_eq!(
            cfg.resolve_target(Some("alpine")).unwrap().container,
            "sandbox-alpine"
        );
        assert!(cfg.resolve_target(Some("unknown")).is_err());
    }

    #[test]
    fn fixed_single_via_cli_or_env_convenience() {
        let cfg = load_from_args(&[
            "sandbox-mcp",
            "--mode",
            "fixed",
            "--topology",
            "single",
            "--target-container",
            "sandbox-dev",
            "--target-workdir",
            "/workspace",
        ])
        .unwrap();

        assert!(cfg.is_fixed_single());
        assert_eq!(cfg.mode_label(), "fixed-single");
        assert_eq!(cfg.single_target().unwrap().container, "sandbox-dev");
        assert_eq!(cfg.single_target().unwrap().id, "default");
    }

    #[test]
    fn validates_fixed_mode_constraints() {
        // Missing topology
        assert!(load_from_args(&["sandbox-mcp", "--mode", "fixed"]).is_err());

        // Missing targets
        assert!(
            load_from_args(&["sandbox-mcp", "--mode", "fixed", "--topology", "single"]).is_err()
        );

        // Reserved k8s backend
        assert!(load_from_args(&["sandbox-mcp", "--backend", "k8s"]).is_err());

        // Allowlist-only without CIDRs or with malformed CIDR
        assert!(load_from_args(&["sandbox-mcp", "--auth-allowlist-only"]).is_err());
        assert!(load_from_args(&["sandbox-mcp", "--auth-allowlist-cidrs", "10.0.0.0/99"]).is_err());
        let ok_allow = load_from_args(&[
            "sandbox-mcp",
            "--auth-allowlist-cidrs",
            "127.0.0.1/32,10.0.0.0/8",
            "--auth-allowlist-only",
        ])
        .unwrap();
        assert!(ok_allow.auth_allowlist_only);
        assert_eq!(ok_allow.auth_allowlist_cidrs.len(), 2);

        // Ensure repository config.example.toml stays valid against the strict schema.
        let example_cfg = load_from_args(&["sandbox-mcp", "--config-file", "config.example.toml"])
            .expect("config.example.toml should parse and validate");
        assert!(example_cfg.is_fixed_single());
        assert_eq!(
            example_cfg.single_target().unwrap().container,
            "sandbox-dev"
        );

        // Fixed single with multiple targets
        let path = write_temp_toml(
            "single_too_many",
            r#"
mode = "fixed"
topology = "single"
[[targets]]
id = "a"
container = "c1"
[[targets]]
id = "b"
container = "c2"
"#,
        );
        let res = load_from_args(&["sandbox-mcp", "--config-file", path.to_str().unwrap()]);
        std::fs::remove_file(&path).ok();
        assert!(res.is_err());

        // Invalid default_target
        let path = write_temp_toml(
            "bad_default",
            r#"
mode = "fixed"
topology = "multi"
default_target = "missing"
[[targets]]
id = "a"
container = "c1"
"#,
        );
        let res = load_from_args(&["sandbox-mcp", "--config-file", path.to_str().unwrap()]);
        std::fs::remove_file(&path).ok();
        assert!(res.is_err());

        // Duplicate target id
        let path = write_temp_toml(
            "dup_id",
            r#"
mode = "fixed"
topology = "multi"
[[targets]]
id = "dup"
container = "c1"
[[targets]]
id = "dup"
container = "c2"
"#,
        );
        let res = load_from_args(&["sandbox-mcp", "--config-file", path.to_str().unwrap()]);
        std::fs::remove_file(&path).ok();
        assert!(res.is_err());
    }

    #[test]
    fn resolves_and_clamps_exec_timeouts() {
        assert_eq!(
            resolve_exec_timeout(30, 50, None),
            ResolvedTimeout {
                effective_secs: 30,
                requested_secs: None,
                clamped: false,
            }
        );
        assert_eq!(
            resolve_exec_timeout(30, 50, Some(0)),
            ResolvedTimeout {
                effective_secs: 30,
                requested_secs: Some(0),
                clamped: false,
            }
        );
        assert_eq!(
            resolve_exec_timeout(30, 50, Some(45)),
            ResolvedTimeout {
                effective_secs: 45,
                requested_secs: Some(45),
                clamped: false,
            }
        );
        assert_eq!(
            resolve_exec_timeout(30, 50, Some(180)),
            ResolvedTimeout {
                effective_secs: 50,
                requested_secs: Some(180),
                clamped: true,
            }
        );
        assert_eq!(
            resolve_exec_timeout(30, 0, Some(180)),
            ResolvedTimeout {
                effective_secs: 180,
                requested_secs: Some(180),
                clamped: false,
            }
        );
        assert!(load_from_args(&["sandbox-mcp", "--timeout-secs", "0"]).is_err());
    }
}
