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

/// Upper bound buffered in memory when slicing `read_file` by line range.
const LINE_RANGE_READ_CAP_BYTES: usize = 16 * 1024 * 1024;

const READ_FILE_SCRIPT: &str = r#"if [ ! -e "$1" ]; then
    printf "file '%s' not found\n" "$1" >&2
    exit 2
fi
if [ -d "$1" ]; then
    printf "'%s' is a directory, not a file\n" "$1" >&2
    exit 3
fi
if head -c 0 </dev/null 2>/dev/null; then
    exec head -c "$2" < "$1"
else
    exec cat < "$1"
fi"#;

const WRITE_OVERWRITE_SCRIPT: &str = r#"set -eu
if [ "$1" != "/" ]; then
    mkdir -p "$1"
fi
if [ "$3" -eq 0 ]; then
    : > "$2"
elif head -c 0 </dev/null 2>/dev/null; then
    head -c "$3" > "$2"
else
    cat > "$2"
fi"#;

const WRITE_APPEND_SCRIPT: &str = r#"set -eu
if [ "$1" != "/" ]; then
    mkdir -p "$1"
fi
if [ "$3" -eq 0 ]; then
    : >> "$2"
elif head -c 0 </dev/null 2>/dev/null; then
    head -c "$3" >> "$2"
else
    cat >> "$2"
fi"#;

enum FsExecAttempt<T> {
    Completed(T),
    /// Container is stopped/paused or has no `/bin/sh` (e.g. distroless image).
    ExecUnavailable(anyhow::Error),
}

fn split_parent_and_file_name(abs_path: &str) -> Result<(&str, &str)> {
    if abs_path == "/" || abs_path.ends_with('/') {
        return Err(anyhow!(
            "invalid file path '{abs_path}': path points to a directory"
        ));
    }
    let last_seg = abs_path.rsplit('/').next().unwrap_or_default();
    if matches!(last_seg, "" | "." | "..") {
        return Err(anyhow!(
            "invalid file path '{abs_path}': path points to a directory"
        ));
    }
    let p = Path::new(abs_path);
    let parent = p
        .parent()
        .and_then(|d| d.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("/");
    let file_name = p
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow!("invalid file path '{abs_path}': missing file name"))?;
    Ok((parent, file_name))
}

fn format_read_content(content_bytes: &[u8], range: LineRange) -> String {
    let content = String::from_utf8_lossy(content_bytes);
    match (range.start_line, range.end_line) {
        (None, None) => content.into_owned(),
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
    }
}

fn is_exec_unavailable_message(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("is not running")
        || lower.contains("is paused")
        || lower.contains("is restarting")
}

fn is_missing_shell_exec_output(exit_code: i64, output: &str) -> bool {
    if !matches!(exit_code, 126 | 127) {
        return false;
    }
    let lower = output.to_ascii_lowercase();
    (lower.contains("oci runtime exec failed")
        || lower.contains("unable to start container process"))
        && lower.contains("executable file not found")
}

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

        // Stream via `docker exec` first so reads execute inside PID 1's live mount
        // namespace (`pivot_root`, volume submounts, tmpfs, and user permissions).
        // Docker's `/archive` API resolves against the pre-pivot host rootfs and
        // either 404s on post-pivot directories (such as `/workspace`) or reads
        // stale pre-pivot files. Fall back to `/archive` only when exec itself
        // cannot run (stopped or shell-less distroless containers).
        let content_bytes = match self
            .read_file_via_exec(container, &abs_path, range, target.default_user.clone())
            .await?
        {
            FsExecAttempt::Completed(bytes) => bytes,
            FsExecAttempt::ExecUnavailable(_) => {
                self.read_file_via_archive(container, &abs_path).await?
            }
        };

        let out = format_read_content(&content_bytes, range);
        Ok(self.truncate(out))
    }

    async fn read_file_via_exec(
        &self,
        container: &str,
        abs_path: &str,
        range: LineRange,
        user: Option<String>,
    ) -> Result<FsExecAttempt<Vec<u8>>> {
        let read_cap = if range.start_line.is_none() && range.end_line.is_none() {
            // Read slightly past `max_output_bytes` so `truncate()` detects overflow
            // and finds a clean UTF-8 char boundary without streaming huge files.
            self.max_output_bytes.saturating_add(16)
        } else {
            self.max_output_bytes
                .saturating_mul(64)
                .max(LINE_RANGE_READ_CAP_BYTES)
        };

        let exec = match self
            .docker
            .create_exec(
                container,
                ExecConfig {
                    attach_stdin: Some(false),
                    attach_stdout: Some(true),
                    attach_stderr: Some(true),
                    tty: Some(false),
                    cmd: Some(vec![
                        "sh".into(),
                        "-c".into(),
                        READ_FILE_SCRIPT.into(),
                        "sandbox-mcp".into(),
                        abs_path.to_string(),
                        read_cap.to_string(),
                    ]),
                    user,
                    ..Default::default()
                },
            )
            .await
        {
            Ok(exec) => exec,
            Err(e) => {
                let msg = format!("{e:#}");
                if is_exec_unavailable_message(&msg) {
                    return Ok(FsExecAttempt::ExecUnavailable(anyhow::Error::new(e)));
                }
                return Err(e).with_context(|| {
                    format!("failed to create read exec in container '{container}'")
                });
            }
        };

        let timeout = Duration::from_secs(self.resolve_timeout(None).effective_secs.max(10));
        let exec_outcome = tokio::time::timeout(timeout, async {
            let started = match self.docker.start_exec(&exec.id, None).await {
                Ok(s) => s,
                Err(e) => return Err(anyhow::Error::new(e).context("failed to start read exec")),
            };

            let mut stdout_buf = Vec::new();
            let mut stderr_buf = Vec::new();
            if let StartExecResults::Attached { mut output, .. } = started {
                let err_cap = self.max_output_bytes;
                while let Some(chunk) = output.next().await {
                    match chunk.context("read exec output stream error")? {
                        LogOutput::StdOut { message } | LogOutput::Console { message } => {
                            if stdout_buf.len() < read_cap {
                                let remaining = read_cap - stdout_buf.len();
                                stdout_buf
                                    .extend_from_slice(&message[..message.len().min(remaining)]);
                            }
                        }
                        LogOutput::StdErr { message } => {
                            if stderr_buf.len() < err_cap {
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
        .map_err(|_| {
            anyhow!(
                "reading '{abs_path}' from container '{container}' timed out after {}s",
                timeout.as_secs()
            )
        })?;

        let (stdout_buf, stderr_buf) = match exec_outcome {
            Ok(pair) => pair,
            Err(e) => {
                let msg = format!("{e:#}");
                if is_exec_unavailable_message(&msg) {
                    return Ok(FsExecAttempt::ExecUnavailable(e));
                }
                return Err(e);
            }
        };

        let inspect = self
            .docker
            .inspect_exec(&exec.id)
            .await
            .context("failed to inspect read exec exit status")?;
        let exit_code = inspect.exit_code.unwrap_or(-1);
        if exit_code != 0 {
            let stderr = String::from_utf8_lossy(&stderr_buf);
            let stdout = String::from_utf8_lossy(&stdout_buf);
            let combined = if stderr.trim().is_empty() {
                stdout.trim()
            } else {
                stderr.trim()
            };
            if is_missing_shell_exec_output(exit_code, combined) {
                return Ok(FsExecAttempt::ExecUnavailable(anyhow!("{combined}")));
            }
            if combined.is_empty() {
                return Err(anyhow!(
                    "failed to read '{abs_path}' from container '{container}' (exit {exit_code})"
                ));
            }
            return Err(anyhow!("{combined}"));
        }

        Ok(FsExecAttempt::Completed(stdout_buf))
    }

    async fn read_file_via_archive(&self, container: &str, abs_path: &str) -> Result<Vec<u8>> {
        let mut stream = self.docker.download_from_container(
            container,
            Some(DownloadFromContainerOptions {
                path: abs_path.to_string(),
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
        Ok(content_bytes)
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
        let (parent, file_name) = split_parent_and_file_name(&abs_path)?;

        // Stream directly inside PID 1's live mount namespace via `docker exec` for
        // both overwrite and append modes so `pivot_root` persistent rootfs volumes
        // (e.g. `/workspace/...`), runtime mounts, symlinks, and `default_user`
        // ownership all behave consistently with `exec_command` and `pty_*`.
        match self
            .write_file_via_exec(
                container,
                parent,
                &abs_path,
                content,
                opts.append,
                target.default_user.clone(),
            )
            .await?
        {
            FsExecAttempt::Completed(()) => {}
            FsExecAttempt::ExecUnavailable(reason) => {
                if opts.append {
                    return Err(reason.context(format!(
                        "cannot append to '{abs_path}' while exec is unavailable in container '{container}'"
                    )));
                }
                self.write_file_via_archive(container, parent, file_name, &abs_path, content)
                    .await?;
            }
        }

        Ok(WriteReport {
            bytes_written: content.len(),
            target: target.id.clone(),
            path: abs_path,
            appended: opts.append,
        })
    }

    async fn write_file_via_exec(
        &self,
        container: &str,
        parent: &str,
        abs_path: &str,
        content: &[u8],
        append: bool,
        user: Option<String>,
    ) -> Result<FsExecAttempt<()>> {
        let script = if append {
            WRITE_APPEND_SCRIPT
        } else {
            WRITE_OVERWRITE_SCRIPT
        };
        let verb = if append { "append to" } else { "write" };
        let attach_stdin = !content.is_empty();

        // Prefer `head -c <len>` so the reader exits as soon as exact bytes arrive,
        // avoiding hangs if an intermediate Docker proxy does not forward TCP half-close.
        let exec = match self
            .docker
            .create_exec(
                container,
                ExecConfig {
                    attach_stdin: Some(attach_stdin),
                    attach_stdout: Some(true),
                    attach_stderr: Some(true),
                    tty: Some(false),
                    cmd: Some(vec![
                        "sh".into(),
                        "-c".into(),
                        script.into(),
                        "sandbox-mcp".into(),
                        parent.to_string(),
                        abs_path.to_string(),
                        content.len().to_string(),
                    ]),
                    user,
                    ..Default::default()
                },
            )
            .await
        {
            Ok(exec) => exec,
            Err(e) => {
                let msg = format!("{e:#}");
                if is_exec_unavailable_message(&msg) {
                    return Ok(FsExecAttempt::ExecUnavailable(anyhow::Error::new(e)));
                }
                return Err(e).with_context(|| {
                    format!("failed to create write exec in container '{container}'")
                });
            }
        };

        let timeout = Duration::from_secs(self.resolve_timeout(None).effective_secs.max(10));
        let exec_outcome = tokio::time::timeout(timeout, async {
            let started = match self.docker.start_exec(&exec.id, None).await {
                Ok(s) => s,
                Err(e) => return Err(anyhow::Error::new(e).context("failed to start write exec")),
            };

            let StartExecResults::Attached {
                mut output,
                mut input,
            } = started
            else {
                return Err(anyhow!("write exec detached unexpectedly"));
            };

            let write_fut = async {
                if attach_stdin {
                    input
                        .write_all(content)
                        .await
                        .context("failed to stream bytes to container stdin")?;
                    input
                        .flush()
                        .await
                        .context("failed to flush container stdin")?;
                    let _ = input.shutdown().await;
                }
                Ok::<_, anyhow::Error>(())
            };

            let read_fut = async {
                let mut stdout_buf = Vec::new();
                let mut stderr_buf = Vec::new();
                let cap = self.max_output_bytes;
                while let Some(chunk) = output.next().await {
                    match chunk.context("write exec output stream error")? {
                        LogOutput::StdErr { message } => {
                            if stderr_buf.len() < cap {
                                stderr_buf.extend_from_slice(&message);
                            }
                        }
                        LogOutput::StdOut { message } | LogOutput::Console { message } => {
                            if stdout_buf.len() < cap {
                                stdout_buf.extend_from_slice(&message);
                            }
                        }
                        LogOutput::StdIn { .. } => {}
                    }
                }
                Ok::<_, anyhow::Error>((stdout_buf, stderr_buf))
            };

            let (write_res, read_res) = tokio::join!(write_fut, read_fut);
            let (stdout_buf, stderr_buf) = read_res?;
            Ok::<_, anyhow::Error>((write_res, stdout_buf, stderr_buf))
        })
        .await
        .map_err(|_| anyhow!("{verb} '{abs_path}' timed out after {}s", timeout.as_secs()))?;

        let (write_res, stdout_buf, stderr_buf) = match exec_outcome {
            Ok(tuple) => tuple,
            Err(e) => {
                let msg = format!("{e:#}");
                if is_exec_unavailable_message(&msg) {
                    return Ok(FsExecAttempt::ExecUnavailable(e));
                }
                return Err(e);
            }
        };

        let inspect = self
            .docker
            .inspect_exec(&exec.id)
            .await
            .context("failed to inspect write exec exit status")?;
        let exit_code = inspect.exit_code.unwrap_or(-1);
        if exit_code != 0 {
            let stderr = String::from_utf8_lossy(&stderr_buf);
            let stdout = String::from_utf8_lossy(&stdout_buf);
            let combined = if stderr.trim().is_empty() {
                stdout.trim()
            } else {
                stderr.trim()
            };
            if is_missing_shell_exec_output(exit_code, combined) {
                return Ok(FsExecAttempt::ExecUnavailable(anyhow!("{combined}")));
            }
            return Err(anyhow!(
                "failed to {verb} '{abs_path}' (exit {exit_code}): {combined}"
            ));
        }

        write_res?;
        Ok(FsExecAttempt::Completed(()))
    }

    async fn write_file_via_archive(
        &self,
        container: &str,
        parent: &str,
        file_name: &str,
        abs_path: &str,
        content: &[u8],
    ) -> Result<()> {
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

        Ok(())
    }

    pub(super) async fn list_dir_in_target(
        &self,
        target: &TargetSpec,
        path: &str,
    ) -> Result<String> {
        let container = &target.container;
        self.ensure_managed(container).await?;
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
        if res.timed_out {
            return Err(anyhow!(
                "list_dir timed out after {}s",
                res.effective_timeout_secs
            ));
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_parent_and_file_name_handles_nested_and_root_files() {
        assert_eq!(
            split_parent_and_file_name("/workspace/patches/test.txt").unwrap(),
            ("/workspace/patches", "test.txt")
        );
        assert_eq!(
            split_parent_and_file_name("/test.txt").unwrap(),
            ("/", "test.txt")
        );
    }

    #[test]
    fn split_parent_and_file_name_rejects_directory_paths() {
        for dir_path in ["/", "/workspace/", "/workspace/.", "/workspace/.."] {
            assert!(
                split_parent_and_file_name(dir_path).is_err(),
                "expected error for {dir_path}"
            );
        }
    }

    #[test]
    fn format_read_content_supports_full_and_ranged_reads() {
        let raw = b"alpha\nbeta\ngamma\ndelta\n";
        assert_eq!(
            format_read_content(raw, LineRange::default()),
            "alpha\nbeta\ngamma\ndelta\n"
        );
        assert_eq!(
            format_read_content(
                raw,
                LineRange {
                    start_line: Some(2),
                    end_line: Some(3),
                }
            ),
            "2: beta\n3: gamma"
        );
        assert_eq!(
            format_read_content(
                raw,
                LineRange {
                    start_line: Some(3),
                    end_line: None,
                }
            ),
            "3: gamma\n4: delta"
        );
    }

    #[test]
    fn detects_only_exec_unavailable_conditions_for_archive_fallback() {
        assert!(is_exec_unavailable_message(
            "Docker API responded with status code 409: Container abc is not running"
        ));
        assert!(is_exec_unavailable_message(
            "Container sandbox-dev is paused"
        ));
        assert!(!is_exec_unavailable_message(
            "file '/workspace/missing.txt' not found"
        ));

        assert!(is_missing_shell_exec_output(
            127,
            r#"OCI runtime exec failed: exec failed: unable to start container process: exec: "sh": executable file not found in $PATH"#
        ));
        assert!(!is_missing_shell_exec_output(
            127,
            "sh: 1: custom_cmd: not found"
        ));
        assert!(!is_missing_shell_exec_output(
            2,
            "file '/workspace/missing.txt' not found"
        ));
    }
}
