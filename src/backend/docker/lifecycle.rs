use anyhow::{Context, Result, anyhow};
use bollard::{
    container::LogOutput,
    models::{ContainerCreateBody, HostConfig, PortBinding},
    query_parameters::{
        CreateContainerOptions, CreateImageOptions, InspectContainerOptions, InspectImageOptions,
        ListContainersOptions, ListImagesOptions, LogsOptions, RemoveContainerOptions,
        RestartContainerOptions, StartContainerOptions, StopContainerOptions,
    },
};
use futures_util::StreamExt;
use std::collections::HashMap;

use crate::backend::{
    CreateSandboxSpec, ImageInfo, LogsRequest, SandboxInfo,
    docker::{DockerBackend, LABEL_MANAGED, LABEL_TEMPLATE, short_id},
    redact_env,
};

impl DockerBackend {
    pub(super) async fn image_exists_impl(&self, image: &str) -> bool {
        self.docker
            .inspect_image(image, None::<InspectImageOptions>)
            .await
            .is_ok()
    }

    pub(super) async fn list_images_impl(
        &self,
        filter_prefix: Option<&str>,
    ) -> Result<Vec<ImageInfo>> {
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

    pub(super) async fn pull_image_impl(&self, image: &str) -> Result<String> {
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

    pub(super) async fn list_sandboxes_impl(
        &self,
        all: bool,
        managed_only_override: Option<bool>,
    ) -> Result<Vec<SandboxInfo>> {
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
                SandboxInfo {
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

    pub(super) async fn create_sandbox_impl(
        &self,
        spec: CreateSandboxSpec,
    ) -> Result<serde_json::Value> {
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

    pub(super) async fn start_sandbox_impl(&self, container: &str) -> Result<String> {
        self.ensure_managed(container).await?;
        self.docker
            .start_container(container, None::<StartContainerOptions>)
            .await
            .with_context(|| format!("failed to start container '{container}'"))?;
        Ok(format!("started sandbox {container}"))
    }

    pub(super) async fn stop_sandbox_impl(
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
        Ok(format!("stopped sandbox {container}"))
    }

    pub(super) async fn restart_sandbox_impl(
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
        Ok(format!("restarted sandbox {container}"))
    }

    pub(super) async fn remove_sandbox_impl(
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
        Ok(format!("removed sandbox {container}"))
    }

    pub(super) async fn inspect_sandbox_impl(&self, container: &str) -> Result<serde_json::Value> {
        self.ensure_managed(container).await?;
        let info = self
            .docker
            .inspect_container(container, None::<InspectContainerOptions>)
            .await
            .with_context(|| format!("failed to inspect container '{container}'"))?;

        let redacted_env = info
            .config
            .as_ref()
            .and_then(|c| c.env.as_deref())
            .map(redact_env);

        Ok(serde_json::json!({
            "id": info.id,
            "name": info.name.map(|n| n.trim_start_matches('/').to_string()),
            "created": info.created,
            "image": info.config.as_ref().and_then(|c| c.image.clone()),
            "working_dir": info.config.as_ref().and_then(|c| c.working_dir.clone()),
            "env": redacted_env,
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

    pub(super) async fn sandbox_logs_impl(
        &self,
        container: &str,
        opts: LogsRequest,
    ) -> Result<String> {
        self.ensure_managed(container).await?;
        let docker_opts = LogsOptions {
            follow: false,
            stdout: opts.stdout,
            stderr: opts.stderr,
            since: opts.since.unwrap_or(0),
            timestamps: opts.timestamps,
            tail: opts
                .tail
                .map(|n| n.to_string())
                .unwrap_or_else(|| "200".into()),
            ..Default::default()
        };

        let mut stream = self.docker.logs(container, Some(docker_opts));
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
