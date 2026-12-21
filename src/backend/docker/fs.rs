use anyhow::{Context, Result, anyhow};
use bollard::query_parameters::{DownloadFromContainerOptions, UploadToContainerOptions};
use bytes::Bytes;
use futures_util::StreamExt;
use std::{
    io::{Cursor, Read},
    path::Path,
};
use tar::{Archive, Builder, Header};

use crate::{
    backend::{LineRange, WriteReport, docker::DockerBackend},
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
        })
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
