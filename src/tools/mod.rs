mod exec;
mod fs;
mod lifecycle;
mod pty;

use rmcp::{
    ErrorData as McpError, ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, JsonObject,
        ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
    },
    service::{RequestContext, RoleServer},
};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use std::{borrow::Cow, collections::HashMap, sync::Arc, time::Instant};

use crate::{
    backend::docker::DockerBackend,
    config::{Config, TargetSpec},
    pty::PtyManager,
    templates::TemplateRegistry,
};

#[derive(Clone)]
pub struct SandboxServer {
    pub(super) config: Arc<Config>,
    pub(super) backend: DockerBackend,
    pub(super) templates: TemplateRegistry,
    pub(super) pty: PtyManager,
    tools: Arc<Vec<Tool>>,
}

impl SandboxServer {
    pub fn new(
        config: Arc<Config>,
        backend: DockerBackend,
        templates: TemplateRegistry,
        pty: PtyManager,
    ) -> Self {
        let tools = build_tool_list(&config);
        Self {
            config,
            backend,
            templates,
            pty,
            tools: Arc::new(tools),
        }
    }

    pub(super) fn resolve_target(&self, requested: Option<&str>) -> Result<TargetSpec, String> {
        if self.config.is_fixed() {
            return self
                .config
                .resolve_target(requested)
                .cloned()
                .map_err(|e| e.to_string());
        }

        let name = requested
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "missing required parameter 'sandbox'".to_string())?;

        Ok(TargetSpec {
            id: name.to_string(),
            container: name.to_string(),
            description: None,
            workdir: None,
            default_user: None,
            shell: None,
            env: HashMap::new(),
            backend: None,
        })
    }

    fn build_instructions(&self) -> String {
        let timeout_hint = if self.config.max_timeout_secs > 0 {
            format!(
                " One-shot `exec_command` calls are capped at {}s (default {}s) so partial output returns before ~60s MCP client RPC deadlines; use `pty_open` / `pty_write` / `pty_read` for long-running builds or `--watch` commands.",
                self.config.max_timeout_secs, self.config.timeout_secs
            )
        } else {
            String::new()
        };

        if self.config.is_fixed_single() {
            let target = self
                .config
                .single_target()
                .map(|t| t.id.as_str())
                .unwrap_or("default");
            format!(
                "Sandbox MCP server (mode=fixed-single, target={target}). Lifecycle management tools are disabled; use exec_command, persistent PTY tools (pty_*), and file tools (read_file, write_file, list_dir) directly without specifying a sandbox id.{timeout_hint}"
            )
        } else if self.config.is_fixed_multi() {
            let ids = self
                .config
                .targets
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "Sandbox MCP server (mode=fixed-multi, targets=[{ids}]). Lifecycle management tools are disabled; call list_sandboxes to inspect configured targets, and use exec_command, pty_*, and file tools with the `sandbox` parameter.{timeout_hint}"
            )
        } else {
            format!(
                "Sandbox MCP server (mode=dynamic): manage sandbox lifecycle (templates, images, create/start/stop/restart/remove/inspect/logs), execute commands, open persistent PTY sessions, and read/write files inside sandboxes.{timeout_hint}"
            )
        }
    }
}

fn build_tool_list(cfg: &Config) -> Vec<Tool> {
    let mut tools = Vec::new();
    let single = cfg.is_fixed_single();

    if cfg.is_dynamic() {
        tools.extend(lifecycle::dynamic_tools());
    } else if cfg.is_fixed_multi() {
        tools.push(lifecycle::fixed_list_sandboxes_tool());
    }

    tools.push(exec::tool(single, cfg.timeout_secs, cfg.max_timeout_secs));
    tools.extend(pty::tools(single));
    tools.extend(fs::tools(single));
    tools
}

pub(super) fn tool_def<T: JsonSchema>(
    name: &'static str,
    description: impl Into<Cow<'static, str>>,
) -> Tool {
    let schema = schemars::schema_for!(T);
    let mut obj = serde_json::to_value(schema)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    obj.remove("$schema");
    obj.entry("type".to_string())
        .or_insert_with(|| serde_json::Value::String("object".into()));
    obj.values_mut().for_each(simplify_schema);
    Tool::new(name, description, Arc::new(obj))
}

/// Gemini accepts only an OpenAPI-like subset of JSON Schema: `type` must be a
/// single string and the `uint*` formats are unknown. Optional parameters are
/// already expressed by their absence from `required`.
fn simplify_schema(value: &mut serde_json::Value) {
    use serde_json::Value;
    match value {
        Value::Object(map) => {
            if let Some(Value::Array(types)) = map.get("type") {
                let mut non_null = types.iter().filter(|t| *t != "null");
                if let (Some(only), None) = (non_null.next(), non_null.next()) {
                    let only = only.clone();
                    map.insert("type".into(), only);
                }
            }
            if let Some(Value::Array(variants)) = map.get_mut("enum") {
                variants.retain(|v| !v.is_null());
            }
            if map
                .get("format")
                .and_then(Value::as_str)
                .is_some_and(|f| f.starts_with("uint"))
            {
                map.remove("format");
            }
            map.values_mut().for_each(simplify_schema);
        }
        Value::Array(items) => items.iter_mut().for_each(simplify_schema),
        _ => {}
    }
}

pub(super) fn parse_args<T: DeserializeOwned>(
    arguments: Option<JsonObject>,
) -> Result<T, CallToolResult> {
    let value = serde_json::Value::Object(arguments.unwrap_or_default());
    serde_json::from_value(value).map_err(|e| text_err(format!("invalid tool arguments: {e}")))
}

pub(super) fn json_ok<T: serde::Serialize>(val: &T) -> CallToolResult {
    match serde_json::to_string_pretty(val) {
        Ok(s) => CallToolResult::success(vec![ContentBlock::text(s)]),
        Err(e) => CallToolResult::error(vec![ContentBlock::text(format!(
            "serialization error: {e}"
        ))]),
    }
}

pub(super) fn text_ok(msg: impl Into<String>) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(msg.into())])
}

pub(super) fn text_err(err: impl std::fmt::Display) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(err.to_string())])
}

impl ServerHandler for SandboxServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_instructions(self.build_instructions())
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.tools.iter().find(|t| t.name == name).cloned()
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult {
            tools: (*self.tools).clone(),
            ..Default::default()
        })
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let name = request.name.as_ref();
        if !self.tools.iter().any(|t| t.name == name) {
            return Err(McpError::invalid_params(
                format!(
                    "tool '{name}' is not available in mode '{}'",
                    self.config.mode_label()
                ),
                None,
            ));
        }

        let started = Instant::now();
        let audit_target = request
            .arguments
            .as_ref()
            .and_then(|m| m.get("sandbox"))
            .and_then(|v| v.as_str())
            .map(str::to_string);

        let result = match name {
            // Dynamic lifecycle tools
            "list_templates" => lifecycle::list_templates(self).await,
            "list_images" => lifecycle::list_images(self, request.arguments).await,
            "pull_image" => lifecycle::pull_image(self, request.arguments).await,
            "create_sandbox" => lifecycle::create_sandbox(self, request.arguments).await,
            "start_sandbox" => lifecycle::start_sandbox(self, request.arguments).await,
            "stop_sandbox" => lifecycle::stop_sandbox(self, request.arguments).await,
            "restart_sandbox" => lifecycle::restart_sandbox(self, request.arguments).await,
            "remove_sandbox" => lifecycle::remove_sandbox(self, request.arguments).await,
            "inspect_sandbox" => lifecycle::inspect_sandbox(self, request.arguments).await,
            "sandbox_logs" => lifecycle::sandbox_logs(self, request.arguments).await,

            // Discovery (dynamic & fixed-multi)
            "list_sandboxes" => {
                if self.config.is_dynamic() {
                    lifecycle::list_sandboxes_dynamic(self, request.arguments).await
                } else {
                    lifecycle::list_sandboxes_fixed(self).await
                }
            }

            // One-shot exec
            "exec_command" => exec::exec_command(self, request.arguments).await,

            // Persistent PTY sessions
            "pty_open" => pty::pty_open(self, request.arguments).await,
            "pty_write" => pty::pty_write(self, request.arguments).await,
            "pty_read" => pty::pty_read(self, request.arguments).await,
            "pty_resize" => pty::pty_resize(self, request.arguments).await,
            "pty_close" => pty::pty_close(self, request.arguments).await,
            "pty_list" => pty::pty_list(self, request.arguments).await,

            // Filesystem operations
            "read_file" => fs::read_file(self, request.arguments).await,
            "write_file" => fs::write_file(self, request.arguments).await,
            "list_dir" => fs::list_dir(self, request.arguments).await,

            _ => text_err(format!("unknown tool '{name}'")),
        };

        let is_err = result.is_error.unwrap_or(false);
        tracing::info!(
            tool = %name,
            mode = %self.config.mode_label(),
            target = ?audit_target,
            elapsed_ms = started.elapsed().as_millis() as u64,
            ok = !is_err,
            "mcp tool call"
        );

        Ok(CallToolResponse::Complete(result))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{BackendKind, FixedTopology, SandboxMode};

    fn make_config(mode: SandboxMode, topology: Option<FixedTopology>) -> Config {
        let mut cfg = Config {
            config_file: None,
            mode,
            topology,
            backend: BackendKind::Docker,
            default_target: None,
            target_container: None,
            target_id: None,
            target_description: None,
            target_workdir: None,
            target_user: None,
            target_shell: None,
            bind: "127.0.0.1:8080".into(),
            public_url: "http://localhost:8080".into(),
            timeout_secs: 30,
            max_timeout_secs: 50,
            max_output_bytes: 65_536,
            cors_allowed_origins: vec![],
            stateless_mode: true,
            json_response: true,
            session_keep_alive_secs: 3600,
            sse_keep_alive_secs: 15,
            max_request_body_bytes: 16_777_216,
            oauth_enabled: false,
            oauth_password: None,
            bearer_token: None,
            auth_allowlist_cidrs: vec![],
            auth_allowlist_only: false,
            trust_proxy_headers: false,
            access_token_ttl_secs: 3600,
            refresh_token_ttl_secs: 3600,
            oauth_state_file: None,
            docker_host: None,
            docker_managed_only: true,
            sandbox_templates_file: None,
            sandbox_default_template: "debian".into(),
            sandbox_default_workdir: "/workspace".into(),
            sandbox_default_network: "bridge".into(),
            sandbox_default_memory_mb: 2048,
            sandbox_default_cpus: 2.0,
            sandbox_default_pids_limit: 512,
            sandbox_default_auto_remove: false,
            sandbox_workspace_host_dir: None,
            pty_max_sessions_per_target: 4,
            pty_idle_timeout_secs: 1800,
            pty_buffer_bytes: 262_144,
            pty_default_cols: 120,
            pty_default_rows: 32,
            targets: vec![],
        };
        if mode == SandboxMode::Fixed {
            cfg.targets.push(TargetSpec {
                id: "dev".into(),
                container: "sandbox-dev".into(),
                description: None,
                workdir: Some("/workspace".into()),
                default_user: None,
                shell: None,
                env: HashMap::new(),
                backend: None,
            });
            if topology == Some(FixedTopology::Multi) {
                cfg.targets.push(TargetSpec {
                    id: "alpine".into(),
                    container: "sandbox-alpine".into(),
                    description: None,
                    workdir: Some("/work".into()),
                    default_user: None,
                    shell: Some("/bin/sh".into()),
                    env: HashMap::new(),
                    backend: None,
                });
            }
        }
        cfg
    }

    fn schema_has_prop(tools: &[Tool], tool_name: &str, prop: &str) -> bool {
        let tool = tools.iter().find(|t| t.name == tool_name).unwrap();
        tool.input_schema
            .get("properties")
            .and_then(|v| v.as_object())
            .is_some_and(|m| m.contains_key(prop))
    }

    #[test]
    fn tool_schemas_avoid_constructs_gemini_rejects() {
        for (mode, topology) in [
            (SandboxMode::Dynamic, None),
            (SandboxMode::Fixed, Some(FixedTopology::Single)),
            (SandboxMode::Fixed, Some(FixedTopology::Multi)),
        ] {
            for tool in build_tool_list(&make_config(mode, topology)) {
                let schema = serde_json::to_string(&tool.input_schema).unwrap();
                for banned in [
                    r#""type":["#,
                    r#""format":"uint"#,
                    "anyOf",
                    "oneOf",
                    "$ref",
                    "null",
                ] {
                    assert!(!schema.contains(banned), "{}: {schema}", tool.name);
                }
            }
        }
    }

    #[test]
    fn fixed_single_exposes_minimal_tools_without_sandbox_param() {
        let cfg = make_config(SandboxMode::Fixed, Some(FixedTopology::Single));
        let tools = build_tool_list(&cfg);
        let names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();

        assert!(!names.contains(&"list_sandboxes"));
        assert!(!names.contains(&"create_sandbox"));
        assert!(!names.contains(&"remove_sandbox"));
        assert!(!names.contains(&"list_templates"));
        assert!(!names.contains(&"pty_list"));

        for expected in [
            "exec_command",
            "pty_open",
            "pty_write",
            "pty_read",
            "pty_resize",
            "pty_close",
            "read_file",
            "write_file",
            "list_dir",
        ] {
            assert!(names.contains(&expected), "missing {expected}");
        }

        assert!(!schema_has_prop(&tools, "exec_command", "sandbox"));
        assert!(!schema_has_prop(&tools, "pty_open", "sandbox"));
        assert!(!schema_has_prop(&tools, "read_file", "sandbox"));
        assert!(!schema_has_prop(&tools, "write_file", "sandbox"));
        assert!(!schema_has_prop(&tools, "list_dir", "sandbox"));

        let exec_tool = tools.iter().find(|t| t.name == "exec_command").unwrap();
        let desc = exec_tool.description.as_deref().unwrap_or_default();
        assert!(desc.contains("default timeout 30s, max 50s"));
    }

    #[test]
    fn fixed_multi_adds_discovery_without_lifecycle_mutations() {
        let cfg = make_config(SandboxMode::Fixed, Some(FixedTopology::Multi));
        let tools = build_tool_list(&cfg);
        let names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();

        assert!(names.contains(&"list_sandboxes"));
        assert!(names.contains(&"pty_list"));
        assert!(!names.contains(&"create_sandbox"));
        assert!(!names.contains(&"stop_sandbox"));
        assert!(!names.contains(&"remove_sandbox"));
        assert!(!names.contains(&"pull_image"));
        assert!(schema_has_prop(&tools, "exec_command", "sandbox"));
        assert!(schema_has_prop(&tools, "pty_open", "sandbox"));
        assert!(schema_has_prop(&tools, "read_file", "sandbox"));
    }

    #[test]
    fn dynamic_exposes_full_lifecycle_and_ops_tools() {
        let cfg = make_config(SandboxMode::Dynamic, None);
        let tools = build_tool_list(&cfg);
        let names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();

        for expected in [
            "list_templates",
            "list_images",
            "pull_image",
            "list_sandboxes",
            "create_sandbox",
            "start_sandbox",
            "stop_sandbox",
            "restart_sandbox",
            "remove_sandbox",
            "inspect_sandbox",
            "sandbox_logs",
            "exec_command",
            "pty_open",
            "pty_list",
            "read_file",
            "write_file",
            "list_dir",
        ] {
            assert!(names.contains(&expected), "missing {expected}");
        }
        assert!(schema_has_prop(&tools, "exec_command", "sandbox"));
    }
}
