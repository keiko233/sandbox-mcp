use anyhow::{Context, Result, anyhow};
use bollard::{
    container::LogOutput, exec::StartExecResults, models::ExecConfig,
    query_parameters::ResizeExecOptions,
};
use futures_util::{StreamExt, future::BoxFuture};
use std::{pin::Pin, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncWrite, AsyncWriteExt},
    sync::{Mutex, mpsc},
};

use crate::{
    backend::{
        ExecRequest, ExecResult, PtyAttachment, PtyControl, PtyEvent, PtyOpenRequest,
        docker::DockerBackend, merge_env,
    },
    config::TargetSpec,
};

struct DockerPtyControl {
    docker: bollard::Docker,
    exec_id: String,
    stdin: Mutex<Option<Pin<Box<dyn AsyncWrite + Send>>>>,
}

impl PtyControl for DockerPtyControl {
    fn write<'a>(&'a self, data: &'a [u8]) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut guard = self.stdin.lock().await;
            let Some(writer) = guard.as_mut() else {
                return Err(anyhow!("PTY session is closed"));
            };
            writer
                .write_all(data)
                .await
                .context("failed to write to PTY stdin")?;
            writer.flush().await.context("failed to flush PTY stdin")?;
            Ok(())
        })
    }

    fn resize(&self, cols: u16, rows: u16) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            self.docker
                .resize_exec(
                    &self.exec_id,
                    ResizeExecOptions {
                        w: cols as i32,
                        h: rows as i32,
                    },
                )
                .await
                .with_context(|| {
                    format!("failed to resize exec '{}' to {cols}x{rows}", self.exec_id)
                })
        })
    }

    fn close(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let mut guard = self.stdin.lock().await;
            if let Some(mut writer) = guard.take() {
                // Best-effort EOF/shutdown; closing the sink terminates attached exec streams.
                let _ = writer.shutdown().await;
            }
            Ok(())
        })
    }
}

impl DockerBackend {
    pub(super) async fn exec_in_target(
        &self,
        target: &TargetSpec,
        req: ExecRequest,
    ) -> Result<ExecResult> {
        let workdir = req.workdir.or_else(|| target.workdir.clone());
        let user = req.user.or_else(|| target.default_user.clone());
        let env = merge_env(&target.env, req.env.as_deref());
        self.exec_raw(
            &target.container,
            req.command,
            workdir,
            env,
            user,
            req.timeout_secs,
        )
        .await
    }

    pub(super) async fn exec_raw(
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

        let resolved = self.resolve_timeout(timeout_secs);
        let timeout = Duration::from_secs(resolved.effective_secs);
        let mut stdout_buf = Vec::new();
        let mut stderr_buf = Vec::new();

        // Keep stdout/stderr buffers outside `tokio::time::timeout` so partial output
        // produced before the deadline is preserved instead of dropped on timeout.
        let stream_outcome = tokio::time::timeout(timeout, async {
            let started = self
                .docker
                .start_exec(&exec.id, None)
                .await
                .context("failed to start exec")?;

            if let StartExecResults::Attached { mut output, .. } = started {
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
            Ok::<_, anyhow::Error>(())
        })
        .await;

        match stream_outcome {
            Ok(inner) => {
                inner?;
                let inspect = self
                    .docker
                    .inspect_exec(&exec.id)
                    .await
                    .context("failed to inspect exec exit status")?;

                Ok(ExecResult {
                    exit_code: inspect.exit_code.unwrap_or(-1),
                    stdout: self.truncate(String::from_utf8_lossy(&stdout_buf).to_string()),
                    stderr: self.truncate(String::from_utf8_lossy(&stderr_buf).to_string()),
                    timed_out: false,
                    effective_timeout_secs: resolved.effective_secs,
                    requested_timeout_secs: resolved.requested_secs,
                    timeout_clamped: resolved.clamped,
                })
            }
            Err(_) => Ok(ExecResult {
                // 124 matches POSIX/GNU `timeout(1)` exit status when a command times out.
                exit_code: 124,
                stdout: self.truncate(String::from_utf8_lossy(&stdout_buf).to_string()),
                stderr: self.truncate(String::from_utf8_lossy(&stderr_buf).to_string()),
                timed_out: true,
                effective_timeout_secs: resolved.effective_secs,
                requested_timeout_secs: resolved.requested_secs,
                timeout_clamped: resolved.clamped,
            }),
        }
    }

    pub(super) async fn open_pty_in_target(
        &self,
        target: &TargetSpec,
        req: PtyOpenRequest,
    ) -> Result<PtyAttachment> {
        let container = &target.container;
        self.ensure_managed(container).await?;
        if req.command.is_empty() {
            return Err(anyhow!("PTY command cannot be empty"));
        }

        let workdir = req.workdir.or_else(|| target.workdir.clone());
        let user = req.user.or_else(|| target.default_user.clone());
        let mut env = merge_env(&target.env, req.env.as_deref()).unwrap_or_default();
        if !env.iter().any(|e| e.starts_with("TERM=")) {
            env.push("TERM=xterm-256color".into());
        }

        let exec = self
            .docker
            .create_exec(
                container,
                ExecConfig {
                    attach_stdin: Some(true),
                    attach_stdout: Some(true),
                    attach_stderr: Some(true),
                    tty: Some(true),
                    cmd: Some(req.command),
                    env: Some(env),
                    working_dir: workdir,
                    user,
                    ..Default::default()
                },
            )
            .await
            .with_context(|| format!("failed to create PTY exec in container '{container}'"))?;

        let started = self
            .docker
            .start_exec(&exec.id, None)
            .await
            .context("failed to start PTY exec")?;

        let StartExecResults::Attached { mut output, input } = started else {
            return Err(anyhow!("PTY exec detached unexpectedly"));
        };

        // Best-effort initial resize after attaching.
        let _ = self
            .docker
            .resize_exec(
                &exec.id,
                ResizeExecOptions {
                    w: req.cols as i32,
                    h: req.rows as i32,
                },
            )
            .await;

        let (tx, rx) = mpsc::channel(64);
        tokio::spawn(async move {
            while let Some(chunk) = output.next().await {
                let evt = match chunk {
                    Ok(
                        LogOutput::StdOut { message }
                        | LogOutput::StdErr { message }
                        | LogOutput::Console { message },
                    ) => PtyEvent::Output(message.to_vec()),
                    Ok(LogOutput::StdIn { .. }) => continue,
                    Err(e) => {
                        let _ = tx.send(PtyEvent::Error(e.to_string())).await;
                        break;
                    }
                };
                if tx.send(evt).await.is_err() {
                    break;
                }
            }
            let _ = tx.send(PtyEvent::Closed).await;
        });

        let control = Arc::new(DockerPtyControl {
            docker: self.docker.clone(),
            exec_id: exec.id,
            stdin: Mutex::new(Some(input)),
        });

        Ok(PtyAttachment {
            control,
            output: rx,
        })
    }
}
