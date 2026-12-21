use anyhow::{Context, Result, anyhow};
use bollard::{
    Docker,
    container::LogOutput,
    models::{ContainerCreateBody, ExecConfig, HostConfig, PortBinding},
    query_parameters::{
        CreateContainerOptions, CreateImageOptions, DownloadFromContainerOptions,
        InspectContainerOptions, ListContainersOptions, ListImagesOptions, LogsOptions,
        RemoveContainerOptions, RestartContainerOptions, StartContainerOptions,
        StopContainerOptions, UploadToContainerOptions,
    },
};
use bytes::Bytes;
use futures_util::StreamExt;
use serde::Serialize;
use std::{
    collections::HashMap,
    io::{Cursor, Read},
    path::Path,
    time::Duration,
};
use tar::{Archive, Builder, Header};

use crate::config::Config;

pub const LABEL_MANAGED: &str = "sandbox-mcp.managed";
pub const LABEL_TEMPLATE: &str = "sandbox-mcp.template";

#[derive(Clone)]
pub struct DockerService {
    docker: Docker,
    managed_only: bool,
    default_workdir: String,
    default_network: String,
    default_memory_mb: u64,
    default_cpus: f64,
    default_pids_limit: i64,
    default_auto_remove: bool,
    workspace_host_dir: Option<String>,
    default_timeout_secs: u64,
    max_output_bytes: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct ContainerInfo {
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

#[derive(Debug, Clone, Serialize)]
pub struct ExecResult {
    pub exit_code: i64,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Clone)]
pub struct CreateContainerSpec {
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

impl DockerService {
    pub fn from_config(cfg: &Config) -> Result<Self> {
        let docker = if let Some(host) = &cfg.docker_host {
            Docker::connect_with_host(host)
                .with_context(|| format!("failed to connect to Docker host '{host}'"))?
        } else {
            Docker::connect_with_local_defaults()
                .context("failed to connect to local Docker daemon (is DOCKER_HOST or /var/run/docker.sock available?)")?
        };

        Ok(Self {
            docker,
            managed_only: cfg.docker_managed_only,
            default_workdir: cfg.sandbox_default_workdir.clone(),
            default_network: cfg.sandbox_default_network.clone(),
            default_memory_mb: cfg.sandbox_default_memory_mb,
            default_cpus: cfg.sandbox_default_cpus,
            default_pids_limit: cfg.sandbox_default_pids_limit,
            default_auto_remove: cfg.sandbox_default_auto_remove,
            workspace_host_dir: cfg.sandbox_workspace_host_dir.clone(),
            default_timeout_secs: cfg.timeout_secs,
            max_output_bytes: cfg.max_output_bytes,
        })
    }

    pub async fn ping(&self) -> Result<String> {
        self.docker
            .ping()
            .await
            .context("docker daemon ping failed")
    }

    pub async fn image_exists(&self, image: &str) -> bool {
        self.docker
            .inspect_image(
                image,
                None::<bollard::query_parameters::InspectImageOptions>,
            )
            .await
            .is_ok()
    }

    pub async fn list_images(&self, filter_prefix: Option<&str>) -> Result<Vec<ImageInfo>> {
        let images = self
            .docker
            .list_images(Some(ListImagesOptions {
                all: false,
                ..Default::default()
            }))
            .await
            .context("failed to list Docker images")?;

        let mut out = Vec::new();
        for img in images {
            let repo_tags = img.repo_tags;
            if let Some(prefix) = filter_prefix.filter(|s| !s.is_empty())
                && !repo_tags.iter().any(|t| t.starts_with(prefix))
            {
                continue;
            }
            out.push(ImageInfo {
                id: short_id(&img.id),
                repo_tags,
                size_bytes: img.size,
                created: img.created,
            });
        }
        Ok(out)
    }

    pub async fn pull_image(&self, image: &str) -> Result<String> {
        let (repo, tag) = split_image_ref(image);
        let opts = CreateImageOptions {
            from_image: Some(repo.to_string()),
            tag: Some(tag.to_string()),
            ..Default::default()
        };

        let mut stream = self.docker.create_image(Some(opts), None, None);
        let mut last_status = String::new();
        while let Some(item) = stream.next().await {
            let info = item.with_context(|| format!("failed while pulling image '{image}'"))?;
            if let Some(status) = info.status {
                last_status = status;
            }
        }
        Ok(format!("pulled {image} (status: {last_status})"))
    }

    pub async fn list_containers(
        &self,
        all: bool,
        managed_only_override: Option<bool>,
    ) -> Result<Vec<ContainerInfo>> {
        let managed_only = managed_only_override.unwrap_or(self.managed_only);
        let mut filters = HashMap::new();
        if managed_only {
            filters.insert("label".into(), vec![format!("{LABEL_MANAGED}=true")]);
        }

        let list = self
            .docker
            .list_containers(Some(ListContainersOptions {
                all,
                filters: if filters.is_empty() {
                    None
                } else {
                    Some(filters)
                },
                ..Default::default()
            }))
            .await
            .context("failed to list Docker containers")?;

        Ok(list
            .into_iter()
            .map(|c| {
                let labels = c.labels.unwrap_or_default();
                let managed = labels.get(LABEL_MANAGED).map(String::as_str) == Some("true");
                let template = labels.get(LABEL_TEMPLATE).cloned();
                ContainerInfo {
                    id: c.id.map(|s| short_id(&s)).unwrap_or_default(),
                    names: c
                        .names
                        .unwrap_or_default()
                        .into_iter()
                        .map(|n| n.trim_start_matches('/').to_string())
                        .collect(),
                    image: c.image,
                    state: c.state.map(|s| s.to_string()),
                    status: c.status,
                    template,
                    managed,
                    created: c.created,
                    labels,
                }
            })
            .collect())
    }

    async fn ensure_managed(&self, container: &str) -> Result<()> {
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

    pub async fn create_container(&self, spec: CreateContainerSpec) -> Result<serde_json::Value> {
        let mut labels = spec.labels;
        labels.insert(LABEL_MANAGED.into(), "true".into());
        labels.insert(LABEL_TEMPLATE.into(), spec.template_id.clone());

        let workdir = spec
            .workdir
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| self.default_workdir.clone());

        let binds = self.validate_binds(&spec.binds)?;
        let (exposed_ports, port_bindings) = parse_ports(&spec.ports)?;

        let memory_mb = spec.memory_mb.unwrap_or(self.default_memory_mb);
        let memory = if memory_mb > 0 {
            Some((memory_mb as i64).saturating_mul(1024 * 1024))
        } else {
            None
        };

        let cpus = spec.cpus.unwrap_or(self.default_cpus);
        let nano_cpus = if cpus > 0.0 {
            Some((cpus * 1_000_000_000.0) as i64)
        } else {
            None
        };

        let pids_limit = spec.pids_limit.unwrap_or(self.default_pids_limit);
        let pids_limit = if pids_limit > 0 {
            Some(pids_limit)
        } else {
            None
        };

        let network = spec
            .network
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| self.default_network.clone());

        let auto_remove = spec.auto_remove.unwrap_or(self.default_auto_remove);

        let host_config = HostConfig {
            binds: if binds.is_empty() { None } else { Some(binds) },
            port_bindings: if port_bindings.is_empty() {
                None
            } else {
                Some(port_bindings)
            },
            memory,
            nano_cpus,
            pids_limit,
            network_mode: if network.is_empty() {
                None
            } else {
                Some(network.clone())
            },
            auto_remove: Some(auto_remove),
            init: Some(true),
            security_opt: Some(vec!["no-new-privileges:true".into()]),
            ..Default::default()
        };

        let body = ContainerCreateBody {
            image: Some(spec.image.clone()),
            cmd: spec.cmd,
            env: if spec.env.is_empty() {
                None
            } else {
                Some(spec.env)
            },
            working_dir: Some(workdir.clone()),
            tty: Some(false),
            open_stdin: Some(false),
            labels: Some(labels),
            exposed_ports: if exposed_ports.is_empty() {
                None
            } else {
                Some(exposed_ports)
            },
            host_config: Some(host_config),
            ..Default::default()
        };

        let options = CreateContainerOptions {
            name: spec.name.filter(|s| !s.trim().is_empty()),
            ..Default::default()
        };

        let created = self
            .docker
            .create_container(Some(options), body)
            .await
            .with_context(|| format!("failed to create container from image '{}'", spec.image))?;

        let mut started = false;
        if spec.start {
            self.docker
                .start_container(&created.id, None::<StartContainerOptions>)
                .await
                .with_context(|| {
                    format!("created container '{}' but failed to start it", created.id)
                })?;
            started = true;
        }

        Ok(serde_json::json!({
            "id": short_id(&created.id),
            "full_id": created.id,
            "image": spec.image,
            "template": spec.template_id,
            "workdir": workdir,
            "network": network,
            "started": started,
            "warnings": created.warnings,
        }))
    }

    pub async fn start_container(&self, container: &str) -> Result<String> {
        self.ensure_managed(container).await?;
        self.docker
            .start_container(container, None::<StartContainerOptions>)
            .await
            .with_context(|| format!("failed to start container '{container}'"))?;
        Ok(format!("started container {container}"))
    }

    pub async fn stop_container(
        &self,
        container: &str,
        timeout_secs: Option<i32>,
    ) -> Result<String> {
        self.ensure_managed(container).await?;
        self.docker
            .stop_container(
                container,
                Some(StopContainerOptions {
                    t: timeout_secs,
                    ..Default::default()
                }),
            )
            .await
            .with_context(|| format!("failed to stop container '{container}'"))?;
        Ok(format!("stopped container {container}"))
    }

    pub async fn restart_container(
        &self,
        container: &str,
        timeout_secs: Option<i32>,
    ) -> Result<String> {
        self.ensure_managed(container).await?;
        self.docker
            .restart_container(
                container,
                Some(RestartContainerOptions {
                    t: timeout_secs,
                    ..Default::default()
                }),
            )
            .await
            .with_context(|| format!("failed to restart container '{container}'"))?;
        Ok(format!("restarted container {container}"))
    }

    pub async fn remove_container(
        &self,
        container: &str,
        force: bool,
        remove_volumes: bool,
    ) -> Result<String> {
        self.ensure_managed(container).await?;
        self.docker
            .remove_container(
                container,
                Some(RemoveContainerOptions {
                    force,
                    v: remove_volumes,
                    ..Default::default()
                }),
            )
            .await
            .with_context(|| format!("failed to remove container '{container}'"))?;
        Ok(format!("removed container {container}"))
    }

    pub async fn inspect_container(&self, container: &str) -> Result<serde_json::Value> {
        self.ensure_managed(container).await?;
        let info = self
            .docker
            .inspect_container(container, None::<InspectContainerOptions>)
            .await
            .with_context(|| format!("failed to inspect container '{container}'"))?;

        Ok(serde_json::json!({
            "id": info.id,
            "name": info.name.map(|n| n.trim_start_matches('/').to_string()),
            "created": info.created,
            "image": info.config.as_ref().and_then(|c| c.image.clone()),
            "working_dir": info.config.as_ref().and_then(|c| c.working_dir.clone()),
            "env": info.config.as_ref().and_then(|c| c.env.clone()),
            "cmd": info.config.as_ref().and_then(|c| c.cmd.clone()),
            "labels": info.config.as_ref().and_then(|c| c.labels.clone()),
            "state": info.state,
            "mounts": info.mounts,
            "network_settings": info.network_settings.map(|n| serde_json::json!({
                "ports": n.ports,
                "networks": n.networks,
            })),
        }))
    }

    pub async fn container_logs(
        &self,
        container: &str,
        tail: Option<usize>,
        since: Option<i32>,
        stdout: bool,
        stderr: bool,
        timestamps: bool,
    ) -> Result<String> {
        self.ensure_managed(container).await?;
        let opts = LogsOptions {
            follow: false,
            stdout,
            stderr,
            since: since.unwrap_or(0),
            timestamps,
            tail: tail.map(|n| n.to_string()).unwrap_or_else(|| "200".into()),
            ..Default::default()
        };

        let mut stream = self.docker.logs(container, Some(opts));
        let mut buf = String::new();
        while let Some(item) = stream.next().await {
            match item.with_context(|| format!("failed to read logs for '{container}'"))? {
                LogOutput::StdOut { message }
                | LogOutput::StdErr { message }
                | LogOutput::Console { message }
                | LogOutput::StdIn { message } => {
                    buf.push_str(&String::from_utf8_lossy(&message));
                    if buf.len() >= self.max_output_bytes.saturating_mul(2) {
                        break;
                    }
                }
            }
        }
        Ok(self.truncate(buf))
    }

    pub async fn exec_command(
        &self,
        container: &str,
        command: Vec<String>,
        workdir: Option<String>,
        env: Option<Vec<String>>,
        user: Option<String>,
        timeout_secs: Option<u64>,
    ) -> Result<ExecResult> {
        self.ensure_managed(container).await?;
        if command.is_empty() {
            return Err(anyhow!("command cannot be empty"));
        }

        let exec = self
            .docker
            .create_exec(
                container,
                ExecConfig {
                    attach_stdout: Some(true),
                    attach_stderr: Some(true),
                    attach_stdin: Some(false),
                    tty: Some(false),
                    cmd: Some(command),
                    env,
                    working_dir: workdir,
                    user,
                    ..Default::default()
                },
            )
            .await
            .with_context(|| format!("failed to create exec in container '{container}'"))?;

        let timeout = Duration::from_secs(timeout_secs.unwrap_or(self.default_timeout_secs));
        let (stdout, stderr) = tokio::time::timeout(timeout, async {
            let started = self
                .docker
                .start_exec(&exec.id, None)
                .await
                .context("failed to start exec")?;

            let mut stdout_buf = Vec::new();
            let mut stderr_buf = Vec::new();
            if let bollard::exec::StartExecResults::Attached { mut output, .. } = started {
                let cap = self.max_output_bytes.saturating_mul(2);
                while let Some(chunk) = output.next().await {
                    match chunk.context("exec output stream error")? {
                        LogOutput::StdOut { message } | LogOutput::Console { message } => {
                            if stdout_buf.len() < cap {
                                stdout_buf.extend_from_slice(&message);
                            }
                        }
                        LogOutput::StdErr { message } => {
                            if stderr_buf.len() < cap {
                                stderr_buf.extend_from_slice(&message);
                            }
                        }
                        LogOutput::StdIn { .. } => {}
                    }
                }
            }
            Ok::<_, anyhow::Error>((stdout_buf, stderr_buf))
        })
        .await
        .map_err(|_| anyhow!("exec timed out after {}s", timeout.as_secs()))??;

        let inspect = self
            .docker
            .inspect_exec(&exec.id)
            .await
            .context("failed to inspect exec exit status")?;

        Ok(ExecResult {
            exit_code: inspect.exit_code.unwrap_or(-1),
            stdout: self.truncate(String::from_utf8_lossy(&stdout).to_string()),
            stderr: self.truncate(String::from_utf8_lossy(&stderr).to_string()),
        })
    }

    pub async fn read_file(
        &self,
        container: &str,
        path: &str,
        start_line: Option<usize>,
        end_line: Option<usize>,
    ) -> Result<String> {
        self.ensure_managed(container).await?;
        let abs_path = self.resolve_container_path(container, path).await?;

        let mut stream = self.docker.download_from_container(
            container,
            Some(DownloadFromContainerOptions {
                path: abs_path.clone(),
            }),
        );

        let mut tar_bytes = Vec::new();
        while let Some(chunk) = stream.next().await {
            let b = chunk.with_context(|| {
                format!("failed to read '{abs_path}' from container '{container}'")
            })?;
            tar_bytes.extend_from_slice(&b);
        }

        let mut archive = Archive::new(Cursor::new(tar_bytes));
        let mut entries = archive.entries().context("failed to parse tar archive")?;
        let Some(entry) = entries.next() else {
            return Err(anyhow!("file '{abs_path}' not found in archive"));
        };
        let mut entry = entry.context("failed to read tar entry")?;
        if entry.header().entry_type().is_dir() {
            return Err(anyhow!("'{abs_path}' is a directory, not a file"));
        }

        let mut content_bytes = Vec::new();
        entry
            .read_to_end(&mut content_bytes)
            .context("failed to extract file content")?;
        let content = String::from_utf8_lossy(&content_bytes).to_string();

        let out = match (start_line, end_line) {
            (None, None) => content,
            (s, e) => {
                let start = s.unwrap_or(1).saturating_sub(1);
                let end = e.unwrap_or(usize::MAX);
                content
                    .lines()
                    .enumerate()
                    .filter(|(i, _)| *i >= start && *i < end)
                    .map(|(i, line)| format!("{}: {}", i + 1, line))
                    .collect::<Vec<_>>()
                    .join("\n")
            }
        };
        Ok(self.truncate(out))
    }

    pub async fn write_file(&self, container: &str, path: &str, content: &str) -> Result<String> {
        self.ensure_managed(container).await?;
        let abs_path = self.resolve_container_path(container, path).await?;
        let p = Path::new(&abs_path);
        let parent = p
            .parent()
            .and_then(|d| d.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("/");
        let file_name = p
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| anyhow!("invalid file path '{abs_path}': missing file name"))?;

        // Ensure parent directory exists in the container
        if parent != "/" {
            let mkdir = self
                .exec_command(
                    container,
                    vec!["mkdir".into(), "-p".into(), "--".into(), parent.into()],
                    None,
                    None,
                    None,
                    Some(10),
                )
                .await?;
            if mkdir.exit_code != 0 {
                return Err(anyhow!(
                    "failed to create parent directory '{parent}': {}",
                    mkdir.stderr
                ));
            }
        }

        let mut tar_buf = Vec::new();
        {
            let mut builder = Builder::new(&mut tar_buf);
            let data = content.as_bytes();
            let mut header = Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, file_name, data)
                .context("failed to build tar archive")?;
            builder.finish().context("failed to finalize tar archive")?;
        }

        self.docker
            .upload_to_container(
                container,
                Some(UploadToContainerOptions {
                    path: parent.to_string(),
                    ..Default::default()
                }),
                bollard::body_full(Bytes::from(tar_buf)),
            )
            .await
            .with_context(|| format!("failed to upload '{abs_path}' to container '{container}'"))?;

        Ok(format!(
            "wrote {} bytes to {}:{}",
            content.len(),
            container,
            abs_path
        ))
    }

    pub async fn list_dir(&self, container: &str, path: &str) -> Result<String> {
        let abs_path = self.resolve_container_path(container, path).await?;
        let res = self
            .exec_command(
                container,
                vec![
                    "sh".into(),
                    "-c".into(),
                    r#"ls -1Ap -- "$1""#.into(),
                    "sandbox-mcp".into(),
                    abs_path,
                ],
                None,
                None,
                None,
                Some(10),
            )
            .await?;
        if res.exit_code != 0 {
            return Err(anyhow!(
                "list_dir failed (exit {}): {}",
                res.exit_code,
                res.stderr
            ));
        }
        Ok(res.stdout)
    }

    async fn resolve_container_path(&self, container: &str, raw: &str) -> Result<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(anyhow!("path cannot be empty"));
        }
        if trimmed.starts_with('/') {
            return Ok(trimmed.to_string());
        }
        let info = self
            .docker
            .inspect_container(container, None::<InspectContainerOptions>)
            .await
            .with_context(|| format!("failed to inspect container '{container}'"))?;
        let wd = info
            .config
            .and_then(|c| c.working_dir)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.default_workdir.clone());
        Ok(format!("{}/{}", wd.trim_end_matches('/'), trimmed))
    }

    fn validate_binds(&self, binds: &[String]) -> Result<Vec<String>> {
        if binds.is_empty() {
            return Ok(Vec::new());
        }
        let Some(allowed_base) = &self.workspace_host_dir else {
            return Ok(binds.to_vec());
        };
        let base = allowed_base.trim_end_matches('/');
        for bind in binds {
            let host_path = bind.split(':').next().unwrap_or("");
            if !host_path.starts_with(base)
                || (host_path.len() > base.len() && !host_path[base.len()..].starts_with('/'))
            {
                return Err(anyhow!(
                    "bind mount host path '{host_path}' is outside SANDBOX_WORKSPACE_HOST_DIR ({base})"
                ));
            }
            if host_path.split('/').any(|seg| seg == "..") {
                return Err(anyhow!(
                    "bind mount host path '{host_path}' must not contain '..'"
                ));
            }
        }
        Ok(binds.to_vec())
    }

    fn truncate(&self, s: String) -> String {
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
}

fn short_id(id: &str) -> String {
    id.strip_prefix("sha256:")
        .unwrap_or(id)
        .chars()
        .take(12)
        .collect()
}

fn split_image_ref(image: &str) -> (&str, &str) {
    // Handle registry ports like `localhost:5000/repo:tag`
    let after_slash = image.rfind('/').unwrap_or(0);
    if let Some(colon_rel) = image[after_slash..].rfind(':') {
        let idx = after_slash + colon_rel;
        (&image[..idx], &image[idx + 1..])
    } else {
        (image, "latest")
    }
}

type PortBindingsMap = HashMap<String, Option<Vec<PortBinding>>>;
type ParsedPorts = (Vec<String>, PortBindingsMap);

/// Parse port specifications like `"8080:80"`, `"127.0.0.1:8080:80/tcp"`, or `"3000/tcp"`.
fn parse_ports(ports: &[String]) -> Result<ParsedPorts> {
    let mut exposed: Vec<String> = Vec::new();
    let mut bindings: PortBindingsMap = HashMap::new();

    for spec in ports {
        let s = spec.trim();
        if s.is_empty() {
            continue;
        }
        let parts: Vec<&str> = s.split(':').collect();
        match parts.as_slice() {
            [container_port] => {
                let key = normalize_port_key(container_port);
                if !exposed.contains(&key) {
                    exposed.push(key);
                }
            }
            [host_port, container_port] => {
                let key = normalize_port_key(container_port);
                if !exposed.contains(&key) {
                    exposed.push(key.clone());
                }
                bindings
                    .entry(key)
                    .or_insert_with(|| Some(Vec::new()))
                    .as_mut()
                    .unwrap()
                    .push(PortBinding {
                        host_ip: Some("127.0.0.1".into()),
                        host_port: Some((*host_port).to_string()),
                    });
            }
            [host_ip, host_port, container_port] => {
                let key = normalize_port_key(container_port);
                if !exposed.contains(&key) {
                    exposed.push(key.clone());
                }
                bindings
                    .entry(key)
                    .or_insert_with(|| Some(Vec::new()))
                    .as_mut()
                    .unwrap()
                    .push(PortBinding {
                        host_ip: Some((*host_ip).to_string()),
                        host_port: Some((*host_port).to_string()),
                    });
            }
            _ => return Err(anyhow!("invalid port mapping '{s}'")),
        }
    }

    Ok((exposed, bindings))
}

fn normalize_port_key(port: &str) -> String {
    if port.contains('/') {
        port.to_string()
    } else {
        format!("{port}/tcp")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_image_refs_correctly() {
        assert_eq!(
            split_image_ref("debian:bookworm-slim"),
            ("debian", "bookworm-slim")
        );
        assert_eq!(split_image_ref("alpine"), ("alpine", "latest"));
        assert_eq!(
            split_image_ref("localhost:5000/org/app:v2"),
            ("localhost:5000/org/app", "v2")
        );
        assert_eq!(
            split_image_ref("localhost:5000/org/app"),
            ("localhost:5000/org/app", "latest")
        );
    }

    #[test]
    fn parses_port_mappings() {
        let (exp, bind) = parse_ports(&[
            "3000".into(),
            "8080:80".into(),
            "0.0.0.0:9090:9000/udp".into(),
        ])
        .unwrap();
        assert!(exp.iter().any(|p| p == "3000/tcp"));
        assert!(exp.iter().any(|p| p == "80/tcp"));
        assert!(exp.iter().any(|p| p == "9000/udp"));
        assert_eq!(
            bind["80/tcp"].as_ref().unwrap()[0].host_ip.as_deref(),
            Some("127.0.0.1")
        );
        assert_eq!(
            bind["9000/udp"].as_ref().unwrap()[0].host_ip.as_deref(),
            Some("0.0.0.0")
        );
    }
}
