use rmcp::model::{CallToolResult, JsonObject, Tool};
use schemars::JsonSchema;
use serde::Deserialize;
use std::collections::HashMap;

use crate::{
    backend::{CreateSandboxSpec, LifecycleProvider, LogsRequest, TargetTransport},
    tools::{SandboxServer, json_ok, parse_args, text_err, text_ok, tool_def},
};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct EmptyParams {}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListImagesParams {
    /// Optional repository/prefix filter (e.g. `ghcr.io/org/sandbox-mcp`)
    pub filter_prefix: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PullImageParams {
    /// Full OCI image reference (e.g. `debian:trixie-slim` or `ghcr.io/org/sandbox-mcp/debian-dev:latest`)
    pub image: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListSandboxesParams {
    /// Include stopped sandboxes (defaults to true)
    pub all: Option<bool>,
    /// Override managed-only filter (only effective if server allows unmanaged access)
    pub managed_only: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CreateSandboxParams {
    /// Sandbox template id (e.g. `debian-slim`, `debian-dev`, `node-pnpm`, `python-uv`, `rust-dev`)
    pub template: Option<String>,
    /// Custom image reference (overrides `template` if set)
    pub image: Option<String>,
    /// Optional sandbox name
    pub name: Option<String>,
    /// Optional command override (argv array); defaults to template command
    pub cmd: Option<Vec<String>>,
    /// Environment variables as `KEY=VALUE` strings
    pub env: Option<Vec<String>>,
    /// Working directory inside the sandbox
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
    /// Network name (e.g. `bridge`, `none`)
    pub network: Option<String>,
    /// Automatically remove sandbox when stopped
    pub auto_remove: Option<bool>,
    /// Additional labels
    pub labels: Option<HashMap<String, String>>,
    /// Start sandbox immediately after creation (defaults to true)
    pub start: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SandboxRefParams {
    /// Sandbox id or name
    pub sandbox: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct StopSandboxParams {
    /// Sandbox id or name
    pub sandbox: String,
    /// Graceful stop timeout in seconds
    pub timeout_secs: Option<i32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RemoveSandboxParams {
    /// Sandbox id or name
    pub sandbox: String,
    /// Force remove even if running
    pub force: Option<bool>,
    /// Also remove anonymous volumes associated with the sandbox
    pub remove_volumes: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SandboxLogsParams {
    /// Sandbox id or name
    pub sandbox: String,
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

pub fn fixed_list_sandboxes_tool() -> Tool {
    tool_def::<EmptyParams>(
        "list_sandboxes",
        "List pre-configured fixed sandbox targets and their live reachability status.",
    )
}

pub fn dynamic_tools() -> Vec<Tool> {
    vec![
        tool_def::<EmptyParams>(
            "list_templates",
            "List available sandbox templates and whether each image is present locally.",
        ),
        tool_def::<ListImagesParams>(
            "list_images",
            "List container images available on the connected runtime backend.",
        ),
        tool_def::<PullImageParams>(
            "pull_image",
            "Pull a container image onto the connected runtime backend.",
        ),
        tool_def::<ListSandboxesParams>(
            "list_sandboxes",
            "List sandboxes on the connected runtime backend.",
        ),
        tool_def::<CreateSandboxParams>(
            "create_sandbox",
            "Create (and by default start) a sandbox from a template id or custom image.",
        ),
        tool_def::<SandboxRefParams>("start_sandbox", "Start a stopped sandbox."),
        tool_def::<StopSandboxParams>("stop_sandbox", "Stop a running sandbox."),
        tool_def::<StopSandboxParams>("restart_sandbox", "Restart a sandbox."),
        tool_def::<RemoveSandboxParams>("remove_sandbox", "Remove a sandbox."),
        tool_def::<SandboxRefParams>(
            "inspect_sandbox",
            "Inspect a sandbox's state, configuration (sensitive env redacted), mounts, labels, and network settings.",
        ),
        tool_def::<SandboxLogsParams>("sandbox_logs", "Fetch stdout/stderr logs from a sandbox."),
    ]
}

pub async fn list_templates(server: &SandboxServer) -> CallToolResult {
    let mut items = Vec::new();
    for tpl in server.templates.list() {
        let local_present = server.backend.image_exists(&tpl.image).await;
        items.push(serde_json::json!({
            "id": tpl.id,
            "default": tpl.id == server.templates.default_id(),
            "description": tpl.description,
            "image": tpl.image,
            "local_present": local_present,
            "default_workdir": tpl.default_workdir,
            "tools": tpl.tools,
        }));
    }
    json_ok(&items)
}

pub async fn list_images(server: &SandboxServer, args: Option<JsonObject>) -> CallToolResult {
    let params: ListImagesParams = match parse_args(args) {
        Ok(v) => v,
        Err(e) => return e,
    };
    match server
        .backend
        .list_images(params.filter_prefix.as_deref())
        .await
    {
        Ok(images) => json_ok(&images),
        Err(e) => text_err(e),
    }
}

pub async fn pull_image(server: &SandboxServer, args: Option<JsonObject>) -> CallToolResult {
    let params: PullImageParams = match parse_args(args) {
        Ok(v) => v,
        Err(e) => return e,
    };
    match server.backend.pull_image(&params.image).await {
        Ok(msg) => text_ok(msg),
        Err(e) => text_err(e),
    }
}

pub async fn list_sandboxes_dynamic(
    server: &SandboxServer,
    args: Option<JsonObject>,
) -> CallToolResult {
    let params: ListSandboxesParams = match parse_args(args) {
        Ok(v) => v,
        Err(e) => return e,
    };
    match server
        .backend
        .list_sandboxes(params.all.unwrap_or(true), params.managed_only)
        .await
    {
        Ok(sandboxes) => json_ok(&sandboxes),
        Err(e) => text_err(e),
    }
}

pub async fn list_sandboxes_fixed(server: &SandboxServer) -> CallToolResult {
    let mut items = Vec::with_capacity(server.config.targets.len());
    for target in &server.config.targets {
        let health = server.backend.check_target(target).await.ok();
        items.push(serde_json::json!({
            "id": target.id,
            "default": server.config.default_target.as_deref() == Some(target.id.as_str()),
            "description": target.description,
            "workdir": target.workdir,
            "reachable": health.as_ref().is_some_and(|h| h.reachable),
            "state": health.as_ref().and_then(|h| h.state.clone()),
            "detail": health.as_ref().and_then(|h| h.detail.clone()),
        }));
    }
    json_ok(&items)
}

pub async fn create_sandbox(server: &SandboxServer, args: Option<JsonObject>) -> CallToolResult {
    let params: CreateSandboxParams = match parse_args(args) {
        Ok(v) => v,
        Err(e) => return e,
    };

    let resolved = match server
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

    match server.backend.create_sandbox(spec).await {
        Ok(res) => json_ok(&res),
        Err(e) => text_err(e),
    }
}

pub async fn start_sandbox(server: &SandboxServer, args: Option<JsonObject>) -> CallToolResult {
    let params: SandboxRefParams = match parse_args(args) {
        Ok(v) => v,
        Err(e) => return e,
    };
    match server.backend.start_sandbox(&params.sandbox).await {
        Ok(msg) => text_ok(msg),
        Err(e) => text_err(e),
    }
}

pub async fn stop_sandbox(server: &SandboxServer, args: Option<JsonObject>) -> CallToolResult {
    let params: StopSandboxParams = match parse_args(args) {
        Ok(v) => v,
        Err(e) => return e,
    };
    match server
        .backend
        .stop_sandbox(&params.sandbox, params.timeout_secs)
        .await
    {
        Ok(msg) => text_ok(msg),
        Err(e) => text_err(e),
    }
}

pub async fn restart_sandbox(server: &SandboxServer, args: Option<JsonObject>) -> CallToolResult {
    let params: StopSandboxParams = match parse_args(args) {
        Ok(v) => v,
        Err(e) => return e,
    };
    match server
        .backend
        .restart_sandbox(&params.sandbox, params.timeout_secs)
        .await
    {
        Ok(msg) => text_ok(msg),
        Err(e) => text_err(e),
    }
}

pub async fn remove_sandbox(server: &SandboxServer, args: Option<JsonObject>) -> CallToolResult {
    let params: RemoveSandboxParams = match parse_args(args) {
        Ok(v) => v,
        Err(e) => return e,
    };
    match server
        .backend
        .remove_sandbox(
            &params.sandbox,
            params.force.unwrap_or(false),
            params.remove_volumes.unwrap_or(false),
        )
        .await
    {
        Ok(msg) => text_ok(msg),
        Err(e) => text_err(e),
    }
}

pub async fn inspect_sandbox(server: &SandboxServer, args: Option<JsonObject>) -> CallToolResult {
    let params: SandboxRefParams = match parse_args(args) {
        Ok(v) => v,
        Err(e) => return e,
    };
    match server.backend.inspect_sandbox(&params.sandbox).await {
        Ok(info) => json_ok(&info),
        Err(e) => text_err(e),
    }
}

pub async fn sandbox_logs(server: &SandboxServer, args: Option<JsonObject>) -> CallToolResult {
    let params: SandboxLogsParams = match parse_args(args) {
        Ok(v) => v,
        Err(e) => return e,
    };
    match server
        .backend
        .sandbox_logs(
            &params.sandbox,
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
        Ok(logs) => text_ok(logs),
        Err(e) => text_err(e),
    }
}
