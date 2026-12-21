pub mod docker;
pub mod k8s;

use anyhow::Result;
use futures_util::future::BoxFuture;
use serde::Serialize;
use std::{collections::HashMap, sync::Arc};
use tokio::sync::mpsc;

use crate::config::TargetSpec;

#[expect(dead_code, reason = "wired by /readyz commit")]
#[derive(Debug, Clone, Serialize)]
pub struct TargetHealth {
    pub id: String,
    pub reachable: bool,
    pub state: Option<String>,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SandboxInfo {
    pub id: String,
    pub names: Vec<String>,
    pub image: Option<String>,
    pub state: Option<String>,
    pub status: Option<String>,
    pub template: Option<String>,
    pub managed: bool,
    pub created: Option<i64>,
    pub labels: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ImageInfo {
    pub id: String,
    pub repo_tags: Vec<String>,
    pub size_bytes: i64,
    pub created: i64,
}

#[derive(Debug, Clone)]
pub struct ExecRequest {
    pub command: Vec<String>,
    pub workdir: Option<String>,
    pub env: Option<Vec<String>>,
    pub user: Option<String>,
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExecResult {
    pub exit_code: i64,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct LineRange {
    pub start_line: Option<usize>,
    pub end_line: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WriteReport {
    pub bytes_written: usize,
    pub target: String,
    pub path: String,
}

#[derive(Debug, Clone)]
pub struct CreateSandboxSpec {
    pub name: Option<String>,
    pub image: String,
    pub template_id: String,
    pub cmd: Option<Vec<String>>,
    pub env: Vec<String>,
    pub workdir: Option<String>,
    pub binds: Vec<String>,
    pub ports: Vec<String>,
    pub memory_mb: Option<u64>,
    pub cpus: Option<f64>,
    pub pids_limit: Option<i64>,
    pub network: Option<String>,
    pub auto_remove: Option<bool>,
    pub labels: HashMap<String, String>,
    pub start: bool,
}

#[derive(Debug, Clone)]
pub struct LogsRequest {
    pub tail: Option<usize>,
    pub since: Option<i32>,
    pub stdout: bool,
    pub stderr: bool,
    pub timestamps: bool,
}

#[cfg_attr(not(test), expect(dead_code, reason = "wired by PTY tools commit"))]
#[derive(Debug, Clone)]
pub struct PtyOpenRequest {
    pub command: Vec<String>,
    pub workdir: Option<String>,
    pub env: Option<Vec<String>>,
    pub user: Option<String>,
    pub cols: u16,
    pub rows: u16,
}

#[cfg_attr(not(test), expect(dead_code, reason = "wired by PTY tools commit"))]
#[derive(Debug)]
pub enum PtyEvent {
    Output(Vec<u8>),
    Closed,
    Error(String),
}

#[cfg_attr(not(test), expect(dead_code, reason = "wired by PTY tools commit"))]
pub trait PtyControl: Send + Sync {
    fn write<'a>(&'a self, data: &'a [u8]) -> BoxFuture<'a, Result<()>>;
    fn resize(&self, cols: u16, rows: u16) -> BoxFuture<'_, Result<()>>;
    fn close(&self) -> BoxFuture<'_, Result<()>>;
}

#[cfg_attr(not(test), expect(dead_code, reason = "wired by PTY tools commit"))]
pub struct PtyAttachment {
    pub control: Arc<dyn PtyControl>,
    pub output: mpsc::Receiver<PtyEvent>,
}

/// Operations against a sandbox target across all runtime modes (`dynamic`, `fixed-single`, `fixed-multi`).
pub trait TargetTransport: Send + Sync {
    fn ping(&self) -> BoxFuture<'_, Result<String>>;
    #[expect(dead_code, reason = "wired by /readyz commit")]
    fn check_target<'a>(&'a self, target: &'a TargetSpec) -> BoxFuture<'a, Result<TargetHealth>>;
    fn exec_command<'a>(
        &'a self,
        target: &'a TargetSpec,
        req: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecResult>>;
    #[cfg_attr(not(test), expect(dead_code, reason = "wired by PTY tools commit"))]
    fn open_pty<'a>(
        &'a self,
        target: &'a TargetSpec,
        req: PtyOpenRequest,
    ) -> BoxFuture<'a, Result<PtyAttachment>>;
    fn read_file<'a>(
        &'a self,
        target: &'a TargetSpec,
        path: &'a str,
        range: LineRange,
    ) -> BoxFuture<'a, Result<String>>;
    fn write_file<'a>(
        &'a self,
        target: &'a TargetSpec,
        path: &'a str,
        content: &'a [u8],
    ) -> BoxFuture<'a, Result<WriteReport>>;
    fn list_dir<'a>(
        &'a self,
        target: &'a TargetSpec,
        path: &'a str,
    ) -> BoxFuture<'a, Result<String>>;
}

/// Lifecycle operations enabled ONLY in `dynamic` mode.
pub trait LifecycleProvider: Send + Sync {
    fn image_exists<'a>(&'a self, image: &'a str) -> BoxFuture<'a, bool>;
    fn list_images<'a>(
        &'a self,
        filter_prefix: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Vec<ImageInfo>>>;
    fn pull_image<'a>(&'a self, image: &'a str) -> BoxFuture<'a, Result<String>>;
    fn list_sandboxes(
        &self,
        all: bool,
        managed_only: Option<bool>,
    ) -> BoxFuture<'_, Result<Vec<SandboxInfo>>>;
    fn create_sandbox(&self, spec: CreateSandboxSpec) -> BoxFuture<'_, Result<serde_json::Value>>;
    fn start_sandbox<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<String>>;
    fn stop_sandbox<'a>(
        &'a self,
        id: &'a str,
        timeout_secs: Option<i32>,
    ) -> BoxFuture<'a, Result<String>>;
    fn restart_sandbox<'a>(
        &'a self,
        id: &'a str,
        timeout_secs: Option<i32>,
    ) -> BoxFuture<'a, Result<String>>;
    fn remove_sandbox<'a>(
        &'a self,
        id: &'a str,
        force: bool,
        remove_volumes: bool,
    ) -> BoxFuture<'a, Result<String>>;
    fn inspect_sandbox<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<serde_json::Value>>;
    fn sandbox_logs<'a>(&'a self, id: &'a str, opts: LogsRequest) -> BoxFuture<'a, Result<String>>;
}

const SENSITIVE_KEY_MARKERS: &[&str] = &[
    "PASSWORD",
    "PASSWD",
    "SECRET",
    "TOKEN",
    "API_KEY",
    "APIKEY",
    "PRIVATE_KEY",
    "ACCESS_KEY",
    "CREDENTIAL",
    "AUTH",
    "COOKIE",
];

pub fn is_sensitive_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    SENSITIVE_KEY_MARKERS.iter().any(|m| upper.contains(m))
}

/// Redact values of sensitive environment variables (`KEY=VALUE` -> `KEY=***REDACTED***`).
pub fn redact_env(env: &[String]) -> Vec<String> {
    env.iter()
        .map(|entry| {
            if let Some((k, _)) = entry.split_once('=')
                && is_sensitive_env_key(k)
            {
                format!("{k}=***REDACTED***")
            } else {
                entry.clone()
            }
        })
        .collect()
}

/// Merge target-level default env map with per-call `KEY=VALUE` overrides.
pub fn merge_env(
    defaults: &HashMap<String, String>,
    overrides: Option<&[String]>,
) -> Option<Vec<String>> {
    let mut merged: HashMap<String, String> = defaults.clone();
    if let Some(items) = overrides {
        for item in items {
            if let Some((k, v)) = item.split_once('=') {
                merged.insert(k.to_string(), v.to_string());
            }
        }
    }
    if merged.is_empty() {
        None
    } else {
        Some(
            merged
                .into_iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_sensitive_env_entries() {
        let env = vec![
            "PATH=/usr/bin".into(),
            "MCP_OAUTH_PASSWORD=supersecret".into(),
            "OPENAI_API_KEY=sk-123".into(),
            "GITHUB_TOKEN=ghp_abc".into(),
            "HOME=/workspace".into(),
            "FLAG_WITHOUT_VALUE".into(),
        ];
        let redacted = redact_env(&env);
        assert_eq!(
            redacted,
            vec![
                "PATH=/usr/bin",
                "MCP_OAUTH_PASSWORD=***REDACTED***",
                "OPENAI_API_KEY=***REDACTED***",
                "GITHUB_TOKEN=***REDACTED***",
                "HOME=/workspace",
                "FLAG_WITHOUT_VALUE",
            ]
        );
    }

    #[test]
    fn merges_env_with_overrides() {
        let mut defaults = HashMap::new();
        defaults.insert("A".into(), "1".into());
        defaults.insert("B".into(), "2".into());
        let overrides = vec!["B=override".into(), "C=3".into()];
        let mut merged = merge_env(&defaults, Some(&overrides)).unwrap();
        merged.sort();
        assert_eq!(merged, vec!["A=1", "B=override", "C=3"]);
        assert!(merge_env(&HashMap::new(), None).is_none());
    }
}
