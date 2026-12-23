use rmcp::model::{CallToolResult, JsonObject, Tool};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::{
    backend::{ExecRequest, ExecResult, TargetTransport},
    tools::{SandboxServer, parse_args, text_err, text_ok, tool_def},
};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ExecSingleParams {
    /// Shell command string (run via `sh -c`) when `shell` is true, or executable when `shell` is false
    pub command: Option<String>,
    /// Explicit argv array (overrides `command` if set; avoids shell interpretation)
    pub argv: Option<Vec<String>>,
    /// Run `command` through `sh -c` (defaults to true)
    pub shell: Option<bool>,
    /// Working directory inside the sandbox
    pub workdir: Option<String>,
    /// Extra environment variables (`KEY=VALUE`)
    pub env: Option<Vec<String>>,
    /// User to run the command as (e.g. `root`, `1000:1000`)
    pub user: Option<String>,
    /// Timeout override in seconds
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ExecMultiParams {
    /// Target sandbox id (fixed-multi) or container name/id (dynamic)
    pub sandbox: Option<String>,
    /// Shell command string (run via `sh -c`) when `shell` is true, or executable when `shell` is false
    pub command: Option<String>,
    /// Explicit argv array (overrides `command` if set; avoids shell interpretation)
    pub argv: Option<Vec<String>>,
    /// Run `command` through `sh -c` (defaults to true)
    pub shell: Option<bool>,
    /// Working directory inside the sandbox
    pub workdir: Option<String>,
    /// Extra environment variables (`KEY=VALUE`)
    pub env: Option<Vec<String>>,
    /// User to run the command as (e.g. `root`, `1000:1000`)
    pub user: Option<String>,
    /// Timeout override in seconds
    pub timeout_secs: Option<u64>,
}

pub fn tool(single: bool) -> Tool {
    if single {
        tool_def::<ExecSingleParams>(
            "exec_command",
            "Execute a one-shot command inside the sandbox (non-TTY, separated stdout/stderr and exit code).",
        )
    } else {
        tool_def::<ExecMultiParams>(
            "exec_command",
            "Execute a one-shot command inside a sandbox (non-TTY, separated stdout/stderr and exit code).",
        )
    }
}

fn format_exec_result(res: &ExecResult) -> CallToolResult {
    text_ok(format!(
        "exit_code: {}\n--- stdout ---\n{}\n--- stderr ---\n{}",
        res.exit_code, res.stdout, res.stderr
    ))
}

pub async fn exec_command(server: &SandboxServer, args: Option<JsonObject>) -> CallToolResult {
    let (sandbox, command, argv, shell, workdir, env, user, timeout_secs) =
        if server.config.is_fixed_single() {
            let p: ExecSingleParams = match parse_args(args) {
                Ok(v) => v,
                Err(e) => return e,
            };
            (
                None,
                p.command,
                p.argv,
                p.shell,
                p.workdir,
                p.env,
                p.user,
                p.timeout_secs,
            )
        } else {
            let p: ExecMultiParams = match parse_args(args) {
                Ok(v) => v,
                Err(e) => return e,
            };
            (
                p.sandbox,
                p.command,
                p.argv,
                p.shell,
                p.workdir,
                p.env,
                p.user,
                p.timeout_secs,
            )
        };

    let target = match server.resolve_target(sandbox.as_deref()) {
        Ok(t) => t,
        Err(e) => return text_err(e),
    };

    let cmd = if let Some(argv) = argv.filter(|v| !v.is_empty()) {
        argv
    } else if let Some(command) = command.filter(|s| !s.is_empty()) {
        if shell.unwrap_or(true) {
            vec!["sh".into(), "-c".into(), command]
        } else {
            vec![command]
        }
    } else {
        return text_err("either 'command' or 'argv' must be provided");
    };

    match server
        .backend
        .exec_command(
            &target,
            ExecRequest {
                command: cmd,
                workdir,
                env,
                user,
                timeout_secs,
            },
        )
        .await
    {
        // A completed child process with a non-zero exit code (e.g. `grep` no-match
        // or failing checks) is a normal command outcome, not an MCP tool error.
        Ok(res) => format_exec_result(&res),
        Err(e) => text_err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn first_text(result: &CallToolResult) -> &str {
        result.content[0]
            .as_text()
            .expect("expected text content block")
            .text
            .as_str()
    }

    #[test]
    fn zero_exit_code_returns_success_result() {
        let res = format_exec_result(&ExecResult {
            exit_code: 0,
            stdout: "hello\n".into(),
            stderr: String::new(),
        });
        assert_ne!(res.is_error, Some(true));
        assert_eq!(
            first_text(&res),
            "exit_code: 0\n--- stdout ---\nhello\n\n--- stderr ---\n"
        );
    }

    #[test]
    fn nonzero_exit_code_returns_normal_tool_result() {
        let res = format_exec_result(&ExecResult {
            exit_code: 1,
            stdout: String::new(),
            stderr: "pattern not found\n".into(),
        });
        assert_ne!(res.is_error, Some(true));
        assert_eq!(
            first_text(&res),
            "exit_code: 1\n--- stdout ---\n\n--- stderr ---\npattern not found\n"
        );
    }
}
