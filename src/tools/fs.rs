use base64::{
    Engine as _, alphabet,
    engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig},
};
use rmcp::model::{CallToolResult, JsonObject, Tool};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::{
    backend::{LineRange, TargetTransport, WriteFileOptions},
    tools::{SandboxServer, parse_args, text_err, text_ok, tool_def},
};

const BASE64_LENIENT: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
// Inlined and without per-variant docs so the schema stays a plain string enum
// instead of `$ref` + `oneOf`, which Gemini rejects.
#[schemars(inline)]
pub enum WriteEncoding {
    #[default]
    Utf8,
    Base64,
}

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
    /// File content to write (UTF-8 text or base64 when `encoding` is `"base64"`)
    pub content: String,
    /// Append to the target file instead of overwriting it (defaults to false)
    pub append: Option<bool>,
    /// Content encoding: `"utf8"` (default) or `"base64"`
    pub encoding: Option<WriteEncoding>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WriteFileMultiParams {
    /// Target sandbox id (fixed-multi) or container name/id (dynamic)
    pub sandbox: Option<String>,
    /// Absolute path or path relative to sandbox working directory
    pub path: String,
    /// File content to write (UTF-8 text or base64 when `encoding` is `"base64"`)
    pub content: String,
    /// Append to the target file instead of overwriting it (defaults to false)
    pub append: Option<bool>,
    /// Content encoding: `"utf8"` (default) or `"base64"`
    pub encoding: Option<WriteEncoding>,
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
                "Write, overwrite, or append to a file inside the sandbox (supports utf8 and base64 encoding; creates parent directories if needed).",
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
                "Write, overwrite, or append to a file inside a sandbox (supports utf8 and base64 encoding; creates parent directories if needed).",
            ),
            tool_def::<ListDirMultiParams>(
                "list_dir",
                "List entries in a directory inside a sandbox.",
            ),
        ]
    }
}

fn decode_write_content(content: &str, encoding: WriteEncoding) -> Result<Vec<u8>, String> {
    match encoding {
        WriteEncoding::Utf8 => Ok(content.as_bytes().to_vec()),
        WriteEncoding::Base64 => {
            let cleaned: Vec<u8> = content
                .bytes()
                .filter(|b| !b.is_ascii_whitespace())
                .collect();
            BASE64_LENIENT
                .decode(&cleaned)
                .map_err(|e| format!("invalid base64 content: {e}"))
        }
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
    let (sandbox, path, content, append, encoding) = if server.config.is_fixed_single() {
        let p: WriteFileSingleParams = match parse_args(args) {
            Ok(v) => v,
            Err(e) => return e,
        };
        (
            None,
            p.path,
            p.content,
            p.append.unwrap_or(false),
            p.encoding.unwrap_or_default(),
        )
    } else {
        let p: WriteFileMultiParams = match parse_args(args) {
            Ok(v) => v,
            Err(e) => return e,
        };
        (
            p.sandbox,
            p.path,
            p.content,
            p.append.unwrap_or(false),
            p.encoding.unwrap_or_default(),
        )
    };

    let bytes = match decode_write_content(&content, encoding) {
        Ok(b) => b,
        Err(e) => return text_err(e),
    };

    let target = match server.resolve_target(sandbox.as_deref()) {
        Ok(t) => t,
        Err(e) => return text_err(e),
    };

    match server
        .backend
        .write_file(&target, &path, &bytes, WriteFileOptions { append })
        .await
    {
        Ok(report) => {
            let verb = if report.appended { "appended" } else { "wrote" };
            text_ok(format!(
                "{verb} {} bytes to {}:{}",
                report.bytes_written, report.target, report.path
            ))
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_utf8_returns_raw_bytes() {
        assert_eq!(
            decode_write_content("hello 世界\n", WriteEncoding::Utf8).unwrap(),
            "hello 世界\n".as_bytes()
        );
    }

    #[test]
    fn decode_base64_ignores_whitespace_and_handles_padded_or_unpadded_binary() {
        let decoded = decode_write_content("AG\n\t /+ \r\n", WriteEncoding::Base64).unwrap();
        assert_eq!(decoded, vec![0x00, 0x6f, 0xfe]);
        assert_eq!(
            decode_write_content("aGVsbG8=", WriteEncoding::Base64).unwrap(),
            b"hello"
        );
        assert_eq!(
            decode_write_content("aGVsbG8", WriteEncoding::Base64).unwrap(),
            b"hello"
        );
        assert!(
            decode_write_content("", WriteEncoding::Base64)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn decode_base64_rejects_invalid_input() {
        let err = decode_write_content("not-valid-base64!!!", WriteEncoding::Base64).unwrap_err();
        assert!(err.contains("invalid base64 content"));
    }

    #[test]
    fn write_file_schema_exposes_append_and_encoding() {
        for single in [true, false] {
            let list = tools(single);
            let tool = list.iter().find(|t| t.name == "write_file").unwrap();
            let props = tool
                .input_schema
                .get("properties")
                .and_then(|v| v.as_object())
                .unwrap();
            assert!(props.contains_key("append"));
            assert!(props.contains_key("encoding"));
        }
    }
}
