use rmcp::model::{CallToolResult, JsonObject, Tool};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::{
    pty::OpenSessionParams,
    tools::{SandboxServer, json_ok, parse_args, text_err, text_ok, tool_def},
};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PtyOpenSingleParams {
    /// Optional executable argv to launch in the PTY (defaults to interactive bash/sh)
    pub command: Option<Vec<String>>,
    /// Working directory inside the sandbox
    pub workdir: Option<String>,
    /// Extra environment variables (`KEY=VALUE`)
    pub env: Option<Vec<String>>,
    /// User to run the session as
    pub user: Option<String>,
    /// Terminal width in columns
    pub cols: Option<u16>,
    /// Terminal height in rows
    pub rows: Option<u16>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PtyOpenMultiParams {
    /// Target sandbox id (fixed-multi) or container name/id (dynamic)
    pub sandbox: Option<String>,
    /// Optional executable argv to launch in the PTY (defaults to interactive bash/sh)
    pub command: Option<Vec<String>>,
    /// Working directory inside the sandbox
    pub workdir: Option<String>,
    /// Extra environment variables (`KEY=VALUE`)
    pub env: Option<Vec<String>>,
    /// User to run the session as
    pub user: Option<String>,
    /// Terminal width in columns
    pub cols: Option<u16>,
    /// Terminal height in rows
    pub rows: Option<u16>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PtyWriteParams {
    /// PTY session id returned by `pty_open`
    pub session_id: String,
    /// Raw input to write (include `\n` for Enter, `\x03` for Ctrl-C, `\x04` for Ctrl-D)
    pub data: String,
    /// Optionally wait up to this many ms (max 30000) and return new output inline
    pub wait_ms: Option<u64>,
    /// Strip ANSI escape codes from inline output (defaults to true)
    pub strip_ansi: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PtyReadParams {
    /// PTY session id returned by `pty_open`
    pub session_id: String,
    /// Byte cursor offset returned by the previous read (defaults to 0)
    pub cursor: Option<u64>,
    /// Wait up to this many ms (max 30000) for new output before returning
    pub timeout_ms: Option<u64>,
    /// Strip ANSI escape codes from returned output (defaults to true)
    pub strip_ansi: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PtyResizeParams {
    /// PTY session id returned by `pty_open`
    pub session_id: String,
    /// Terminal width in columns
    pub cols: u16,
    /// Terminal height in rows
    pub rows: u16,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PtyCloseParams {
    /// PTY session id returned by `pty_open`
    pub session_id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PtyListParams {
    /// Optional target sandbox id filter
    pub sandbox: Option<String>,
}

pub fn tools(single: bool) -> Vec<Tool> {
    let mut out = vec![
        if single {
            tool_def::<PtyOpenSingleParams>(
                "pty_open",
                "Open a persistent interactive PTY session inside the sandbox (keeps shell state, supports TUI/REPL/long-running commands).",
            )
        } else {
            tool_def::<PtyOpenMultiParams>(
                "pty_open",
                "Open a persistent interactive PTY session inside a sandbox (keeps shell state, supports TUI/REPL/long-running commands).",
            )
        },
        tool_def::<PtyWriteParams>(
            "pty_write",
            "Write input or control sequences (e.g. `\\n`, `\\x03` Ctrl-C) to an open PTY session, optionally capturing immediate output.",
        ),
        tool_def::<PtyReadParams>(
            "pty_read",
            "Read buffered output from a PTY session incrementally starting from `cursor`.",
        ),
        tool_def::<PtyResizeParams>("pty_resize", "Resize an open PTY session's terminal size."),
        tool_def::<PtyCloseParams>("pty_close", "Close and remove a PTY session."),
    ];
    if !single {
        out.push(tool_def::<PtyListParams>(
            "pty_list",
            "List active PTY sessions (optionally filtered by sandbox id).",
        ));
    }
    out
}

pub async fn pty_open(server: &SandboxServer, args: Option<JsonObject>) -> CallToolResult {
    let (sandbox, params) = if server.config.is_fixed_single() {
        let p: PtyOpenSingleParams = match parse_args(args) {
            Ok(v) => v,
            Err(e) => return e,
        };
        (
            None,
            OpenSessionParams {
                command: p.command,
                workdir: p.workdir,
                env: p.env,
                user: p.user,
                cols: p.cols,
                rows: p.rows,
            },
        )
    } else {
        let p: PtyOpenMultiParams = match parse_args(args) {
            Ok(v) => v,
            Err(e) => return e,
        };
        (
            p.sandbox,
            OpenSessionParams {
                command: p.command,
                workdir: p.workdir,
                env: p.env,
                user: p.user,
                cols: p.cols,
                rows: p.rows,
            },
        )
    };

    let target = match server.resolve_target(sandbox.as_deref()) {
        Ok(t) => t,
        Err(e) => return text_err(e),
    };

    match server
        .pty
        .open_session(&server.backend, &target, params)
        .await
    {
        Ok(summary) => json_ok(&summary),
        Err(e) => text_err(e),
    }
}

pub async fn pty_write(server: &SandboxServer, args: Option<JsonObject>) -> CallToolResult {
    let p: PtyWriteParams = match parse_args(args) {
        Ok(v) => v,
        Err(e) => return e,
    };

    match server
        .pty
        .write_session(
            &p.session_id,
            &p.data,
            p.wait_ms,
            p.strip_ansi.unwrap_or(true),
        )
        .await
    {
        Ok(res) => json_ok(&res),
        Err(e) => text_err(e),
    }
}

pub async fn pty_read(server: &SandboxServer, args: Option<JsonObject>) -> CallToolResult {
    let p: PtyReadParams = match parse_args(args) {
        Ok(v) => v,
        Err(e) => return e,
    };

    match server
        .pty
        .read_session(
            &p.session_id,
            p.cursor,
            p.timeout_ms,
            p.strip_ansi.unwrap_or(true),
        )
        .await
    {
        Ok(res) => json_ok(&res),
        Err(e) => text_err(e),
    }
}

pub async fn pty_resize(server: &SandboxServer, args: Option<JsonObject>) -> CallToolResult {
    let p: PtyResizeParams = match parse_args(args) {
        Ok(v) => v,
        Err(e) => return e,
    };

    match server
        .pty
        .resize_session(&p.session_id, p.cols, p.rows)
        .await
    {
        Ok(()) => text_ok(format!("resized {} to {}x{}", p.session_id, p.cols, p.rows)),
        Err(e) => text_err(e),
    }
}

pub async fn pty_close(server: &SandboxServer, args: Option<JsonObject>) -> CallToolResult {
    let p: PtyCloseParams = match parse_args(args) {
        Ok(v) => v,
        Err(e) => return e,
    };

    match server.pty.close_session(&p.session_id).await {
        Ok(()) => text_ok(format!("closed PTY session {}", p.session_id)),
        Err(e) => text_err(e),
    }
}

pub async fn pty_list(server: &SandboxServer, args: Option<JsonObject>) -> CallToolResult {
    let p: PtyListParams = match parse_args(args) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let sessions = server.pty.list_sessions(p.sandbox.as_deref()).await;
    json_ok(&sessions)
}
