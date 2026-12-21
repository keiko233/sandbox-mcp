use rmcp::{
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock, ServerCapabilities, ServerConfig},
    tool, tool_handler, tool_router,
};
use schemars::JsonSchema;
use serde::Deserialize;
use std::collections::HashMap;

use crate::{
    backend::{
        CreateSandboxSpec, ExecRequest, LifecycleProvider, LineRange, LogsRequest, TargetTransport,
        docker::DockerBackend,
    },
    config::TargetSpec,
    templates::TemplateRegistry,
};

#[derive(Clone)]
pub struct SandboxServer {
    backend: DockerBackend,
    templates: TemplateRegistry,
}

impl SandboxServer {
    pub fn new(backend: DockerBackend, templates: TemplateRegistry) -> Self {
        Self { backend, templates }
    }
}

fn adhoc_target(container: &str) -> TargetSpec {
    TargetSpec {
        id: container.to_string(),
        container: container.to_string(),
        description: None,
        workdir: None,
        default_user: None,
        shell: None,
        env: HashMap::new(),
        backend: None,
    }
}

fn json_ok<T: serde::Serialize>(val: &T) -> CallToolResult {
    match serde_json::to_string_pretty(val) {
        Ok(s) => CallToolResult::success(vec![ContentBlock::text(s)]),
        Err(e) => CallToolResult::error(vec![ContentBlock::text(format!(
            "serialization error: {e}"
        ))]),
    }
}

fn text_err(err: impl std::fmt::Display) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(err.to_string())])
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListImagesParams {
    /// Optional repository/prefix filter (e.g. `ghcr.io/org/sandbox-mcp`)
    pub filter_prefix: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PullImageParams {
    /// Full Docker image reference (e.g. `debian:bookworm-slim` or `ghcr.io/org/sandbox-mcp/debian-dev:latest`)
    pub image: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListContainersParams {
    /// Include stopped containers (defaults to true)
    pub all: Option<bool>,
    /// Override managed-only filter (only effective if server allows unmanaged access)
    pub managed_only: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CreateContainerParams {
    /// Sandbox template id (e.g. `debian-slim`, `debian-dev`, `node-pnpm`, `python-uv`, `rust-dev`)
    pub template: Option<String>,
    /// Custom Docker image reference (overrides `template` if set)
    pub image: Option<String>,
    /// Optional container name
    pub name: Option<String>,
    /// Optional command override (argv array); defaults to template command (`["sleep", "infinity"]`)
    pub cmd: Option<Vec<String>>,
    /// Environment variables as `KEY=VALUE` strings
    pub env: Option<Vec<String>>,
    /// Working directory inside the container (defaults to template/server default `/workspace`)
    pub workdir: Option<String>,
    /// Host bind mounts (`host_path:container_path[:ro|rw]`), restricted by `SANDBOX_WORKSPACE_HOST_DIR` when configured
    pub binds: Option<Vec<String>>,
    /// Port mappings (`host_port:container_port`, `ip:host_port:container_port`, or `container_port/proto`)
    pub ports: Option<Vec<String>>,
    /// Memory limit in MB (0 = unlimited; omit for server default)
    pub memory_mb: Option<u64>,
    /// CPU limit (e.g. 1.5; 0 = unlimited; omit for server default)
    pub cpus: Option<f64>,
    /// PIDs limit (0 = unlimited; omit for server default)
    pub pids_limit: Option<i64>,
    /// Docker network name (e.g. `bridge`, `none`)
    pub network: Option<String>,
    /// Automatically remove container when stopped
    pub auto_remove: Option<bool>,
    /// Additional Docker labels
    pub labels: Option<HashMap<String, String>>,
    /// Start container immediately after creation (defaults to true)
    pub start: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ContainerRefParams {
    /// Container ID or name
    pub container: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct StopContainerParams {
    /// Container ID or name
    pub container: String,
    /// Graceful stop timeout in seconds
    pub timeout_secs: Option<i32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RemoveContainerParams {
    /// Container ID or name
    pub container: String,
    /// Force remove even if running
    pub force: Option<bool>,
    /// Also remove anonymous volumes associated with the container
    pub remove_volumes: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ContainerLogsParams {
    /// Container ID or name
    pub container: String,
    /// Number of trailing lines to fetch (defaults to 200)
    pub tail: Option<usize>,
    /// Only return logs since this Unix timestamp (seconds)
    pub since: Option<i32>,
    /// Include stdout (defaults to true)
    pub stdout: Option<bool>,
    /// Include stderr (defaults to true)
    pub stderr: Option<bool>,
    /// Prefix lines with timestamps (defaults to false)
    pub timestamps: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ExecCommandParams {
    /// Container ID or name
    pub container: String,
    /// Shell command string (run via `sh -c`) when `shell` is true, or executable command when `argv` is provided
    pub command: Option<String>,
    /// Explicit argv array (overrides `command` if set; avoids shell interpretation)
    pub argv: Option<Vec<String>>,
    /// Run `command` through `sh -c` (defaults to true)
    pub shell: Option<bool>,
    /// Working directory inside the container
    pub workdir: Option<String>,
    /// Extra environment variables (`KEY=VALUE`)
    pub env: Option<Vec<String>>,
    /// User to run the command as (e.g. `root`, `1000:1000`)
    pub user: Option<String>,
    /// Timeout override in seconds
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadFileParams {
    /// Container ID or name
    pub container: String,
    /// Absolute path or path relative to container working directory
    pub path: String,
    /// Optional 1-indexed start line
    pub start_line: Option<usize>,
    /// Optional 1-indexed end line (inclusive)
    pub end_line: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WriteFileParams {
    /// Container ID or name
    pub container: String,
    /// Absolute path or path relative to container working directory
    pub path: String,
    /// Full file content to write
    pub content: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListDirParams {
    /// Container ID or name
    pub container: String,
    /// Directory path (defaults to `.` relative to container working directory)
    pub path: Option<String>,
}

#[tool_router]
impl SandboxServer {
    #[tool(
        description = "List available sandbox container templates (debian-slim, debian-dev, node-pnpm, python-uv, rust-dev, plus any custom templates) and whether each image is present locally."
    )]
    async fn list_templates(&self) -> CallToolResult {
        let mut items = Vec::new();
        for tpl in self.templates.list() {
            let local_present = self.backend.image_exists(&tpl.image).await;
            items.push(serde_json::json!({
                "id": tpl.id,
                "default": tpl.id == self.templates.default_id(),
                "description": tpl.description,
                "image": tpl.image,
                "local_present": local_present,
                "default_workdir": tpl.default_workdir,
                "tools": tpl.tools,
            }));
        }
        json_ok(&items)
    }

    #[tool(description = "List Docker images available on the connected Docker daemon.")]
    async fn list_images(
        &self,
        Parameters(params): Parameters<ListImagesParams>,
    ) -> CallToolResult {
        match self
            .backend
            .list_images(params.filter_prefix.as_deref())
            .await
        {
            Ok(images) => json_ok(&images),
            Err(e) => text_err(e),
        }
    }

    #[tool(
        description = "Pull a Docker image (e.g. from GHCR or Docker Hub) onto the Docker daemon."
    )]
    async fn pull_image(&self, Parameters(params): Parameters<PullImageParams>) -> CallToolResult {
        match self.backend.pull_image(&params.image).await {
            Ok(msg) => CallToolResult::success(vec![ContentBlock::text(msg)]),
            Err(e) => text_err(e),
        }
    }

    #[tool(description = "List Docker containers on the connected Docker daemon.")]
    async fn list_containers(
        &self,
        Parameters(params): Parameters<ListContainersParams>,
    ) -> CallToolResult {
        match self
            .backend
            .list_sandboxes(params.all.unwrap_or(true), params.managed_only)
            .await
        {
            Ok(containers) => json_ok(&containers),
            Err(e) => text_err(e),
        }
    }

    #[tool(
        description = "Create (and by default start) a Docker sandbox container from a template id or custom image."
    )]
    async fn create_container(
        &self,
        Parameters(params): Parameters<CreateContainerParams>,
    ) -> CallToolResult {
        let resolved = match self
            .templates
            .resolve(params.template.as_deref(), params.image.as_deref())
        {
            Ok(res) => res,
            Err(e) => return text_err(e),
        };

        let spec = CreateSandboxSpec {
            name: params.name,
            image: resolved.image,
            template_id: resolved.template_id,
            cmd: params.cmd.or(resolved.default_cmd),
            env: params.env.unwrap_or_default(),
            workdir: params.workdir.or(resolved.default_workdir),
            binds: params.binds.unwrap_or_default(),
            ports: params.ports.unwrap_or_default(),
            memory_mb: params.memory_mb,
            cpus: params.cpus,
            pids_limit: params.pids_limit,
            network: params.network,
            auto_remove: params.auto_remove,
            labels: params.labels.unwrap_or_default(),
            start: params.start.unwrap_or(true),
        };

        match self.backend.create_sandbox(spec).await {
            Ok(res) => json_ok(&res),
            Err(e) => text_err(e),
        }
    }

    #[tool(description = "Start a stopped Docker container.")]
    async fn start_container(
        &self,
        Parameters(params): Parameters<ContainerRefParams>,
    ) -> CallToolResult {
        match self.backend.start_sandbox(&params.container).await {
            Ok(msg) => CallToolResult::success(vec![ContentBlock::text(msg)]),
            Err(e) => text_err(e),
        }
    }

    #[tool(description = "Stop a running Docker container.")]
    async fn stop_container(
        &self,
        Parameters(params): Parameters<StopContainerParams>,
    ) -> CallToolResult {
        match self
            .backend
            .stop_sandbox(&params.container, params.timeout_secs)
            .await
        {
            Ok(msg) => CallToolResult::success(vec![ContentBlock::text(msg)]),
            Err(e) => text_err(e),
        }
    }

    #[tool(description = "Restart a Docker container.")]
    async fn restart_container(
        &self,
        Parameters(params): Parameters<StopContainerParams>,
    ) -> CallToolResult {
        match self
            .backend
            .restart_sandbox(&params.container, params.timeout_secs)
            .await
        {
            Ok(msg) => CallToolResult::success(vec![ContentBlock::text(msg)]),
            Err(e) => text_err(e),
        }
    }

    #[tool(description = "Remove a Docker container.")]
    async fn remove_container(
        &self,
        Parameters(params): Parameters<RemoveContainerParams>,
    ) -> CallToolResult {
        match self
            .backend
            .remove_sandbox(
                &params.container,
                params.force.unwrap_or(false),
                params.remove_volumes.unwrap_or(false),
            )
            .await
        {
            Ok(msg) => CallToolResult::success(vec![ContentBlock::text(msg)]),
            Err(e) => text_err(e),
        }
    }

    #[tool(
        description = "Inspect a Docker container's state, configuration, mounts, labels, and network settings."
    )]
    async fn inspect_container(
        &self,
        Parameters(params): Parameters<ContainerRefParams>,
    ) -> CallToolResult {
        match self.backend.inspect_sandbox(&params.container).await {
            Ok(info) => json_ok(&info),
            Err(e) => text_err(e),
        }
    }

    #[tool(description = "Fetch stdout/stderr logs from a Docker container.")]
    async fn container_logs(
        &self,
        Parameters(params): Parameters<ContainerLogsParams>,
    ) -> CallToolResult {
        match self
            .backend
            .sandbox_logs(
                &params.container,
                LogsRequest {
                    tail: params.tail,
                    since: params.since,
                    stdout: params.stdout.unwrap_or(true),
                    stderr: params.stderr.unwrap_or(true),
                    timestamps: params.timestamps.unwrap_or(false),
                },
            )
            .await
        {
            Ok(logs) => CallToolResult::success(vec![ContentBlock::text(logs)]),
            Err(e) => text_err(e),
        }
    }

    #[tool(
        description = "Execute a command inside a running Docker container with timeout and output truncation."
    )]
    async fn exec_command(
        &self,
        Parameters(params): Parameters<ExecCommandParams>,
    ) -> CallToolResult {
        let cmd = if let Some(argv) = params.argv.filter(|v| !v.is_empty()) {
            argv
        } else if let Some(command) = params.command.filter(|s| !s.is_empty()) {
            if params.shell.unwrap_or(true) {
                vec!["sh".into(), "-c".into(), command]
            } else {
                vec![command]
            }
        } else {
            return text_err("either 'command' or 'argv' must be provided");
        };

        let target = adhoc_target(&params.container);
        match self
            .backend
            .exec_command(
                &target,
                ExecRequest {
                    command: cmd,
                    workdir: params.workdir,
                    env: params.env,
                    user: params.user,
                    timeout_secs: params.timeout_secs,
                },
            )
            .await
        {
            Ok(res) => {
                let text = format!(
                    "exit_code: {}\n--- stdout ---\n{}\n--- stderr ---\n{}",
                    res.exit_code, res.stdout, res.stderr
                );
                if res.exit_code == 0 {
                    CallToolResult::success(vec![ContentBlock::text(text)])
                } else {
                    CallToolResult::error(vec![ContentBlock::text(text)])
                }
            }
            Err(e) => text_err(e),
        }
    }

    #[tool(
        description = "Read a text file from inside a Docker container via the Docker archive API."
    )]
    async fn read_file(&self, Parameters(params): Parameters<ReadFileParams>) -> CallToolResult {
        let target = adhoc_target(&params.container);
        match self
            .backend
            .read_file(
                &target,
                &params.path,
                LineRange {
                    start_line: params.start_line,
                    end_line: params.end_line,
                },
            )
            .await
        {
            Ok(content) => CallToolResult::success(vec![ContentBlock::text(content)]),
            Err(e) => text_err(e),
        }
    }

    #[tool(
        description = "Write or overwrite a file inside a Docker container via the Docker archive API (creating parent directories if needed)."
    )]
    async fn write_file(&self, Parameters(params): Parameters<WriteFileParams>) -> CallToolResult {
        let target = adhoc_target(&params.container);
        match self
            .backend
            .write_file(&target, &params.path, params.content.as_bytes())
            .await
        {
            Ok(report) => CallToolResult::success(vec![ContentBlock::text(format!(
                "wrote {} bytes to {}:{}",
                report.bytes_written, report.target, report.path
            ))]),
            Err(e) => text_err(e),
        }
    }

    #[tool(description = "List entries in a directory inside a Docker container.")]
    async fn list_dir(&self, Parameters(params): Parameters<ListDirParams>) -> CallToolResult {
        let path = params.path.as_deref().unwrap_or(".");
        let target = adhoc_target(&params.container);
        match self.backend.list_dir(&target, path).await {
            Ok(out) => CallToolResult::success(vec![ContentBlock::text(out)]),
            Err(e) => text_err(e),
        }
    }
}

#[tool_handler]
impl rmcp::ServerHandler for SandboxServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_instructions(
            "Docker sandbox MCP server: manage sandbox containers (debian-slim, debian-dev with pnpm/uv, node-pnpm, python-uv, rust-dev, or custom images), execute commands, inspect logs, and read/write files inside containers.",
        )
    }
}
