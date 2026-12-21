use anyhow::{Result, anyhow};
use serde::Serialize;
use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, Notify, RwLock};
use uuid::Uuid;

use crate::{
    backend::{PtyControl, PtyEvent, PtyOpenRequest, TargetTransport},
    config::{PtyConfig, TargetSpec},
};

#[cfg_attr(not(test), expect(dead_code, reason = "wired by PTY tools commit"))]
#[derive(Debug, Clone, Serialize)]
pub struct PtySessionSummary {
    pub session_id: String,
    pub target_id: String,
    pub cols: u16,
    pub rows: u16,
    pub closed: bool,
    pub cursor: u64,
    pub idle_secs: u64,
    pub last_error: Option<String>,
}

#[cfg_attr(not(test), expect(dead_code, reason = "wired by PTY tools commit"))]
#[derive(Debug, Clone, Serialize)]
pub struct PtyReadResult {
    pub session_id: String,
    pub output: String,
    pub cursor: u64,
    pub truncated: bool,
    pub closed: bool,
    pub last_error: Option<String>,
}

#[cfg_attr(not(test), expect(dead_code, reason = "wired by PTY tools commit"))]
#[derive(Debug, Clone, Serialize)]
pub struct PtyWriteResult {
    pub session_id: String,
    pub bytes_written: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read: Option<PtyReadResult>,
}

#[cfg_attr(not(test), expect(dead_code, reason = "wired by PTY tools commit"))]
#[derive(Debug, Clone, Default)]
pub struct OpenSessionParams {
    pub command: Option<Vec<String>>,
    pub workdir: Option<String>,
    pub env: Option<Vec<String>>,
    pub user: Option<String>,
    pub cols: Option<u16>,
    pub rows: Option<u16>,
}

#[cfg_attr(not(test), expect(dead_code, reason = "wired by PTY tools commit"))]
#[derive(Debug)]
struct PtyRingBuffer {
    buf: VecDeque<u8>,
    capacity: usize,
    total_written: u64,
}

#[cfg_attr(not(test), expect(dead_code, reason = "wired by PTY tools commit"))]
impl PtyRingBuffer {
    fn new(capacity: usize) -> Self {
        Self {
            buf: VecDeque::with_capacity(capacity.min(64 * 1024)),
            capacity: capacity.max(1),
            total_written: 0,
        }
    }

    fn oldest_offset(&self) -> u64 {
        self.total_written.saturating_sub(self.buf.len() as u64)
    }

    fn latest_offset(&self) -> u64 {
        self.total_written
    }

    fn push(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        self.total_written = self.total_written.saturating_add(data.len() as u64);
        if data.len() >= self.capacity {
            self.buf.clear();
            let start = data.len() - self.capacity;
            self.buf.extend(&data[start..]);
            return;
        }
        let overflow = (self.buf.len() + data.len()).saturating_sub(self.capacity);
        if overflow > 0 {
            self.buf.drain(..overflow);
        }
        self.buf.extend(data);
    }

    fn read_from(&self, cursor: u64, max_bytes: usize) -> (Vec<u8>, u64, bool) {
        let oldest = self.oldest_offset();
        let latest = self.latest_offset();

        let (start, mut truncated) = if cursor < oldest {
            (oldest, true)
        } else if cursor > latest {
            (latest, false)
        } else {
            (cursor, false)
        };

        let avail = (latest - start) as usize;
        let skip = (start - oldest) as usize;
        let take = avail.min(max_bytes);
        if take < avail {
            truncated = true;
        }

        let out: Vec<u8> = self.buf.iter().skip(skip).take(take).copied().collect();
        let next_cursor = start + out.len() as u64;
        (out, next_cursor, truncated)
    }
}

#[cfg_attr(not(test), expect(dead_code, reason = "wired by PTY tools commit"))]
struct PtyState {
    buffer: PtyRingBuffer,
    last_activity: Instant,
    cols: u16,
    rows: u16,
    closed: bool,
    last_error: Option<String>,
}

#[cfg_attr(not(test), expect(dead_code, reason = "wired by PTY tools commit"))]
struct PtySession {
    id: String,
    target_id: String,
    control: Arc<dyn PtyControl>,
    state: Mutex<PtyState>,
    notify: Notify,
}

#[cfg_attr(not(test), expect(dead_code, reason = "wired by PTY tools commit"))]
impl PtySession {
    async fn summary(&self) -> PtySessionSummary {
        let st = self.state.lock().await;
        PtySessionSummary {
            session_id: self.id.clone(),
            target_id: self.target_id.clone(),
            cols: st.cols,
            rows: st.rows,
            closed: st.closed,
            cursor: st.buffer.latest_offset(),
            idle_secs: st.last_activity.elapsed().as_secs(),
            last_error: st.last_error.clone(),
        }
    }
}

#[derive(Clone)]
pub struct PtyManager {
    config: PtyConfig,
    #[cfg_attr(not(test), expect(dead_code, reason = "wired by PTY tools commit"))]
    max_output_bytes: usize,
    sessions: Arc<RwLock<HashMap<String, Arc<PtySession>>>>,
}

impl PtyManager {
    pub fn new(config: PtyConfig, max_output_bytes: usize) -> Self {
        Self {
            config,
            max_output_bytes: max_output_bytes.max(1024),
            sessions: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    #[cfg_attr(not(test), expect(dead_code, reason = "wired by PTY tools commit"))]
    pub async fn open_session(
        &self,
        transport: &dyn TargetTransport,
        target: &TargetSpec,
        params: OpenSessionParams,
    ) -> Result<PtySessionSummary> {
        {
            let sessions = self.sessions.read().await;
            let active_for_target = sessions
                .values()
                .filter(|s| s.target_id == target.id)
                .count();
            if active_for_target >= self.config.max_sessions_per_target {
                return Err(anyhow!(
                    "target '{}' already has {} active PTY session(s) (limit: {}); close an existing session first",
                    target.id,
                    active_for_target,
                    self.config.max_sessions_per_target
                ));
            }
        }

        let cols = params.cols.unwrap_or(self.config.default_cols).max(1);
        let rows = params.rows.unwrap_or(self.config.default_rows).max(1);
        let command = resolve_pty_command(params.command, target.shell.as_deref());

        let attachment = transport
            .open_pty(
                target,
                PtyOpenRequest {
                    command,
                    workdir: params.workdir,
                    env: params.env,
                    user: params.user,
                    cols,
                    rows,
                },
            )
            .await?;

        let id = format!("pty-{}", &Uuid::new_v4().simple().to_string()[..12]);
        let session = Arc::new(PtySession {
            id: id.clone(),
            target_id: target.id.clone(),
            control: attachment.control,
            state: Mutex::new(PtyState {
                buffer: PtyRingBuffer::new(self.config.buffer_bytes),
                last_activity: Instant::now(),
                cols,
                rows,
                closed: false,
                last_error: None,
            }),
            notify: Notify::new(),
        });

        let session_bg = session.clone();
        let mut rx = attachment.output;
        tokio::spawn(async move {
            while let Some(evt) = rx.recv().await {
                let mut st = session_bg.state.lock().await;
                match evt {
                    PtyEvent::Output(chunk) => {
                        st.buffer.push(&chunk);
                        st.last_activity = Instant::now();
                    }
                    PtyEvent::Error(err) => {
                        st.last_error = Some(err);
                        st.closed = true;
                        st.last_activity = Instant::now();
                        drop(st);
                        session_bg.notify.notify_waiters();
                        return;
                    }
                    PtyEvent::Closed => {
                        st.closed = true;
                        st.last_activity = Instant::now();
                        drop(st);
                        session_bg.notify.notify_waiters();
                        return;
                    }
                }
                drop(st);
                session_bg.notify.notify_waiters();
            }

            let mut st = session_bg.state.lock().await;
            st.closed = true;
            drop(st);
            session_bg.notify.notify_waiters();
        });

        let summary = session.summary().await;
        self.sessions.write().await.insert(id, session);
        Ok(summary)
    }

    #[cfg_attr(not(test), expect(dead_code, reason = "wired by PTY tools commit"))]
    pub async fn write_session(
        &self,
        session_id: &str,
        data: &str,
        wait_ms: Option<u64>,
        strip_ansi_output: bool,
    ) -> Result<PtyWriteResult> {
        let session = self.get_session(session_id).await?;
        let start_cursor = {
            let mut st = session.state.lock().await;
            if st.closed {
                return Err(anyhow!("PTY session '{session_id}' is already closed"));
            }
            st.last_activity = Instant::now();
            st.buffer.latest_offset()
        };

        let bytes = data.as_bytes();
        session.control.write(bytes).await?;

        let read = if let Some(wait) = wait_ms.filter(|w| *w > 0) {
            Some(
                self.read_from_session(&session, start_cursor, wait, strip_ansi_output)
                    .await,
            )
        } else {
            None
        };

        Ok(PtyWriteResult {
            session_id: session_id.to_string(),
            bytes_written: bytes.len(),
            read,
        })
    }

    #[cfg_attr(not(test), expect(dead_code, reason = "wired by PTY tools commit"))]
    pub async fn read_session(
        &self,
        session_id: &str,
        cursor: Option<u64>,
        timeout_ms: Option<u64>,
        strip_ansi_output: bool,
    ) -> Result<PtyReadResult> {
        let session = self.get_session(session_id).await?;
        let start_cursor = cursor.unwrap_or(0);
        let wait = timeout_ms.unwrap_or(0);
        Ok(self
            .read_from_session(&session, start_cursor, wait, strip_ansi_output)
            .await)
    }

    #[cfg_attr(not(test), expect(dead_code, reason = "wired by PTY tools commit"))]
    async fn read_from_session(
        &self,
        session: &Arc<PtySession>,
        start_cursor: u64,
        wait_ms: u64,
        strip_ansi_output: bool,
    ) -> PtyReadResult {
        if wait_ms > 0 {
            let deadline = tokio::time::Instant::now() + Duration::from_millis(wait_ms.min(30_000));
            loop {
                let notified = session.notify.notified();
                {
                    let st = session.state.lock().await;
                    if st.buffer.latest_offset() > start_cursor || st.closed {
                        break;
                    }
                }
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }
                if tokio::time::timeout(remaining, notified).await.is_err() {
                    break;
                }
            }
        }

        let (raw, next_cursor, truncated, closed, last_error) = {
            let mut st = session.state.lock().await;
            st.last_activity = Instant::now();
            let (data, next, trunc) = st.buffer.read_from(start_cursor, self.max_output_bytes);
            (data, next, trunc, st.closed, st.last_error.clone())
        };

        let text = String::from_utf8_lossy(&raw).to_string();
        let output = if strip_ansi_output {
            strip_ansi(&text)
        } else {
            text
        };

        PtyReadResult {
            session_id: session.id.clone(),
            output,
            cursor: next_cursor,
            truncated,
            closed,
            last_error,
        }
    }

    #[cfg_attr(not(test), expect(dead_code, reason = "wired by PTY tools commit"))]
    pub async fn resize_session(&self, session_id: &str, cols: u16, rows: u16) -> Result<()> {
        let session = self.get_session(session_id).await?;
        let cols = cols.max(1);
        let rows = rows.max(1);
        session.control.resize(cols, rows).await?;
        let mut st = session.state.lock().await;
        st.cols = cols;
        st.rows = rows;
        st.last_activity = Instant::now();
        Ok(())
    }

    pub async fn close_session(&self, session_id: &str) -> Result<()> {
        let session = self
            .sessions
            .write()
            .await
            .remove(session_id)
            .ok_or_else(|| anyhow!("unknown PTY session '{session_id}'"))?;
        let _ = session.control.close().await;
        let mut st = session.state.lock().await;
        st.closed = true;
        drop(st);
        session.notify.notify_waiters();
        Ok(())
    }

    #[cfg_attr(not(test), expect(dead_code, reason = "wired by PTY tools commit"))]
    pub async fn list_sessions(&self, target_filter: Option<&str>) -> Vec<PtySessionSummary> {
        let sessions: Vec<Arc<PtySession>> = self
            .sessions
            .read()
            .await
            .values()
            .filter(|s| target_filter.is_none_or(|t| s.target_id == t))
            .cloned()
            .collect();
        let mut out = Vec::with_capacity(sessions.len());
        for s in sessions {
            out.push(s.summary().await);
        }
        out.sort_by(|a, b| a.session_id.cmp(&b.session_id));
        out
    }

    pub async fn reap_idle(&self) -> usize {
        if self.config.idle_timeout_secs == 0 {
            return 0;
        }
        let max_idle = Duration::from_secs(self.config.idle_timeout_secs);
        let candidates: Vec<(String, Arc<PtySession>)> = {
            let map = self.sessions.read().await;
            map.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
        };

        let mut to_remove = Vec::new();
        for (id, session) in candidates {
            let st = session.state.lock().await;
            if st.last_activity.elapsed() >= max_idle {
                to_remove.push(id);
            }
        }

        let mut reaped = 0;
        for id in to_remove {
            if self.close_session(&id).await.is_ok() {
                reaped += 1;
            }
        }
        reaped
    }

    pub fn spawn_reaper(&self) -> tokio::task::JoinHandle<()> {
        let mgr = self.clone();
        let interval_secs = (mgr.config.idle_timeout_secs / 4).clamp(15, 60);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(interval_secs));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                ticker.tick().await;
                let reaped = mgr.reap_idle().await;
                if reaped > 0 {
                    tracing::info!(reaped, "reaped idle PTY sessions");
                }
            }
        })
    }

    #[cfg_attr(not(test), expect(dead_code, reason = "wired by PTY tools commit"))]
    pub async fn shutdown_all(&self) -> usize {
        let sessions: Vec<Arc<PtySession>> = self
            .sessions
            .write()
            .await
            .drain()
            .map(|(_, s)| s)
            .collect();
        let count = sessions.len();
        for session in sessions {
            let _ = session.control.close().await;
            let mut st = session.state.lock().await;
            st.closed = true;
            drop(st);
            session.notify.notify_waiters();
        }
        count
    }

    #[cfg_attr(not(test), expect(dead_code, reason = "wired by PTY tools commit"))]
    async fn get_session(&self, session_id: &str) -> Result<Arc<PtySession>> {
        self.sessions
            .read()
            .await
            .get(session_id)
            .cloned()
            .ok_or_else(|| anyhow!("unknown PTY session '{session_id}'"))
    }
}

#[cfg_attr(not(test), expect(dead_code, reason = "wired by PTY tools commit"))]
fn resolve_pty_command(explicit: Option<Vec<String>>, target_shell: Option<&str>) -> Vec<String> {
    if let Some(cmd) = explicit.filter(|c| !c.is_empty()) {
        return cmd;
    }
    if let Some(shell) = target_shell.map(str::trim).filter(|s| !s.is_empty()) {
        return vec![shell.to_string(), "-i".to_string()];
    }
    // Portable interactive shell detection across Debian/Ubuntu/Arch/Alpine containers.
    vec![
        "sh".to_string(),
        "-c".to_string(),
        "if [ -x /bin/bash ]; then exec /bin/bash -i; else exec /bin/sh -i; fi".to_string(),
    ]
}

/// Strip ANSI escape sequences (CSI, OSC, simple ESC sequences) and normalize CRLF to LF.
#[cfg_attr(not(test), expect(dead_code, reason = "wired by PTY tools commit"))]
pub fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();

    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.peek().copied() {
                // CSI: ESC [ ... <final byte 0x40..=0x7E>
                Some('[') => {
                    chars.next();
                    for ch in chars.by_ref() {
                        if ('@'..='~').contains(&ch) {
                            break;
                        }
                    }
                }
                // OSC: ESC ] ... (BEL or ST = ESC \)
                Some(']') => {
                    chars.next();
                    while let Some(ch) = chars.next() {
                        if ch == '\x07' {
                            break;
                        }
                        if ch == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                // Character set designations: ESC ( X, ESC ) X, etc.
                Some('(' | ')' | '*' | '+' | '-' | '.' | '/') => {
                    chars.next();
                    chars.next();
                }
                // Other single-character ESC sequences
                Some(_) => {
                    chars.next();
                }
                None => {}
            },
            '\r' => {
                if chars.peek() != Some(&'\n') {
                    out.push('\r');
                }
            }
            _ => out.push(c),
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{
        ExecRequest, ExecResult, LineRange, PtyAttachment, TargetHealth, WriteReport,
    };
    use futures_util::future::BoxFuture;
    use tokio::sync::mpsc;

    struct MockPtyControl {
        tx: mpsc::Sender<PtyEvent>,
        last_resize: Mutex<Option<(u16, u16)>>,
        closed: Mutex<bool>,
    }

    impl PtyControl for MockPtyControl {
        fn write<'a>(&'a self, data: &'a [u8]) -> BoxFuture<'a, Result<()>> {
            Box::pin(async move {
                let mut echoed = b"echo:".to_vec();
                echoed.extend_from_slice(data);
                let _ = self.tx.send(PtyEvent::Output(echoed)).await;
                Ok(())
            })
        }

        fn resize(&self, cols: u16, rows: u16) -> BoxFuture<'_, Result<()>> {
            Box::pin(async move {
                *self.last_resize.lock().await = Some((cols, rows));
                Ok(())
            })
        }

        fn close(&self) -> BoxFuture<'_, Result<()>> {
            Box::pin(async move {
                *self.closed.lock().await = true;
                let _ = self.tx.send(PtyEvent::Closed).await;
                Ok(())
            })
        }
    }

    struct MockTransport;

    impl TargetTransport for MockTransport {
        fn ping(&self) -> BoxFuture<'_, Result<String>> {
            Box::pin(async { Ok("OK".into()) })
        }
        fn check_target<'a>(&'a self, t: &'a TargetSpec) -> BoxFuture<'a, Result<TargetHealth>> {
            Box::pin(async move {
                Ok(TargetHealth {
                    id: t.id.clone(),
                    reachable: true,
                    state: Some("running".into()),
                    detail: None,
                })
            })
        }
        fn exec_command<'a>(
            &'a self,
            _t: &'a TargetSpec,
            _r: ExecRequest,
        ) -> BoxFuture<'a, Result<ExecResult>> {
            Box::pin(async { Err(anyhow!("unused")) })
        }
        fn open_pty<'a>(
            &'a self,
            _t: &'a TargetSpec,
            _r: PtyOpenRequest,
        ) -> BoxFuture<'a, Result<PtyAttachment>> {
            Box::pin(async {
                let (tx, rx) = mpsc::channel(16);
                let control = Arc::new(MockPtyControl {
                    tx,
                    last_resize: Mutex::new(None),
                    closed: Mutex::new(false),
                });
                Ok(PtyAttachment {
                    control,
                    output: rx,
                })
            })
        }
        fn read_file<'a>(
            &'a self,
            _t: &'a TargetSpec,
            _p: &'a str,
            _r: LineRange,
        ) -> BoxFuture<'a, Result<String>> {
            Box::pin(async { Err(anyhow!("unused")) })
        }
        fn write_file<'a>(
            &'a self,
            _t: &'a TargetSpec,
            _p: &'a str,
            _c: &'a [u8],
        ) -> BoxFuture<'a, Result<WriteReport>> {
            Box::pin(async { Err(anyhow!("unused")) })
        }
        fn list_dir<'a>(
            &'a self,
            _t: &'a TargetSpec,
            _p: &'a str,
        ) -> BoxFuture<'a, Result<String>> {
            Box::pin(async { Err(anyhow!("unused")) })
        }
    }

    fn test_target(id: &str) -> TargetSpec {
        TargetSpec {
            id: id.into(),
            container: format!("c-{id}"),
            description: None,
            workdir: Some("/workspace".into()),
            default_user: None,
            shell: None,
            env: HashMap::new(),
            backend: None,
        }
    }

    #[test]
    fn ring_buffer_tracks_offsets_and_truncation() {
        let mut rb = PtyRingBuffer::new(8);
        rb.push(b"abcd");
        let (out, cur, trunc) = rb.read_from(0, 100);
        assert_eq!(out, b"abcd");
        assert_eq!(cur, 4);
        assert!(!trunc);

        rb.push(b"efghij");
        assert_eq!(rb.oldest_offset(), 2);
        assert_eq!(rb.latest_offset(), 10);

        let (out, cur, trunc) = rb.read_from(0, 100);
        assert_eq!(out, b"cdefghij");
        assert_eq!(cur, 10);
        assert!(trunc);

        let (out, cur, trunc) = rb.read_from(6, 2);
        assert_eq!(out, b"gh");
        assert_eq!(cur, 8);
        assert!(trunc);
    }

    #[test]
    fn strips_ansi_sequences_and_crlf() {
        let raw = "\x1b]0;title\x07\x1b[32mhello\x1b[0m world\r\n\x1b]1;x\x1b\\done\x1b(B!";
        assert_eq!(strip_ansi(raw), "hello world\ndone!");
    }

    #[tokio::test]
    async fn pty_manager_lifecycle_limits_and_shutdown() {
        let mgr = PtyManager::new(
            PtyConfig {
                max_sessions_per_target: 1,
                idle_timeout_secs: 0,
                buffer_bytes: 1024,
                default_cols: 80,
                default_rows: 24,
            },
            4096,
        );
        let transport = MockTransport;
        let t = test_target("dev");

        let s1 = mgr
            .open_session(&transport, &t, OpenSessionParams::default())
            .await
            .unwrap();
        assert_eq!(s1.target_id, "dev");
        assert_eq!(s1.cols, 80);

        // Enforce per-target session limit
        assert!(
            mgr.open_session(&transport, &t, OpenSessionParams::default())
                .await
                .is_err()
        );

        let wr = mgr
            .write_session(&s1.session_id, "ls\n", Some(500), true)
            .await
            .unwrap();
        let read = wr.read.unwrap();
        assert_eq!(read.output, "echo:ls\n");
        assert_eq!(read.cursor, 8);

        // Incremental read from latest cursor returns empty
        let r2 = mgr
            .read_session(&s1.session_id, Some(read.cursor), Some(0), true)
            .await
            .unwrap();
        assert!(r2.output.is_empty());

        mgr.resize_session(&s1.session_id, 132, 43).await.unwrap();
        assert_eq!(mgr.list_sessions(None).await[0].cols, 132);
        assert_eq!(mgr.list_sessions(Some("other")).await.len(), 0);

        let closed_count = mgr.shutdown_all().await;
        assert_eq!(closed_count, 1);
        assert!(mgr.list_sessions(None).await.is_empty());
    }
}
