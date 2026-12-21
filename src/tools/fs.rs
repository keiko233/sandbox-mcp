use rmcp::model::{CallToolResult, JsonObject, Tool};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::{
    backend::{LineRange, TargetTransport},
    tools::{SandboxServer, parse_args, text_err, text_ok, tool_def},
};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadFileSingleParams {
    /// Absolute path or path relative to sandbox working directory
    pub path: String,
    /// Optional 1-indexed start line
    pub start_line: Option<usize>,
    /// Optional 1-indexed end line (inclusive)
    pub end_line: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadFileMultiParams {
    /// Target sandbox id (fixed-multi) or container name/id (dynamic)
    pub sandbox: Option<String>,
    /// Absolute path or path relative to sandbox working directory
    pub path: String,
    /// Optional 1-indexed start line
    pub start_line: Option<usize>,
    /// Optional 1-indexed end line (inclusive)
    pub end_line: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WriteFileSingleParams {
    /// Absolute path or path relative to sandbox working directory
    pub path: String,
    /// Full file content to write
    pub content: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WriteFileMultiParams {
    /// Target sandbox id (fixed-multi) or container name/id (dynamic)
    pub sandbox: Option<String>,
    /// Absolute path or path relative to sandbox working directory
    pub path: String,
    /// Full file content to write
    pub content: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListDirSingleParams {
    /// Directory path (defaults to `.` relative to sandbox working directory)
    pub path: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListDirMultiParams {
    /// Target sandbox id (fixed-multi) or container name/id (dynamic)
    pub sandbox: Option<String>,
    /// Directory path (defaults to `.` relative to sandbox working directory)
    pub path: Option<String>,
}

pub fn tools(single: bool) -> Vec<Tool> {
    if single {
        vec![
            tool_def::<ReadFileSingleParams>(
                "read_file",
                "Read a text file from inside the sandbox.",
            ),
            tool_def::<WriteFileSingleParams>(
                "write_file",
                "Write or overwrite a file inside the sandbox (creating parent directories if needed).",
            ),
            tool_def::<ListDirSingleParams>(
                "list_dir",
                "List entries in a directory inside the sandbox.",
            ),
        ]
    } else {
        vec![
            tool_def::<ReadFileMultiParams>("read_file", "Read a text file from inside a sandbox."),
            tool_def::<WriteFileMultiParams>(
                "write_file",
                "Write or overwrite a file inside a sandbox (creating parent directories if needed).",
            ),
            tool_def::<ListDirMultiParams>(
                "list_dir",
                "List entries in a directory inside a sandbox.",
            ),
        ]
    }
}

pub async fn read_file(server: &SandboxServer, args: Option<JsonObject>) -> CallToolResult {
    let (sandbox, path, start_line, end_line) = if server.config.is_fixed_single() {
        let p: ReadFileSingleParams = match parse_args(args) {
            Ok(v) => v,
            Err(e) => return e,
        };
        (None, p.path, p.start_line, p.end_line)
    } else {
        let p: ReadFileMultiParams = match parse_args(args) {
            Ok(v) => v,
            Err(e) => return e,
        };
        (p.sandbox, p.path, p.start_line, p.end_line)
    };

    let target = match server.resolve_target(sandbox.as_deref()) {
        Ok(t) => t,
        Err(e) => return text_err(e),
    };

    match server
        .backend
        .read_file(
            &target,
            &path,
            LineRange {
                start_line,
                end_line,
            },
        )
        .await
    {
        Ok(content) => text_ok(content),
        Err(e) => text_err(e),
    }
}

pub async fn write_file(server: &SandboxServer, args: Option<JsonObject>) -> CallToolResult {
    let (sandbox, path, content) = if server.config.is_fixed_single() {
        let p: WriteFileSingleParams = match parse_args(args) {
            Ok(v) => v,
            Err(e) => return e,
        };
        (None, p.path, p.content)
    } else {
        let p: WriteFileMultiParams = match parse_args(args) {
            Ok(v) => v,
            Err(e) => return e,
        };
        (p.sandbox, p.path, p.content)
    };

    let target = match server.resolve_target(sandbox.as_deref()) {
        Ok(t) => t,
        Err(e) => return text_err(e),
    };

    match server
        .backend
        .write_file(&target, &path, content.as_bytes())
        .await
    {
        Ok(report) => text_ok(format!(
            "wrote {} bytes to {}:{}",
            report.bytes_written, report.target, report.path
        )),
        Err(e) => text_err(e),
    }
}

pub async fn list_dir(server: &SandboxServer, args: Option<JsonObject>) -> CallToolResult {
    let (sandbox, path) = if server.config.is_fixed_single() {
        let p: ListDirSingleParams = match parse_args(args) {
            Ok(v) => v,
            Err(e) => return e,
        };
        (None, p.path)
    } else {
        let p: ListDirMultiParams = match parse_args(args) {
            Ok(v) => v,
            Err(e) => return e,
        };
        (p.sandbox, p.path)
    };

    let target = match server.resolve_target(sandbox.as_deref()) {
        Ok(t) => t,
        Err(e) => return text_err(e),
    };

    match server
        .backend
        .list_dir(&target, path.as_deref().unwrap_or("."))
        .await
    {
        Ok(out) => text_ok(out),
        Err(e) => text_err(e),
    }
}
