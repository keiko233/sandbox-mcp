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
    /// Timeout override in seconds (clamped to server max_timeout_secs, default 50s, so partial output returns before ~60s MCP client RPC deadlines)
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
    /// Timeout override in seconds (clamped to server max_timeout_secs, default 50s, so partial output returns before ~60s MCP client RPC deadlines)
    pub timeout_secs: Option<u64>,
}

pub fn tool(single: bool, default_timeout_secs: u64, max_timeout_secs: u64) -> Tool {
    let noun = if single { "the sandbox" } else { "a sandbox" };
    let desc = if max_timeout_secs > 0 {
        format!(
            "Execute a one-shot command inside {noun} (non-TTY, separated stdout/stderr and exit code; default timeout {default_timeout_secs}s, max {max_timeout_secs}s to stay below ~60s MCP client RPC deadlines — use pty_open/pty_read for long-running or --watch commands)."
        )
    } else {
        format!(
            "Execute a one-shot command inside {noun} (non-TTY, separated stdout/stderr and exit code; default timeout {default_timeout_secs}s — use pty_open/pty_read for interactive or long-running commands)."
        )
    };
    if single {
        tool_def::<ExecSingleParams>("exec_command", desc)
    } else {
        tool_def::<ExecMultiParams>("exec_command", desc)
    }
}

fn format_exec_result(res: &ExecResult) -> CallToolResult {
    if !res.timed_out {
        return text_ok(format!(
            "exit_code: {}\n--- stdout ---\n{}\n--- stderr ---\n{}",
            res.exit_code, res.stdout, res.stderr
        ));
    }

    let header = match (res.timeout_clamped, res.requested_timeout_secs) {
        (true, Some(req)) => format!(
            "exit_code: {} (timed out after {}s; requested {}s was clamped to server max_timeout_secs={}s)",
            res.exit_code, res.effective_timeout_secs, req, res.effective_timeout_secs
        ),
        _ => format!(
            "exit_code: {} (timed out after {}s)",
            res.exit_code, res.effective_timeout_secs
        ),
    };

    text_ok(format!(
        "{header}\n--- stdout ---\n{}\n--- stderr ---\n{}\n--- timeout ---\nCommand did not finish within {}s (capped below ~60s MCP client RPC deadlines) and partial output above was preserved. For long-running builds, installs, or `--watch` loops, poll in shorter steps or use `pty_open` / `pty_write` / `pty_read`.",
        res.stdout, res.stderr, res.effective_timeout_secs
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
        // or failing checks) or a soft execution timeout is a structured command
        // outcome, not an MCP transport/tool error.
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
            effective_timeout_secs: 30,
            ..Default::default()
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
            effective_timeout_secs: 30,
            ..Default::default()
        });
        assert_ne!(res.is_error, Some(true));
        assert_eq!(
            first_text(&res),
            "exit_code: 1\n--- stdout ---\n\n--- stderr ---\npattern not found\n"
        );
    }

    #[test]
    fn timed_out_command_preserves_partial_output_and_clamped_notice() {
        let res = format_exec_result(&ExecResult {
            exit_code: 124,
            stdout: "check 1/3 passed\n".into(),
            stderr: "waiting for check 2...\n".into(),
            timed_out: true,
            effective_timeout_secs: 50,
            requested_timeout_secs: Some(180),
            timeout_clamped: true,
        });
        assert_ne!(res.is_error, Some(true));
        let txt = first_text(&res);
        assert!(txt.starts_with(
            "exit_code: 124 (timed out after 50s; requested 180s was clamped to server max_timeout_secs=50s)"
        ));
        assert!(txt.contains("check 1/3 passed\n"));
        assert!(txt.contains("waiting for check 2...\n"));
        assert!(txt.contains("pty_open"));
    }
}
