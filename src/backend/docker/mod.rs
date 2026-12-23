mod exec;
mod fs;
mod lifecycle;

use anyhow::{Context, Result, anyhow};
use bollard::{Docker, query_parameters::InspectContainerOptions};
use futures_util::future::BoxFuture;

use crate::{
    backend::{
        CreateSandboxSpec, ExecRequest, ExecResult, ImageInfo, LifecycleProvider, LineRange,
        LogsRequest, PtyAttachment, PtyOpenRequest, SandboxInfo, TargetHealth, TargetTransport,
        WriteFileOptions, WriteReport,
    },
    config::{Config, TargetSpec},
};

pub const LABEL_MANAGED: &str = "sandbox-mcp.managed";
pub const LABEL_TEMPLATE: &str = "sandbox-mcp.template";

#[derive(Clone)]
pub struct DockerBackend {
    pub(super) docker: Docker,
    /// Only enforce `sandbox-mcp.managed=true` in `dynamic` mode.
    /// In `fixed` mode, target allowlisting replaces label checks so arbitrary images work.
    pub(super) managed_only: bool,
    pub(super) default_workdir: String,
    pub(super) default_network: String,
    pub(super) default_memory_mb: u64,
    pub(super) default_cpus: f64,
    pub(super) default_pids_limit: i64,
    pub(super) default_auto_remove: bool,
    pub(super) workspace_host_dir: Option<String>,
    pub(super) default_timeout_secs: u64,
    pub(super) max_timeout_secs: u64,
    pub(super) max_output_bytes: usize,
}

fn join_workdir_and_rel_path(workdir: &str, rel_path: &str) -> String {
    let wd = workdir.trim().trim_end_matches('/');
    if wd.is_empty() {
        format!("/{rel_path}")
    } else if wd.starts_with('/') {
        format!("{wd}/{rel_path}")
    } else {
        format!("/{wd}/{rel_path}")
    }
}

impl DockerBackend {
    pub fn from_config(cfg: &Config) -> Result<Self> {
        let docker = if let Some(host) = &cfg.docker_host {
            Docker::connect_with_host(host)
                .with_context(|| format!("failed to connect to Docker host '{host}'"))?
        } else {
            Docker::connect_with_local_defaults().context(
                "failed to connect to local Docker daemon (is DOCKER_HOST or /var/run/docker.sock available?)",
            )?
        };

        let managed_only = cfg.is_dynamic() && cfg.docker_managed_only;

        Ok(Self {
            docker,
            managed_only,
            default_workdir: cfg.sandbox_default_workdir.clone(),
            default_network: cfg.sandbox_default_network.clone(),
            default_memory_mb: cfg.sandbox_default_memory_mb,
            default_cpus: cfg.sandbox_default_cpus,
            default_pids_limit: cfg.sandbox_default_pids_limit,
            default_auto_remove: cfg.sandbox_default_auto_remove,
            workspace_host_dir: cfg.sandbox_workspace_host_dir.clone(),
            default_timeout_secs: cfg.timeout_secs,
            max_timeout_secs: cfg.max_timeout_secs,
            max_output_bytes: cfg.max_output_bytes,
        })
    }

    pub(super) async fn ensure_managed(&self, container: &str) -> Result<()> {
        if !self.managed_only {
            return Ok(());
        }
        let info = self
            .docker
            .inspect_container(container, None::<InspectContainerOptions>)
            .await
            .with_context(|| format!("failed to inspect container '{container}'"))?;
        let managed = info
            .config
            .and_then(|c| c.labels)
            .and_then(|l| l.get(LABEL_MANAGED).cloned())
            .as_deref()
            == Some("true");
        if !managed {
            return Err(anyhow!(
                "container '{container}' is not managed by sandbox-mcp (missing label {LABEL_MANAGED}=true); set MCP_DOCKER_MANAGED_ONLY=false to allow access"
            ));
        }
        Ok(())
    }

    pub(super) fn resolve_timeout(&self, requested: Option<u64>) -> crate::config::ResolvedTimeout {
        crate::config::resolve_exec_timeout(
            self.default_timeout_secs,
            self.max_timeout_secs,
            requested,
        )
    }

    pub(super) fn truncate(&self, s: String) -> String {
        if s.len() <= self.max_output_bytes {
            return s;
        }
        let mut end = self.max_output_bytes;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        format!(
            "{}\n...[truncated at {} bytes]",
            &s[..end],
            self.max_output_bytes
        )
    }

    pub(super) async fn resolve_container_path(
        &self,
        container: &str,
        raw: &str,
        target_workdir: Option<&str>,
    ) -> Result<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(anyhow!("path cannot be empty"));
        }
        if trimmed.starts_with('/') {
            return Ok(trimmed.to_string());
        }
        if let Some(wd) = target_workdir.map(str::trim).filter(|s| !s.is_empty()) {
            return Ok(join_workdir_and_rel_path(wd, trimmed));
        }
        let info = self
            .docker
            .inspect_container(container, None::<InspectContainerOptions>)
            .await
            .with_context(|| format!("failed to inspect container '{container}'"))?;
        let wd = info
            .config
            .and_then(|c| c.working_dir)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| self.default_workdir.clone());
        Ok(join_workdir_and_rel_path(&wd, trimmed))
    }

    pub async fn ping_daemon(&self) -> Result<String> {
        self.docker
            .ping()
            .await
            .context("docker daemon ping failed")
    }
}

impl TargetTransport for DockerBackend {
    fn ping(&self) -> BoxFuture<'_, Result<String>> {
        Box::pin(async move { self.ping_daemon().await })
    }

    fn check_target<'a>(&'a self, target: &'a TargetSpec) -> BoxFuture<'a, Result<TargetHealth>> {
        Box::pin(async move {
            match self
                .docker
                .inspect_container(&target.container, None::<InspectContainerOptions>)
                .await
            {
                Ok(info) => {
                    let state = info
                        .state
                        .as_ref()
                        .and_then(|s| s.status.as_ref())
                        .map(|s| s.to_string());
                    let running = info.state.as_ref().and_then(|s| s.running).unwrap_or(false);
                    Ok(TargetHealth {
                        id: target.id.clone(),
                        reachable: running,
                        state,
                        detail: if running {
                            None
                        } else {
                            Some("container is not running".into())
                        },
                    })
                }
                Err(e) => Ok(TargetHealth {
                    id: target.id.clone(),
                    reachable: false,
                    state: None,
                    detail: Some(e.to_string()),
                }),
            }
        })
    }

    fn exec_command<'a>(
        &'a self,
        target: &'a TargetSpec,
        req: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecResult>> {
        Box::pin(async move { self.exec_in_target(target, req).await })
    }

    fn open_pty<'a>(
        &'a self,
        target: &'a TargetSpec,
        req: PtyOpenRequest,
    ) -> BoxFuture<'a, Result<PtyAttachment>> {
        Box::pin(async move { self.open_pty_in_target(target, req).await })
    }

    fn read_file<'a>(
        &'a self,
        target: &'a TargetSpec,
        path: &'a str,
        range: LineRange,
    ) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move { self.read_file_in_target(target, path, range).await })
    }

    fn write_file<'a>(
        &'a self,
        target: &'a TargetSpec,
        path: &'a str,
        content: &'a [u8],
        opts: WriteFileOptions,
    ) -> BoxFuture<'a, Result<WriteReport>> {
        Box::pin(async move { self.write_file_in_target(target, path, content, opts).await })
    }

    fn list_dir<'a>(
        &'a self,
        target: &'a TargetSpec,
        path: &'a str,
    ) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move { self.list_dir_in_target(target, path).await })
    }
}

impl LifecycleProvider for DockerBackend {
    fn image_exists<'a>(&'a self, image: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async move { self.image_exists_impl(image).await })
    }

    fn list_images<'a>(
        &'a self,
        filter_prefix: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Vec<ImageInfo>>> {
        Box::pin(async move { self.list_images_impl(filter_prefix).await })
    }

    fn pull_image<'a>(&'a self, image: &'a str) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move { self.pull_image_impl(image).await })
    }

    fn list_sandboxes(
        &self,
        all: bool,
        managed_only: Option<bool>,
    ) -> BoxFuture<'_, Result<Vec<SandboxInfo>>> {
        Box::pin(async move { self.list_sandboxes_impl(all, managed_only).await })
    }

    fn create_sandbox(&self, spec: CreateSandboxSpec) -> BoxFuture<'_, Result<serde_json::Value>> {
        Box::pin(async move { self.create_sandbox_impl(spec).await })
    }

    fn start_sandbox<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move { self.start_sandbox_impl(id).await })
    }

    fn stop_sandbox<'a>(
        &'a self,
        id: &'a str,
        timeout_secs: Option<i32>,
    ) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move { self.stop_sandbox_impl(id, timeout_secs).await })
    }

    fn restart_sandbox<'a>(
        &'a self,
        id: &'a str,
        timeout_secs: Option<i32>,
    ) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move { self.restart_sandbox_impl(id, timeout_secs).await })
    }

    fn remove_sandbox<'a>(
        &'a self,
        id: &'a str,
        force: bool,
        remove_volumes: bool,
    ) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move { self.remove_sandbox_impl(id, force, remove_volumes).await })
    }

    fn inspect_sandbox<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<serde_json::Value>> {
        Box::pin(async move { self.inspect_sandbox_impl(id).await })
    }

    fn sandbox_logs<'a>(&'a self, id: &'a str, opts: LogsRequest) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move { self.sandbox_logs_impl(id, opts).await })
    }
}

pub(super) fn short_id(id: &str) -> String {
    id.strip_prefix("sha256:")
        .unwrap_or(id)
        .chars()
        .take(12)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn join_workdir_normalizes_root_and_relative_workdirs() {
        assert_eq!(
            join_workdir_and_rel_path("/workspace", "patches/0001.patch"),
            "/workspace/patches/0001.patch"
        );
        assert_eq!(
            join_workdir_and_rel_path("/workspace/", "foo.txt"),
            "/workspace/foo.txt"
        );
        assert_eq!(join_workdir_and_rel_path("/", "foo.txt"), "/foo.txt");
        assert_eq!(
            join_workdir_and_rel_path("workspace", "foo.txt"),
            "/workspace/foo.txt"
        );
    }
}
