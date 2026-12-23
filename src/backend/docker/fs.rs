use anyhow::{Context, Result, anyhow};
use bollard::{
    container::LogOutput,
    exec::StartExecResults,
    models::ExecConfig,
    query_parameters::{DownloadFromContainerOptions, UploadToContainerOptions},
};
use bytes::Bytes;
use futures_util::StreamExt;
use std::{
    io::{Cursor, Read},
    path::Path,
    time::Duration,
};
use tar::{Archive, Builder, Header};
use tokio::io::AsyncWriteExt;

use crate::{
    backend::{LineRange, WriteFileOptions, WriteReport, docker::DockerBackend},
    config::TargetSpec,
};

impl DockerBackend {
    pub(super) async fn read_file_in_target(
        &self,
        target: &TargetSpec,
        path: &str,
        range: LineRange,
    ) -> Result<String> {
        let container = &target.container;
        self.ensure_managed(container).await?;
        let abs_path = self
            .resolve_container_path(container, path, target.workdir.as_deref())
            .await?;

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

        let out = match (range.start_line, range.end_line) {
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

    pub(super) async fn write_file_in_target(
        &self,
        target: &TargetSpec,
        path: &str,
        content: &[u8],
        opts: WriteFileOptions,
    ) -> Result<WriteReport> {
        let container = &target.container;
        self.ensure_managed(container).await?;
        let abs_path = self
            .resolve_container_path(container, path, target.workdir.as_deref())
            .await?;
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
                .exec_raw(
                    container,
                    vec!["mkdir".into(), "-p".into(), "--".into(), parent.into()],
                    None,
                    None,
                    target.default_user.clone(),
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

        if opts.append {
            self.append_file_in_container(
                container,
                &abs_path,
                content,
                target.default_user.clone(),
            )
            .await?;
            return Ok(WriteReport {
                bytes_written: content.len(),
                target: target.id.clone(),
                path: abs_path,
                appended: true,
            });
        }

        let mut tar_buf = Vec::new();
        {
            let mut builder = Builder::new(&mut tar_buf);
            let mut header = Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, file_name, content)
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

        Ok(WriteReport {
            bytes_written: content.len(),
            target: target.id.clone(),
            path: abs_path,
            appended: false,
        })
    }

    async fn append_file_in_container(
        &self,
        container: &str,
        abs_path: &str,
        content: &[u8],
        user: Option<String>,
    ) -> Result<()> {
        if content.is_empty() {
            let res = self
                .exec_raw(
                    container,
                    vec![
                        "sh".into(),
                        "-c".into(),
                        r#": >> "$1""#.into(),
                        "sandbox-mcp".into(),
                        abs_path.to_string(),
                    ],
                    None,
                    None,
                    user,
                    Some(10),
                )
                .await?;
            if res.exit_code != 0 {
                return Err(anyhow!(
                    "failed to create/append '{abs_path}' (exit {}): {}",
                    res.exit_code,
                    res.stderr
                ));
            }
            return Ok(());
        }

        // Prefer `head -c <len>` so the reader exits as soon as exact bytes arrive,
        // avoiding hangs if an intermediate Docker proxy does not forward TCP half-close.
        let exec = self
            .docker
            .create_exec(
                container,
                ExecConfig {
                    attach_stdin: Some(true),
                    attach_stdout: Some(true),
                    attach_stderr: Some(true),
                    tty: Some(false),
                    cmd: Some(vec![
                        "sh".into(),
                        "-c".into(),
                        r#"if head -c 0 </dev/null 2>/dev/null; then head -c "$2" >> "$1"; else cat >> "$1"; fi"#
                            .into(),
                        "sandbox-mcp".into(),
                        abs_path.to_string(),
                        content.len().to_string(),
                    ]),
                    user,
                    ..Default::default()
                },
            )
            .await
            .with_context(|| format!("failed to create append exec in container '{container}'"))?;

        let timeout = Duration::from_secs(self.default_timeout_secs);
        let (write_res, stderr_buf) = tokio::time::timeout(timeout, async {
            let started = self
                .docker
                .start_exec(&exec.id, None)
                .await
                .context("failed to start append exec")?;

            let StartExecResults::Attached {
                mut output,
                mut input,
            } = started
            else {
                return Err(anyhow!("append exec detached unexpectedly"));
            };

            let write_fut = async {
                input
                    .write_all(content)
                    .await
                    .context("failed to stream bytes to container stdin")?;
                input
                    .flush()
                    .await
                    .context("failed to flush container stdin")?;
                let _ = input.shutdown().await;
                Ok::<_, anyhow::Error>(())
            };

            let read_fut = async {
                let mut stderr_buf = Vec::new();
                let cap = self.max_output_bytes;
                while let Some(chunk) = output.next().await {
                    match chunk.context("append exec output stream error")? {
                        LogOutput::StdErr { message } => {
                            if stderr_buf.len() < cap {
                                stderr_buf.extend_from_slice(&message);
                            }
                        }
                        LogOutput::StdOut { .. }
                        | LogOutput::Console { .. }
                        | LogOutput::StdIn { .. } => {}
                    }
                }
                Ok::<_, anyhow::Error>(stderr_buf)
            };

            let (write_res, read_res) = tokio::join!(write_fut, read_fut);
            let stderr_buf = read_res?;
            Ok::<_, anyhow::Error>((write_res, stderr_buf))
        })
        .await
        .map_err(|_| {
            anyhow!(
                "append to '{abs_path}' timed out after {}s",
                timeout.as_secs()
            )
        })??;

        let inspect = self
            .docker
            .inspect_exec(&exec.id)
            .await
            .context("failed to inspect append exec exit status")?;
        let exit_code = inspect.exit_code.unwrap_or(-1);
        if exit_code != 0 {
            let stderr = String::from_utf8_lossy(&stderr_buf);
            return Err(anyhow!(
                "failed to append to '{abs_path}' (exit {exit_code}): {}",
                stderr.trim()
            ));
        }

        write_res?;
        Ok(())
    }

    pub(super) async fn list_dir_in_target(
        &self,
        target: &TargetSpec,
        path: &str,
    ) -> Result<String> {
        let container = &target.container;
        let abs_path = self
            .resolve_container_path(container, path, target.workdir.as_deref())
            .await?;

        // Prefer GNU-style indicators (`-1Ap`), fall back to POSIX `-1a` for minimal BusyBox/Alpine.
        let res = self
            .exec_raw(
                container,
                vec![
                    "sh".into(),
                    "-c".into(),
                    r#"ls -1Ap -- "$1" 2>/dev/null || ls -1a -- "$1""#.into(),
                    "sandbox-mcp".into(),
                    abs_path,
                ],
                None,
                None,
                target.default_user.clone(),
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
}
