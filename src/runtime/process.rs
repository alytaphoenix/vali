//! Shared process supervision for CLI agent runtimes.
//!
//! - Direct spawn (never a shell) with piped stdio and a new Unix process group.
//! - Stdin is closed immediately unless prompt bytes are supplied for Custom.
//! - Stdout frames split only on LF (optional CR stripped); frames over 1 MiB are
//!   discarded through the next LF and reported as a diagnostic. Unicode line
//!   separators such as U+2028 stay inside the frame.
//! - stderr keeps the last 64 KiB in memory and writes at most 1 MiB to stderr.log.
//! - Cancellation or timeout uses one group-kill routine (SIGTERM, 2s grace,
//!   SIGKILL, reap) before exit-status interpretation.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, watch};

use crate::atomic;
use crate::runtime::{RunOutcome, RuntimeEvent, RuntimeEventKind};

/// Frame cap: 1 MiB.
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;
/// In-memory stderr tail cap: 64 KiB.
pub const STDERR_MEMORY_CAP: usize = 64 * 1024;
/// `stderr.log` byte cap: 1 MiB.
pub const STDERR_LOG_CAP: usize = 1024 * 1024;
/// Final answer byte cap: 1 MiB.
pub const MAX_ANSWER_BYTES: usize = 1024 * 1024;
/// Default run timeout in seconds (mirrors `DEFAULT_RUN_TIMEOUT_SECS`).
pub const PROCESS_TIMEOUT_SECS: u64 = 1800;
/// Grace period after SIGTERM before SIGKILL.
pub const KILL_GRACE_SECS: u64 = 2;

/// Which output normalizer interprets stdout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Parser {
    Pi,
    Omp,
    OpenCode,
    Vibe,
    Custom,
}

/// Normalized MCP server definition shared by runtime adapters.
#[derive(Debug, Clone)]
pub struct McpServerSpec {
    pub name: String,
    /// `Some` for stdio servers.
    pub command: Option<String>,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: BTreeMap<String, String>,
    /// `Some` for HTTP servers.
    pub url: Option<String>,
    pub headers: BTreeMap<String, String>,
}

impl McpServerSpec {
    pub fn is_http(&self) -> bool {
        self.url.is_some()
    }
}

/// Whether this bot has at least one enabled outbound webhook destination.
pub fn has_enabled_outbound(bot: &crate::bot::BotConfig) -> bool {
    bot.webhooks.outbound.iter().any(|h| h.enabled)
}

/// Build the MCP server specs visible to a run per plan §4:
/// - Forseti attachment server (`forseti` key) is always visible when attached.
/// - Outbound `vali` server is visible only for Edit/FullAccess with an enabled destination.
/// - Generic MCP servers are allowed only for Edit/FullAccess.
pub fn collect_mcp_servers(
    bot: &crate::bot::BotConfig,
    request: &crate::runtime::RunRequest,
) -> Vec<McpServerSpec> {
    use crate::bot::{McpServer, PermissionMode};
    let mut servers = Vec::new();

    if let Some(att) = &request.forseti {
        let (program, args) = att.mcp_command_and_args();
        servers.push(McpServerSpec {
            name: "forseti".to_string(),
            command: Some(program.to_string_lossy().into_owned()),
            args,
            cwd: None,
            env: BTreeMap::new(),
            url: None,
            headers: BTreeMap::new(),
        });
    }

    if bot.runtime.permission != PermissionMode::ReadOnly && has_enabled_outbound(bot) {
        servers.push(McpServerSpec {
            name: "vali".to_string(),
            command: None, // filled by caller with context.mcp_program
            args: Vec::new(),
            cwd: None,
            env: BTreeMap::new(),
            url: None,
            headers: BTreeMap::new(),
        });
    }

    if bot.runtime.permission != PermissionMode::ReadOnly {
        for server in &bot.runtime.mcp_servers {
            match server {
                McpServer::stdio {
                    name,
                    command,
                    args,
                    cwd,
                    env,
                } => servers.push(McpServerSpec {
                    name: name.clone(),
                    command: Some(command.clone()),
                    args: args.clone(),
                    cwd: cwd.clone(),
                    env: env.clone(),
                    url: None,
                    headers: BTreeMap::new(),
                }),
                McpServer::http { name, url, headers } => servers.push(McpServerSpec {
                    name: name.clone(),
                    command: None,
                    args: Vec::new(),
                    cwd: None,
                    env: BTreeMap::new(),
                    url: Some(url.clone()),
                    headers: headers.clone(),
                }),
            }
        }
    }
    servers
}

/// Fill the `vali` outbound server command using the context's `mcp_program`.
pub fn with_vali_outbound_command(
    mut servers: Vec<McpServerSpec>,
    bot: &crate::bot::BotConfig,
    run_id: uuid::Uuid,
    mcp_program: &std::path::Path,
) -> Vec<McpServerSpec> {
    for s in servers.iter_mut() {
        if s.name == "vali" && s.command.is_none() && s.url.is_none() {
            s.command = Some(mcp_program.to_string_lossy().into_owned());
            s.args = vec![
                "webhook-mcp".to_string(),
                "--bot-id".to_string(),
                bot.id.to_string(),
                "--run-id".to_string(),
                run_id.to_string(),
            ];
        }
    }
    servers
}

/// Find an executable by name on `PATH` (or as a path when it contains a separator).
pub fn find_executable(program: &str) -> Option<PathBuf> {
    let p = std::path::Path::new(program);
    if program.contains('/') {
        if p.is_file() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if std::fs::metadata(p).ok()?.permissions().mode() & 0o111 == 0 {
                    return None;
                }
            }
            return Some(p.to_path_buf());
        }
        return None;
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(program);
        if candidate.is_file() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(meta) = std::fs::metadata(&candidate)
                    && meta.permissions().mode() & 0o111 == 0
                {
                    continue;
                }
            }
            return Some(candidate);
        }
    }
    None
}
/// Specification for one child process invocation.
#[derive(Debug, Clone)]
pub struct ProcessSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: PathBuf,
    pub parser: Parser,
    pub timeout: Duration,
}

impl ProcessSpec {
    /// Build a spec with the given program, arguments, working directory, parser, and timeout.
    pub fn new(program: impl Into<PathBuf>, cwd: impl Into<PathBuf>, parser: Parser) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd: cwd.into(),
            parser,
            timeout: Duration::from_secs(PROCESS_TIMEOUT_SECS),
        }
    }
}

/// Result of running a child to completion, cancellation, or timeout.
#[derive(Debug)]
pub struct ProcessResult {
    pub answer: String,
    pub session_id: Option<String>,
    pub refusal: Option<String>,
    pub exit_code: Option<i32>,
    pub stderr_tail: String,
    pub cancelled: bool,
    pub timed_out: bool,
}

impl ProcessResult {
    /// Map to a `RunOutcome` following plan §3 precedence:
    /// structured refusal -> `Ok` (persisted as NeedsYou even on nonzero exit);
    /// cancel -> `Ok` (RunManager maps cancellation to Cancelled);
    /// timeout -> `Err("run timed out after N seconds")`; nonzero exit -> `Err` with tail.
    pub fn into_outcome(self, timeout_secs: u64) -> anyhow::Result<RunOutcome> {
        if self.cancelled {
            return Ok(RunOutcome {
                answer: self.answer,
                session_id: self.session_id,
                refusal: self.refusal,
                worker_sessions: Default::default(),
            });
        }
        if let Some(reason) = self.refusal {
            return Ok(RunOutcome {
                answer: self.answer,
                session_id: self.session_id,
                refusal: Some(reason),
                worker_sessions: Default::default(),
            });
        }
        if self.timed_out {
            return Err(anyhow::anyhow!(
                "run timed out after {timeout_secs} seconds"
            ));
        }
        if self.exit_code.unwrap_or(0) != 0 {
            let code = self.exit_code.unwrap_or(-1);
            let tail: String = self.stderr_tail.chars().take(4000).collect();
            return Err(anyhow::anyhow!("process exited with code {code}: {tail}"));
        }
        Ok(RunOutcome {
            answer: self.answer,
            session_id: self.session_id,
            refusal: None,
            worker_sessions: Default::default(),
        })
    }
}

/// Incremental LF-only frame splitter with a 1 MiB cap.
///
/// Splits only on `\n`, strips one trailing `\r`. When a frame exceeds
/// `MAX_FRAME_BYTES` it is discarded through its LF and a diagnostic is emitted.
#[derive(Debug, Default)]
pub struct FrameBuffer {
    buf: Vec<u8>,
    overflow: bool,
}

impl FrameBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed raw bytes (possibly split mid-UTF-8 code point); returns complete frames
    /// (lossless UTF-8 or lossy for non-UTF-8 frames) and whether any overflow occurred.
    pub fn feed(&mut self, bytes: &[u8]) -> (Vec<String>, usize) {
        let mut frames = Vec::new();
        let mut overflows = 0;
        for &byte in bytes {
            if byte == b'\n' {
                if self.overflow {
                    overflows += 1;
                    self.overflow = false;
                    self.buf.clear();
                    continue;
                }
                let frame = self.take_frame();
                frames.push(frame);
            } else if !self.overflow {
                self.buf.push(byte);
                if self.buf.len() > MAX_FRAME_BYTES {
                    self.buf.clear();
                    self.overflow = true;
                }
            }
        }
        (frames, overflows)
    }

    /// Flush any trailing partial frame (used on EOF).
    pub fn finish(&mut self) -> (Vec<String>, usize) {
        let mut overflows = 0;
        if self.overflow {
            overflows = 1;
            self.overflow = false;
            self.buf.clear();
        }
        let mut frames = Vec::new();
        if !self.buf.is_empty() {
            frames.push(self.take_frame());
        }
        (frames, overflows)
    }

    fn take_frame(&mut self) -> String {
        let mut raw = std::mem::take(&mut self.buf);
        if raw.last() == Some(&b'\r') {
            raw.pop();
        }
        String::from_utf8_lossy(&raw).into_owned()
    }
}

/// Accumulates normalizer state across a run.
pub trait Normalizer: Send {
    fn line(&mut self, line: &str, emit: &mut dyn FnMut(RuntimeEventKind));
    fn finish(&mut self, emit: &mut dyn FnMut(RuntimeEventKind));
    fn session_id(&self) -> Option<String>;
    fn answer(&self) -> String;
    fn refusal(&self) -> Option<String>;
}

/// Build the normalizer matching `Parser`.
pub fn build_normalizer(parser: Parser) -> Box<dyn Normalizer> {
    match parser {
        Parser::Pi => Box::new(crate::runtime::pi::PiNormalizer::default()),
        Parser::Omp => Box::new(crate::runtime::pi::PiNormalizer::omp()),
        Parser::OpenCode => Box::new(crate::runtime::opencode::OpenCodeNormalizer::default()),
        Parser::Vibe => Box::new(crate::runtime::vibe::VibeNormalizer::default()),
        Parser::Custom => Box::new(crate::runtime::custom::CustomNormalizer::new()),
    }
}

/// Kill an entire process group: SIGTERM, wait up to 2s, then SIGKILL and reap.
pub async fn kill_process_group(child: &mut Child) {
    let pid = child.id().unwrap_or(0);
    #[cfg(unix)]
    {
        if pid > 0 {
            unsafe {
                libc::killpg(pid as i32, libc::SIGTERM);
            }
        }
    }
    let grace = tokio::time::sleep(Duration::from_secs(KILL_GRACE_SECS));
    tokio::select! {
        res = child.wait() => {
            let _ = res;
        }
        _ = grace => {
            #[cfg(unix)]
            {
                if pid > 0 {
                    unsafe {
                        libc::killpg(pid as i32, libc::SIGKILL);
                    }
                }
            }
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
    }
}

/// Run a `ProcessSpec` to completion with streaming events, cancellation, and timeout.
///
/// `system_prompt` is written to `<run_dir>/system.md` (0600) before spawn by callers
/// via [`write_system_file`]; this helper also guarantees it exists.
pub async fn run_process(
    spec: &ProcessSpec,
    run_dir: &Path,
    system_prompt: &str,
    stdin_prompt: Option<&str>,
    events: mpsc::Sender<RuntimeEvent>,
    mut cancel: watch::Receiver<bool>,
) -> anyhow::Result<ProcessResult> {
    write_system_file(run_dir, system_prompt)?;

    let stderr_path = run_dir.join("stderr.log");
    atomic::write_atomic(&stderr_path, b"")?;

    let mut command = Command::new(&spec.program);
    command
        .args(&spec.args)
        .current_dir(&spec.cwd)
        .envs(spec.env.iter())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Detach from the parent process group so headless runs never touch the TTY.
    command.env("VALI_HEADLESS", "1");
    #[cfg(unix)]
    command.process_group(0);

    let spawn_result = command.spawn();
    let mut child = match spawn_result {
        Ok(child) => child,
        Err(err) => {
            return Err(anyhow::anyhow!(
                "failed to spawn '{}': {err}",
                spec.program.display()
            ));
        }
    };

    // Close stdin immediately for pi/OMP/OpenCode/Vibe (and Custom with {prompt}).
    if let Some(mut stdin) = child.stdin.take() {
        if let Some(prompt) = stdin_prompt {
            let bytes = prompt.as_bytes().to_vec();
            tokio::spawn(async move {
                let _ = stdin.write_all(&bytes).await;
                let _ = stdin.shutdown().await;
            });
        } else {
            drop(stdin);
        }
    }

    let stdout = child.stdout.take().expect("stdout piped");
    let stderr = child.stderr.take().expect("stderr piped");

    let state = Arc::new(Mutex::new(NormalizerState {
        normalizer: build_normalizer(spec.parser),
        seq: 0,
        last_error: None,
    }));
    let stderr_tail = Arc::new(Mutex::new(Vec::<u8>::new()));

    // Stderr reader: keep last 64 KiB in memory and at most 1 MiB on disk.
    let stderr_tail_reader = Arc::clone(&stderr_tail);
    let stderr_path_clone = stderr_path.clone();
    let stderr_task = tokio::spawn(async move {
        let mut reader = BufReader::new(stderr);
        let mut written = 0usize;
        let mut chunk = [0u8; 8192];
        loop {
            match tokio::io::AsyncReadExt::read(&mut reader, &mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if written < STDERR_LOG_CAP {
                        let remaining = STDERR_LOG_CAP - written;
                        let slice = &chunk[..n.min(remaining)];
                        if let Ok(mut f) = std::fs::OpenOptions::new()
                            .append(true)
                            .open(&stderr_path_clone)
                        {
                            let _ = f.write_all(slice);
                            let _ = f.flush();
                        }
                        written += slice.len();
                    }
                    let mut tail = stderr_tail_reader.lock().unwrap();
                    tail.extend_from_slice(&chunk[..n]);
                    if tail.len() > STDERR_MEMORY_CAP {
                        let drop = tail.len() - STDERR_MEMORY_CAP;
                        tail.drain(..drop);
                    }
                }
            }
        }
    });

    let spec_parser = spec.parser;
    let (line_tx, mut line_rx) = mpsc::unbounded_channel::<(String, usize)>();

    let state_ev = Arc::clone(&state);
    let events_ev = events.clone();
    let events_task = tokio::spawn(async move {
        while let Some((line, overflows)) = line_rx.recv().await {
            for _ in 0..overflows {
                emit_event(
                    &events_ev,
                    &state_ev,
                    RuntimeEventKind::Diagnostic {
                        message: format!(
                            "stdout frame exceeded {MAX_FRAME_BYTES} bytes; discarded"
                        ),
                    },
                )
                .await;
            }
            // Preserve blank lines for Custom raw-text output; structured JSON
            // normalizers ignore blank lines anyway, so keep skipping there.
            if line.is_empty() && !matches!(spec_parser, Parser::Custom) {
                continue;
            }
            let (tx_inner, mut rx_inner) = mpsc::unbounded_channel::<RuntimeEventKind>();
            {
                let mut guard = state_ev.lock().unwrap();
                guard.normalizer.line(&line, &mut |kind| {
                    let _ = tx_inner.send(kind);
                });
            }
            while let Ok(kind) = rx_inner.try_recv() {
                emit_event(&events_ev, &state_ev, kind).await;
            }
        }
    });

    // Stream stdout frames only on LF, never Unicode separators.
    let frames_task = tokio::spawn(async move {
        let mut reader = BufReader::new(stdout);
        let mut fb = FrameBuffer::new();
        let mut buf = [0u8; 16384];
        loop {
            match reader.read(&mut buf).await {
                Ok(0) => {
                    let (frames, overflows) = fb.finish();
                    if overflows > 0 {
                        let _ = line_tx.send((String::new(), overflows));
                    }
                    for f in frames {
                        let _ = line_tx.send((f, 0));
                    }
                    break;
                }
                Ok(n) => {
                    let (frames, overflows) = fb.feed(&buf[..n]);
                    if overflows > 0 {
                        let _ = line_tx.send((String::new(), overflows));
                    }
                    for f in frames {
                        let _ = line_tx.send((f, 0));
                    }
                }
                Err(_) => break,
            }
        }
    });

    // Deadline + cancellation supervision.
    let timeout = spec.timeout;
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);
    let mut cancelled = false;
    let mut timed_out = false;
    let status: Option<std::process::ExitStatus> = loop {
        tokio::select! {
            res = child.wait() => {
                break res.ok();
            }
            _ = cancel.changed() => {
                if *cancel.borrow() {
                    cancelled = true;
                    break None;
                }
            }
            _ = &mut deadline => {
                timed_out = true;
                break None;
            }
        }
    };

    if cancelled || timed_out {
        kill_process_group(&mut child).await;
    } else {
        // Child exited; ensure pipes drain and normalizers finish.
        let _ = child.wait().await;
    }

    let _ = frames_task.await;
    let _ = events_task.await;
    let _ = stderr_task.await;

    // Flush normalizer tail and emit completion diagnostics.
    {
        let st = Arc::clone(&state);
        let (tx_inner, mut rx_inner) = mpsc::unbounded_channel::<RuntimeEventKind>();
        {
            let mut guard = st.lock().unwrap();
            guard.normalizer.finish(&mut |kind| {
                let _ = tx_inner.send(kind);
            });
        }
        while let Ok(kind) = rx_inner.try_recv() {
            emit_event(&events, &state, kind).await;
        }
    }

    let (answer, session_id, refusal) = {
        let guard = state.lock().unwrap();
        (
            guard.normalizer.answer(),
            guard.normalizer.session_id(),
            guard.normalizer.refusal(),
        )
    };
    let answer = cap_answer(answer);
    let mut tail = String::from_utf8_lossy(&stderr_tail.lock().unwrap()).into_owned();
    if tail.trim().is_empty()
        && let Some(last_err) = state.lock().unwrap().last_error.clone()
    {
        tail = last_err;
    }

    Ok(ProcessResult {
        answer,
        session_id,
        refusal,
        exit_code: status.and_then(|s| s.code()),
        stderr_tail: tail,
        cancelled,
        timed_out,
    })
}

/// Write `<run_dir>/system.md` with mode 0600.
pub fn write_system_file(run_dir: &Path, text: &str) -> std::io::Result<()> {
    atomic::create_private_dir(run_dir)?;
    atomic::write_atomic(&run_dir.join("system.md"), text.as_bytes())
}

/// Cap final answers at 1 MiB on a char boundary.
pub fn cap_answer(mut text: String) -> String {
    if text.len() > MAX_ANSWER_BYTES {
        let mut end = MAX_ANSWER_BYTES;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

struct NormalizerState {
    normalizer: Box<dyn Normalizer>,
    seq: u64,
    last_error: Option<String>,
}

async fn emit_event(
    events: &mpsc::Sender<RuntimeEvent>,
    state: &Arc<Mutex<NormalizerState>>,
    kind: RuntimeEventKind,
) {
    let seq = {
        let mut guard = state.lock().unwrap();
        if let RuntimeEventKind::Error { message } = &kind {
            guard.last_error = Some(message.clone());
        }
        guard.seq += 1;
        guard.seq
    };
    let _ = events.send(RuntimeEvent::now(seq, kind)).await;
}
