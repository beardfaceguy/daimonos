//! Shared subprocess lifecycle, environment, and bounded-output primitives.
//!
//! The caller retains response parsing and long-lived job ownership. This
//! module owns the dangerous mechanics: process groups, cancellation cleanup,
//! environment isolation, private artifacts, and streaming-time memory bounds.

use crate::config::ProcessConfig;
use std::collections::{HashMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

pub type ProgressCallback<'a> = dyn Fn(String) + Send + Sync + 'a;

// Share the actual absolute deadline and byte counter across Git discovery and blob reads.
tokio::task_local! { static OPERATION_BUDGET: Option<Arc<crate::tool_budget::ToolBudget>>; }

pub async fn with_tool_budget<F: std::future::Future>(
    budget: Option<Arc<crate::tool_budget::ToolBudget>>,
    fut: F,
) -> F::Output {
    OPERATION_BUDGET.scope(budget, fut).await
}
pub fn current_tool_budget() -> Option<Arc<crate::tool_budget::ToolBudget>> {
    OPERATION_BUDGET.try_with(Clone::clone).ok().flatten()
}

/// Captured process output. Each stream is bounded while it is read.
pub struct ManagedOutput {
    pub status: ExitStatus,
    pub stdout: String,
    pub stderr: String,
    pub stdout_truncated: bool,
    /// Raw stdout digest. Only requested for pinned blob evidence.
    pub stdout_sha256: Option<String>,
    pub stdout_bytes: u64,
    pub stderr_truncated: bool,
    pub timed_out: bool,
    /// A descendant was still running when this call settled, and the owned
    /// process group was SIGKILLed with it (#1612). Callers report this; without
    /// it a backgrounded job's destruction is invisible in a successful result.
    pub retired_descendants: bool,
}

/// Is any process in `group` executing code, ignoring zombies?
///
/// A zombie has exited and runs nothing, but remains in its group and answers a
/// signal probe, so counting one as a survivor would report finished work as
/// destroyed work (#1612). `/proc/<pid>/stat` holds the state letter after the
/// last `") "`, which is the only safe split: a process name may itself contain
/// spaces and parentheses.
#[cfg(target_os = "linux")]
fn linux_group_has_running_member(group: i32) -> bool {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return true;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_str().and_then(|s| s.parse::<i32>().ok()).is_none() {
            continue;
        }
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        if let Some((pgrp, state)) = stat_group_and_state(&stat) {
            if pgrp == group && state != 'Z' {
                return true;
            }
        }
    }
    false
}

/// The process group and state letter from a `/proc/<pid>/stat` line.
///
/// Split on the LAST `") "`, never on whitespace or the first parenthesis: the
/// second field is the executable name, it is wrapped in parentheses, and it may
/// itself contain spaces and parentheses. A process named `foo) bar` would move
/// every later field by one and silently yield another process's group, which is
/// a wrong answer rather than no answer.
#[cfg(target_os = "linux")]
fn stat_group_and_state(stat: &str) -> Option<(i32, char)> {
    let (_, rest) = stat.rsplit_once(") ")?;
    let mut fields = rest.split_whitespace();
    let state = fields.next()?.chars().next()?;
    // After the state come ppid then pgrp.
    let _ppid = fields.next()?;
    let pgrp = fields.next()?.parse().ok()?;
    Some((pgrp, state))
}

/// Process groups of every live `ManagedChild`. Shutdown paths that cannot
/// drop the owning futures (a signal handler, or an in-flight call holding
/// the session lock) retire children through this. Entries leave when the
/// group settles or its owner drops, so size tracks live children.
#[cfg(unix)]
static LIVE_GROUPS: std::sync::Mutex<Vec<i32>> = std::sync::Mutex::new(Vec::new());

#[cfg(unix)]
fn live_groups() -> std::sync::MutexGuard<'static, Vec<i32>> {
    LIVE_GROUPS.lock().unwrap_or_else(|p| p.into_inner())
}

#[cfg(unix)]
fn live_groups_snapshot() -> Vec<i32> {
    live_groups().clone()
}

/// TERM, then after `grace` KILL, every live child process group. For process
/// shutdown when the client is gone; owners observe the exit and settle.
pub async fn terminate_all(grace: Duration) {
    #[cfg(unix)]
    terminate_groups(&live_groups_snapshot(), grace).await;
    #[cfg(not(unix))]
    let _ = grace;
}

#[cfg(unix)]
async fn terminate_groups(groups: &[i32], grace: Duration) {
    if groups.is_empty() {
        return;
    }
    let signal = |sig: i32| {
        for group in groups {
            // SAFETY: negative pid addresses a group created by `spawn`.
            unsafe { libc::kill(-group, sig) };
        }
    };
    signal(term_signal());
    let deadline = tokio::time::Instant::now() + grace;
    while tokio::time::Instant::now() < deadline {
        if !live_groups().iter().any(|group| groups.contains(group)) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    // Leaders that exited on TERM may leave descendants behind; KILL is a
    // no-op (ESRCH) for groups that are already empty.
    signal(kill_signal());
}

/// The exit status of the child `pid`, without reaping it. `None` while it runs.
#[cfg(unix)]
fn peek_exit(pid: i32) -> io::Result<Option<ExitStatus>> {
    use std::os::unix::process::ExitStatusExt;
    let id = libc::id_t::try_from(pid).map_err(io::Error::other)?;
    // SAFETY: all-zero bytes are a valid `siginfo_t`, a plain C struct.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let options = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
    // SAFETY: `info` is live and writable for the duration of the call.
    if unsafe { libc::waitid(libc::P_PID, id, &mut info, options) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `waitid` succeeded, so `info` holds either child-exit data or,
    // for a child that still runs, the zeros from above.
    let (ended_pid, status) = unsafe { (info.si_pid(), info.si_status()) };
    if ended_pid == 0 {
        return Ok(None);
    }
    // Rebuild the wait status that `ExitStatus` wraps: an exit code in the
    // second byte, or a signal number with 0x80 added for a core dump.
    let raw = match info.si_code {
        libc::CLD_EXITED => (status & 0xff) << 8,
        libc::CLD_KILLED => status,
        libc::CLD_DUMPED => status | 0x80,
        code => return Err(io::Error::other(format!("unexpected si_code {code}"))),
    };
    Ok(Some(ExitStatus::from_raw(raw)))
}

/// A spawned child whose Unix process group remains owned until settlement.
pub struct ManagedChild {
    child: Child,
    #[cfg(unix)]
    process_group: Option<i32>,
    /// A descendant was still running when the group was retired (#1612).
    /// Recorded at settlement because the SIGKILL that follows erases the
    /// evidence: afterwards there is nothing left to observe.
    retired_descendants: bool,
}

impl ManagedChild {
    /// Spawn a child in a fresh process group and arm emergency drop cleanup.
    pub fn spawn(command: &mut Command) -> io::Result<Self> {
        command.kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        let child = command.spawn()?;
        #[cfg(unix)]
        let process_group = child.id().and_then(|pid| i32::try_from(pid).ok());
        #[cfg(unix)]
        if let Some(group) = process_group {
            live_groups().push(group);
        }
        Ok(Self {
            child,
            #[cfg(unix)]
            process_group,
            retired_descendants: false,
        })
    }

    pub fn stdout_mut(&mut self) -> &mut Option<tokio::process::ChildStdout> {
        &mut self.child.stdout
    }

    pub fn stderr_mut(&mut self) -> &mut Option<tokio::process::ChildStderr> {
        &mut self.child.stderr
    }

    pub fn stdin_mut(&mut self) -> &mut Option<tokio::process::ChildStdin> {
        &mut self.child.stdin
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        let status = self.child.try_wait()?;
        if status.is_some() {
            self.settle_group();
        }
        Ok(status)
    }

    /// Read the exit status and change nothing (vikunja #1752).
    ///
    /// [`Self::try_wait`] is wrong for a caller that only looks: it settles an
    /// ended child, which kills the descendants still in its group. Tokio's own
    /// `try_wait` is wrong too. It reaps the child, which frees the process id,
    /// while `process_group` keeps the number until settlement signals it. By
    /// then the number can belong to an unrelated group. `WNOWAIT` leaves the
    /// ended child in place, so the number stays reserved.
    pub fn peek_status(&mut self) -> io::Result<Option<ExitStatus>> {
        #[cfg(unix)]
        if let Some(pid) = self.process_group {
            return peek_exit(pid);
        }
        // Already settled: the child is reaped, and tokio kept its status.
        self.child.try_wait()
    }

    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        let status = self.child.wait().await?;
        self.settle_group();
        Ok(status)
    }

    /// TERM the owned group, allow a grace period, then KILL and reap.
    pub async fn terminate(&mut self, grace: Duration) -> io::Result<ExitStatus> {
        if let Some(status) = self.try_wait()? {
            return Ok(status);
        }
        self.signal_group(term_signal())?;
        match tokio::time::timeout(grace, self.child.wait()).await {
            Ok(status) => {
                let status = status?;
                // The leader may exit before descendants. Remove anything still
                // in the owned group before releasing its identity.
                let _ = self.signal_group(kill_signal());
                self.settle_group();
                Ok(status)
            }
            Err(_) => {
                self.signal_group(kill_signal())?;
                let status = self.child.wait().await?;
                self.settle_group();
                Ok(status)
            }
        }
    }

    /// Whether this call left a running descendant that settlement destroyed
    /// (#1612). Callers surface it; the policy of owning the group is unchanged.
    pub fn retired_descendants(&self) -> bool {
        self.retired_descendants
    }

    /// Does the owned group still hold a process that is *executing*?
    ///
    /// Two steps on purpose. `kill(-group, 0)` delivers nothing and only
    /// error-checks, so it is one cheap syscall and answers "empty" for the
    /// overwhelming majority of calls, which leave no descendant at all. But a
    /// zombie still answers it while no longer running any code, so a bare
    /// signal probe would report a background job that *completed* as one this
    /// call destroyed -- precisely the false confidence #1612 is about. Only
    /// when something answers do we pay for /proc to tell the two apart.
    #[cfg(unix)]
    fn group_has_running_member(&self, group: i32) -> bool {
        // SAFETY: signal 0 performs error checking only and delivers no signal;
        // the negative pid addresses the group created at spawn.
        if unsafe { libc::kill(-group, 0) } != 0 {
            return false;
        }
        #[cfg(target_os = "linux")]
        {
            linux_group_has_running_member(group)
        }
        // Elsewhere, decline to answer rather than guess. A signal probe cannot
        // tell a runner from a zombie, so returning `true` here would attach "a
        // background process was killed" to any ordinary `cmd & wait` that left
        // a transient zombie in the group -- a confident claim derived from an
        // undeterminable check, which is the failure mode
        // `.cursor/rules/fail-closed-fallbacks.mdc` exists to forbid, merely
        // inverted. Reporting nothing is the behaviour these platforms already
        // had; accusing a successful call would be new and wrong.
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    #[cfg(unix)]
    fn signal_group(&self, signal: i32) -> io::Result<()> {
        let Some(group) = self.process_group else {
            return Ok(());
        };
        // SAFETY: negative pid addresses the process group created at spawn.
        let rc = unsafe { libc::kill(-group, signal) };
        if rc == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            Ok(())
        } else {
            Err(error)
        }
    }

    #[cfg(not(unix))]
    fn signal_group(&mut self, _signal: i32) -> io::Result<()> {
        self.child.start_kill()
    }

    /// Retire the group on a settle path, first recording what it destroyed.
    ///
    /// Separate from [`Self::finish_group`] on purpose. `Drop` also retires the
    /// group, but nothing can read a flag off a struct being destroyed, and the
    /// probe is blocking filesystem IO: running it there would spend a /proc
    /// walk per child on exactly the latency-sensitive paths -- cancellation,
    /// client disconnect, and the #1544 shutdown sweep -- to compute a value no
    /// caller can observe. Only the settle paths, whose status reaches a
    /// `ManagedOutput`, probe (#1612).
    fn settle_group(&mut self) {
        #[cfg(unix)]
        {
            // Probe before the kill: every settle path reaps the leader first,
            // so a running group member here is a descendant that the SIGKILL
            // in `finish_group` is about to destroy.
            if let Some(group) = self.process_group {
                if self.group_has_running_member(group) {
                    self.retired_descendants = true;
                }
            }
        }
        self.finish_group();
    }

    fn finish_group(&mut self) {
        #[cfg(unix)]
        {
            if let Some(group) = self.process_group {
                let _ = self.signal_group(kill_signal());
                live_groups().retain(|live| *live != group);
                self.process_group = None;
            }
        }
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        // Async cleanup must happen through `terminate`/`wait`. This emergency
        // path prevents a cancelled future from abandoning its process group.
        self.finish_group();
    }
}

/// The command and arguments that started a job, kept to identify it later.
///
/// They stay separate, as `background start` got them. One joined string would
/// need quoting to show where each argument ends.
#[derive(Debug, PartialEq, Eq)]
pub struct Invocation {
    pub command: String,
    pub args: Vec<String>,
    /// The original was longer than the configured limit.
    pub truncated: bool,
}

impl Invocation {
    /// Keep at most `max_chars` characters. Each argument costs one more than
    /// its length, so a long list of empty arguments is bounded too.
    pub fn bounded(command: &str, args: &[String], max_chars: usize) -> Self {
        let mut kept = Self {
            command: command.chars().take(max_chars).collect(),
            args: Vec::new(),
            truncated: false,
        };
        kept.truncated = kept.command.len() < command.len();
        let mut left = max_chars - kept.command.chars().count();
        for arg in args {
            if left == 0 {
                kept.truncated = true;
                break;
            }
            left -= 1;
            let text: String = arg.chars().take(left).collect();
            left -= text.chars().count();
            kept.truncated |= text.len() < arg.len();
            kept.args.push(text);
        }
        kept
    }
}

/// Long-lived background child plus its bounded output-drain tasks.
pub struct ManagedBackground {
    pub child: ManagedChild,
    pub invocation: Invocation,
    /// Artifact file the output was drained to. `None` under no-spill
    /// (ADR-021, FR-11), where output is held in [`ManagedBackground::buffer`]
    /// and no file is written or advertised.
    pub output_path: Option<PathBuf>,
    /// No-spill in-memory capture (ADR-021, FR-11); `None` in the default
    /// (artifact-file) mode. Bounded by `artifact_max_bytes` like the file.
    buffer: Option<Arc<Mutex<Vec<u8>>>>,
    drains: Vec<tokio::task::JoinHandle<io::Result<()>>>,
}

impl ManagedBackground {
    pub fn spawn(
        command: &mut Command,
        cfg: &ProcessConfig,
        label: &str,
        save_full_output: bool,
        invocation: Invocation,
    ) -> io::Result<Self> {
        // No-spill (ADR-021, FR-11): when the caller opted out of saved copies,
        // capture the child's output in a bounded in-memory buffer instead of a
        // private artifact file, so nothing is written to a state location and
        // no artifact path can be advertised. Default (spill) behavior is
        // unchanged when `save_full_output` is true.
        let (output_path, file) = if save_full_output {
            let (path, file) = create_artifact(cfg, label)?;
            (Some(path), Some(file))
        } else {
            (None, None)
        };
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = match ManagedChild::spawn(command) {
            Ok(child) => child,
            Err(error) => {
                if let Some(path) = &output_path {
                    remove_artifact(path);
                }
                return Err(error);
            }
        };
        let stdout = child
            .stdout_mut()
            .take()
            .ok_or_else(|| io::Error::other("spawned process has no stdout pipe"))?;
        let stderr = child
            .stderr_mut()
            .take()
            .ok_or_else(|| io::Error::other("spawned process has no stderr pipe"))?;
        let written = Arc::new(AtomicU64::new(0));
        let max = cfg.artifact_max_bytes;
        let (buffer, drains) = match file {
            Some(file) => {
                let file = Arc::new(Mutex::new(tokio::fs::File::from_std(file)));
                let stdout_drain = tokio::spawn(drain_to_artifact(
                    stdout,
                    Arc::clone(&file),
                    Arc::clone(&written),
                    max,
                ));
                let stderr_drain = tokio::spawn(drain_to_artifact(stderr, file, written, max));
                (None, vec![stdout_drain, stderr_drain])
            }
            None => {
                let buffer = Arc::new(Mutex::new(Vec::<u8>::new()));
                let stdout_drain = tokio::spawn(drain_to_memory(
                    stdout,
                    Arc::clone(&buffer),
                    Arc::clone(&written),
                    max,
                ));
                let stderr_drain =
                    tokio::spawn(drain_to_memory(stderr, Arc::clone(&buffer), written, max));
                (Some(buffer), vec![stdout_drain, stderr_drain])
            }
        };
        Ok(Self {
            child,
            invocation,
            output_path,
            buffer,
            drains,
        })
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    pub async fn terminate(mut self, grace: Duration) -> io::Result<ExitStatus> {
        let status = self.child.terminate(grace).await?;
        self.join_drains().await?;
        Ok(status)
    }

    async fn join_drains(&mut self) -> io::Result<()> {
        for drain in self.drains.drain(..) {
            match drain.await {
                Ok(result) => result?,
                Err(error) => return Err(io::Error::other(format!("output drain: {error}"))),
            }
        }
        Ok(())
    }

    pub async fn settle_output(&mut self) -> io::Result<()> {
        self.join_drains().await
    }

    pub fn cleanup_artifact(&self) {
        if let Some(path) = &self.output_path {
            remove_artifact(path);
        }
    }

    /// Last `line_count` lines of captured output, bounded to `max_read_bytes`.
    /// Reads the in-memory buffer under no-spill (ADR-021, FR-11) or the
    /// artifact file otherwise, so `poll` is identical to the caller either way.
    pub async fn read_tail(&self, line_count: usize, max_read_bytes: usize) -> io::Result<String> {
        if let Some(buffer) = &self.buffer {
            let bytes = buffer.lock().await;
            let start = bytes.len().saturating_sub(max_read_bytes);
            let text = String::from_utf8_lossy(&bytes[start..]);
            let lines: Vec<&str> = text.lines().collect();
            let from = lines.len().saturating_sub(line_count);
            Ok(lines[from..].join("\n"))
        } else if let Some(path) = &self.output_path {
            tail_lines(path, line_count, max_read_bytes).await
        } else {
            Ok(String::new())
        }
    }
}

impl Drop for ManagedBackground {
    fn drop(&mut self) {
        for drain in &self.drains {
            drain.abort();
        }
        if let Some(path) = &self.output_path {
            remove_artifact(path);
        }
    }
}

async fn drain_to_artifact<R: AsyncRead + Unpin>(
    mut reader: R,
    file: Arc<Mutex<tokio::fs::File>>,
    written: Arc<AtomicU64>,
    max: u64,
) -> io::Result<()> {
    let mut chunk = vec![0; 8192];
    loop {
        let read = reader.read(&mut chunk).await?;
        if read == 0 {
            return Ok(());
        }
        let start = written.fetch_add(read as u64, Ordering::Relaxed);
        if start >= max {
            continue;
        }
        let retained = usize::try_from((max - start).min(read as u64)).unwrap_or(read);
        let mut file = file.lock().await;
        file.write_all(&chunk[..retained]).await?;
        file.flush().await?;
    }
}

/// No-spill (ADR-021, FR-11) analogue of [`drain_to_artifact`]: keep a bounded
/// prefix of the child's output in memory so `poll` can show it without ever
/// writing a file. Overflow past `max` is still drained (and dropped) so a
/// noisy child cannot deadlock on a full pipe, exactly as for the file path.
async fn drain_to_memory<R: AsyncRead + Unpin>(
    mut reader: R,
    buffer: Arc<Mutex<Vec<u8>>>,
    written: Arc<AtomicU64>,
    max: u64,
) -> io::Result<()> {
    let mut chunk = vec![0; 8192];
    loop {
        let read = reader.read(&mut chunk).await?;
        if read == 0 {
            return Ok(());
        }
        let start = written.fetch_add(read as u64, Ordering::Relaxed);
        if start >= max {
            continue;
        }
        let retained = usize::try_from((max - start).min(read as u64)).unwrap_or(read);
        let mut buffer = buffer.lock().await;
        buffer.extend_from_slice(&chunk[..retained]);
    }
}

/// Read only a bounded suffix of a background artifact and return its last
/// `line_count` lines.
pub async fn tail_lines(
    path: &Path,
    line_count: usize,
    max_read_bytes: usize,
) -> io::Result<String> {
    let mut file = tokio::fs::File::open(path).await?;
    let len = file.metadata().await?.len();
    let read_len = len.min(max_read_bytes as u64);
    if read_len < len {
        file.seek(std::io::SeekFrom::End(-(read_len as i64)))
            .await?;
    }
    let mut bytes = Vec::with_capacity(read_len as usize);
    file.read_to_end(&mut bytes).await?;
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(line_count);
    Ok(lines[start..].join("\n"))
}

#[cfg(unix)]
const fn term_signal() -> i32 {
    libc::SIGTERM
}

#[cfg(not(unix))]
const fn term_signal() -> i32 {
    0
}

#[cfg(unix)]
const fn kill_signal() -> i32 {
    libc::SIGKILL
}

#[cfg(not(unix))]
const fn kill_signal() -> i32 {
    0
}

/// Clear ambient state, inherit only reviewed parent variables, then overlay
/// session/tool/per-call values.
pub fn apply_environment(
    command: &mut Command,
    cfg: &ProcessConfig,
    overlays: &HashMap<String, String>,
) {
    command.env_clear();
    for (name, value) in std::env::vars() {
        if cfg.inherit_env.iter().any(|allowed| allowed == &name)
            || cfg
                .inherit_env_prefixes
                .iter()
                .any(|prefix| name.starts_with(prefix))
        {
            command.env(&name, value);
        }
    }
    for (name, value) in overlays {
        command.env(name, value);
    }
}

/// Convenience entry point for CLI plugins that only need argv/cwd/env/stdin.
pub async fn run(
    program: &str,
    args: &[String],
    cwd: &Path,
    overlays: &HashMap<String, String>,
    cfg: &ProcessConfig,
    stdin_data: Option<&[u8]>,
) -> io::Result<ManagedOutput> {
    run_inner(program, args, cwd, overlays, cfg, stdin_data, false).await
}

/// Capture with the same process-group and environment policy as `run`, but
/// also hash every raw stdout chunk before any lossy text decoding (ADR-031).
pub async fn run_with_stdout_digest(
    program: &str,
    args: &[String],
    cwd: &Path,
    overlays: &HashMap<String, String>,
    cfg: &ProcessConfig,
) -> io::Result<ManagedOutput> {
    run_inner(program, args, cwd, overlays, cfg, None, true).await
}

async fn run_inner(
    program: &str,
    args: &[String],
    cwd: &Path,
    overlays: &HashMap<String, String>,
    cfg: &ProcessConfig,
    stdin_data: Option<&[u8]>,
    digest_stdout: bool,
) -> io::Result<ManagedOutput> {
    let mut command = Command::new(program);
    command.args(args).current_dir(cwd);
    apply_environment(&mut command, cfg, overlays);
    // FR-19 (WP18, ADR-031): a cooperative tool-budget deadline in scope caps
    // this subprocess and reaps its process group at the deadline. `None`
    // preserves the legacy process-default behavior exactly.
    let (output, budget_fired) = capture_inner(
        &mut command,
        cfg,
        None,
        stdin_data,
        current_tool_budget().and_then(|b| b.remaining()),
        digest_stdout,
    )
    .await?;
    if output.timed_out {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            if budget_fired {
                format!("{program} stopped at the tool budget deadline")
            } else {
                format!(
                    "{program} timed out after {} seconds",
                    cfg.default_timeout_secs
                )
            },
        ));
    }
    Ok(output)
}

/// Spawn and capture a foreground process without buffering unbounded streams.
pub async fn capture(
    command: &mut Command,
    cfg: &ProcessConfig,
    progress: Option<&ProgressCallback<'_>>,
    stdin_data: Option<&[u8]>,
) -> io::Result<ManagedOutput> {
    capture_inner(command, cfg, progress, stdin_data, None, false)
        .await
        .map(|(output, _)| output)
}

/// Like [`capture`], but also stops the child at `budget_deadline` when set,
/// using the same TERM->grace->KILL process-group reap — never a bare timeout
/// wrapper that leaves work running underneath (FR-19, WP18, ADR-031). Returns
/// the output plus `true` when the stop was the cooperative tool budget's
/// deadline rather than the process default timeout. Context: src/tool_budget.rs.
pub async fn capture_budgeted(
    command: &mut Command,
    cfg: &ProcessConfig,
    progress: Option<&ProgressCallback<'_>>,
    stdin_data: Option<&[u8]>,
    budget_deadline: Option<Duration>,
) -> io::Result<(ManagedOutput, bool)> {
    capture_inner(command, cfg, progress, stdin_data, budget_deadline, false).await
}

async fn capture_inner(
    command: &mut Command,
    cfg: &ProcessConfig,
    progress: Option<&ProgressCallback<'_>>,
    stdin_data: Option<&[u8]>,
    budget_deadline: Option<Duration>,
    digest_stdout: bool,
) -> io::Result<(ManagedOutput, bool)> {
    command
        .stdin(if stdin_data.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = ManagedChild::spawn(command)?;
    let stdout = child
        .stdout_mut()
        .take()
        .ok_or_else(|| io::Error::other("spawned process has no stdout pipe"))?;
    let stderr = child
        .stderr_mut()
        .take()
        .ok_or_else(|| io::Error::other("spawned process has no stderr pipe"))?;
    let stdin = child.stdin_mut().take();
    let proc_timeout =
        (cfg.default_timeout_secs > 0).then(|| Duration::from_secs(cfg.default_timeout_secs));
    // FR-19 (WP18, ADR-031): the cooperative tool budget caps this wait at its
    // remaining deadline and never extends the process default. The effective
    // stop is the sooner of the two; `budget_is_tighter` records that the
    // budget deadline was (at least as) soon, so the caller returns the typed
    // `tool_timeout` rather than the legacy process-timeout error. Either stop
    // reaps the whole process group through `ManagedChild::terminate`.
    let effective_timeout = match (proc_timeout, budget_deadline) {
        (Some(p), Some(b)) => Some(p.min(b)),
        (Some(p), None) => Some(p),
        (None, b) => b,
    };
    let budget_is_tighter = match (proc_timeout, budget_deadline) {
        (_, None) => false,
        (None, Some(_)) => true,
        (Some(p), Some(b)) => b <= p,
    };
    let grace = Duration::from_millis(cfg.termination_grace_ms);

    let wait = async {
        if let Some(timeout) = effective_timeout {
            match tokio::time::timeout(timeout, child.wait()).await {
                Ok(status) => status.map(|status| (status, false, false)),
                Err(_) => child
                    .terminate(grace)
                    .await
                    .map(|status| (status, true, budget_is_tighter)),
            }
        } else {
            child.wait().await.map(|status| (status, false, false))
        }
    };
    let write_stdin = async {
        if let (Some(mut stdin), Some(data)) = (stdin, stdin_data) {
            stdin.write_all(data).await?;
            stdin.shutdown().await?;
        }
        Ok::<(), io::Error>(())
    };
    let (stdout, stderr, status, stdin) = tokio::join!(
        read_bounded(
            stdout,
            cfg.exec_stream_chunk_bytes,
            cfg.output_memory_bytes,
            progress,
            digest_stdout
        ),
        read_bounded(
            stderr,
            cfg.exec_stream_chunk_bytes,
            cfg.output_memory_bytes,
            progress,
            false
        ),
        wait,
        write_stdin
    );
    let stdout = stdout?;
    let stderr = stderr?;
    let (status, timed_out, budget_fired) = status?;
    stdin?;
    Ok((
        ManagedOutput {
            status,
            stdout: stdout.render(),
            stdout_bytes: stdout.total,
            stderr: stderr.render(),
            stdout_truncated: stdout.truncated(),
            // Never publish the hash of a failed or partially drained command as evidence.
            stdout_sha256: stdout
                .hash
                .filter(|_| !timed_out && status.success())
                .map(|h| format!("{:x}", sha2::Digest::finalize(h))),
            stderr_truncated: stderr.truncated(),
            timed_out,
            retired_descendants: child.retired_descendants(),
        },
        budget_fired,
    ))
}

struct BoundedStream {
    hash: Option<sha2::Sha256>,
    head: Vec<u8>,
    tail: VecDeque<u8>,
    total: u64,
    limit: usize,
}

impl BoundedStream {
    fn new(limit: usize) -> Self {
        Self {
            hash: None,
            head: Vec::with_capacity(limit / 2),
            tail: VecDeque::with_capacity(limit.saturating_sub(limit / 2)),
            total: 0,
            limit,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        self.total = self.total.saturating_add(bytes.len() as u64);
        let head_limit = self.limit / 2;
        let take = head_limit.saturating_sub(self.head.len()).min(bytes.len());
        self.head.extend_from_slice(&bytes[..take]);
        let tail_limit = self.limit.saturating_sub(head_limit);
        for byte in &bytes[take..] {
            if self.tail.len() == tail_limit {
                self.tail.pop_front();
            }
            if tail_limit > 0 {
                self.tail.push_back(*byte);
            }
        }
    }

    fn truncated(&self) -> bool {
        self.total > self.limit as u64
    }

    fn render(&self) -> String {
        if !self.truncated() {
            let mut bytes = self.head.clone();
            bytes.extend(self.tail.iter().copied());
            return String::from_utf8_lossy(&bytes).into_owned();
        }
        let omitted = self
            .total
            .saturating_sub((self.head.len() + self.tail.len()) as u64);
        format!(
            "{}\n\n... [{omitted} bytes truncated while reading] ...\n\n{}",
            String::from_utf8_lossy(&self.head),
            String::from_utf8_lossy(&self.tail.iter().copied().collect::<Vec<_>>())
        )
    }
}

async fn read_bounded<R: AsyncRead + Unpin>(
    mut reader: R,
    chunk_bytes: usize,
    limit: usize,
    progress: Option<&ProgressCallback<'_>>,
    digest: bool,
) -> io::Result<BoundedStream> {
    let mut retained = BoundedStream::new(limit);
    if digest {
        retained.hash = Some(sha2::Digest::new());
    }
    let mut pending_utf8 = Vec::new();
    let mut chunk = vec![0; chunk_bytes];
    loop {
        let read = reader.read(&mut chunk).await?;
        if read == 0 {
            emit_progress(progress, decode_stream_utf8(&mut pending_utf8, true));
            return Ok(retained);
        }
        if let Some(hash) = &mut retained.hash {
            sha2::Digest::update(hash, &chunk[..read]);
        }
        retained.push(&chunk[..read]);
        if progress.is_some() {
            pending_utf8.extend_from_slice(&chunk[..read]);
            emit_progress(progress, decode_stream_utf8(&mut pending_utf8, false));
        }
    }
}

fn emit_progress(progress: Option<&ProgressCallback<'_>>, text: String) {
    if let Some(progress) = progress {
        if !text.is_empty() {
            progress(text);
        }
    }
}

fn decode_stream_utf8(pending: &mut Vec<u8>, eof: bool) -> String {
    let mut rendered = String::new();
    let mut consumed = 0;
    while consumed < pending.len() {
        match std::str::from_utf8(&pending[consumed..]) {
            Ok(text) => {
                rendered.push_str(text);
                consumed = pending.len();
            }
            Err(error) => {
                let valid = error.valid_up_to();
                rendered.push_str(
                    std::str::from_utf8(&pending[consumed..consumed + valid])
                        .expect("valid_up_to always identifies valid UTF-8"),
                );
                consumed += valid;
                match error.error_len() {
                    Some(invalid_bytes) => {
                        rendered.push('\u{FFFD}');
                        consumed += invalid_bytes;
                    }
                    None => break,
                }
            }
        }
    }
    if consumed > 0 {
        pending.drain(..consumed);
    }
    if eof && !pending.is_empty() {
        rendered.push_str(&String::from_utf8_lossy(pending));
        pending.clear();
    }
    rendered
}

/// Resolve and create the private directory used for background output.
pub fn artifact_directory(cfg: &ProcessConfig) -> PathBuf {
    if let Some(configured) = &cfg.artifact_directory {
        if configured == "~" {
            return crate::paths::home_dir().unwrap_or_else(std::env::temp_dir);
        }
        if let Some(rest) = configured.strip_prefix("~/") {
            if let Some(home) = crate::paths::home_dir() {
                return home.join(rest);
            }
        }
        return PathBuf::from(configured);
    }
    crate::paths::home_dir()
        .map(|home| home.join(".daimonos/process-output"))
        .unwrap_or_else(|| std::env::temp_dir().join("daimonos-process-output"))
}

pub fn create_artifact(cfg: &ProcessConfig, label: &str) -> io::Result<(PathBuf, std::fs::File)> {
    let directory = artifact_directory(cfg);
    if let Ok(metadata) = std::fs::symlink_metadata(&directory) {
        if metadata.file_type().is_symlink() {
            return Err(io::Error::other(
                "process artifact directory must not be a symlink",
            ));
        }
        if !metadata.is_dir() {
            return Err(io::Error::other(
                "process artifact path exists and is not a directory",
            ));
        }
    }
    std::fs::create_dir_all(&directory)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))?;
    }
    let safe_label: String = label
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '_' })
        .take(24)
        .collect();
    let path = directory.join(format!("{safe_label}-{}.log", uuid::Uuid::new_v4()));
    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(&path)?;
    Ok((path, file))
}

pub fn remove_artifact(path: &Path) {
    let _ = std::fs::remove_file(path);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use std::sync::{Arc, Mutex};

    #[tokio::test]
    async fn unsuccessful_capture_has_no_digest() {
        let cfg = Config::default().process;
        for (script, deadline) in [
            ("printf partial; exit 3", None),
            ("printf partial; sleep 5", Some(Duration::from_millis(100))),
        ] {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", script]);
            let (out, _) = capture_inner(&mut cmd, &cfg, None, None, deadline, true)
                .await
                .unwrap();
            assert!(out.timed_out || !out.status.success());
            assert!(out.stdout_sha256.is_none());
        }
    }

    #[tokio::test]
    async fn capture_bounds_output_while_reading() {
        let mut cfg = Config::default().process;
        cfg.output_memory_bytes = 64;
        cfg.exec_output_max_chars = 64;
        let mut command = Command::new("sh");
        command.args(["-c", "printf 'head'; yes x | head -c 4096; printf 'tail'"]);
        command.stdin(Stdio::null());
        apply_environment(&mut command, &cfg, &HashMap::new());
        let output = capture(&mut command, &cfg, None, None).await.unwrap();
        assert!(output.stdout_truncated);
        assert!(output.stdout.contains("bytes truncated while reading"));
        assert!(output.stdout.starts_with("head"));
        assert!(output.stdout.ends_with("tail"));
    }

    #[tokio::test]
    async fn progress_preserves_utf8_split_across_reads() {
        let mut cfg = Config::default().process;
        cfg.exec_stream_chunk_bytes = 1;
        let seen = Arc::new(Mutex::new(String::new()));
        let capture_seen = Arc::clone(&seen);
        let progress = move |text: String| capture_seen.lock().unwrap().push_str(&text);
        let mut command = Command::new("printf");
        command.arg("€");
        command.stdin(Stdio::null());
        apply_environment(&mut command, &cfg, &HashMap::new());
        let output = capture(&mut command, &cfg, Some(&progress), None)
            .await
            .unwrap();
        assert_eq!(output.stdout, "€");
        assert_eq!(&*seen.lock().unwrap(), "€");
    }

    #[test]
    fn environment_excludes_unlisted_secrets_and_keeps_overrides() {
        let cfg = Config::default().process;
        // SAFETY: this test is single-threaded with respect to this unique key.
        unsafe { std::env::set_var("DAIMONOS_TEST_SECRET_TOKEN", "hidden") };
        let mut overlays = HashMap::new();
        overlays.insert("EXPLICIT_VALUE".into(), "visible".into());
        let mut command = Command::new("env");
        apply_environment(&mut command, &cfg, &overlays);
        let debug = format!("{command:?}");
        assert!(!debug.contains("DAIMONOS_TEST_SECRET_TOKEN"));
        assert!(debug.contains("EXPLICIT_VALUE"));
        unsafe { std::env::remove_var("DAIMONOS_TEST_SECRET_TOKEN") };
    }

    #[test]
    fn artifacts_are_private_and_exclusive() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::default().process;
        cfg.artifact_directory = Some(dir.path().join("private").display().to_string());
        let (path, _file) = create_artifact(&cfg, "bg").unwrap();
        assert!(path.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(path.parent().unwrap())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        remove_artifact(&path);
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn artifact_directory_rejects_symlinks() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::create_dir(&target).unwrap();
        let link = dir.path().join("link");
        symlink(&target, &link).unwrap();
        let mut cfg = Config::default().process;
        cfg.artifact_directory = Some(link.display().to_string());
        let error = create_artifact(&cfg, "bg").unwrap_err();
        assert!(error.to_string().contains("must not be a symlink"));
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    #[test]
    fn an_invocation_within_the_limit_is_kept_whole() {
        let args = strings(&["-c", "echo 'a  b'", ""]);
        assert_eq!(
            Invocation::bounded("sh", &args, 100),
            Invocation {
                command: "sh".into(),
                args,
                truncated: false
            }
        );
    }

    #[test]
    fn a_long_invocation_is_cut_at_the_limit_and_says_so() {
        let cut = Invocation::bounded("sh", &strings(&["-c", "ééééé", "last"]), 8);
        assert_eq!((cut.command.as_str(), cut.truncated), ("sh", true));
        assert_eq!(cut.args, strings(&["-c", "éé"]));

        let cut = Invocation::bounded("a-long-command", &strings(&["x"]), 6);
        assert_eq!((cut.command.as_str(), cut.truncated), ("a-long", true));
        assert!(cut.args.is_empty());

        let cut = Invocation::bounded("x", &vec![String::new(); 1000], 10);
        assert_eq!((cut.args.len(), cut.truncated), (9, true));
    }

    /// Peek until the child has ended.
    #[cfg(unix)]
    async fn peek_until_ended(child: &mut ManagedChild) -> ExitStatus {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = child.peek_status().unwrap() {
                return status;
            }
            assert!(std::time::Instant::now() < deadline, "child never ended");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// The owned group is signalled by number when the child settles, which can
    /// be long after a peek. If a peek reaped the child, the kernel could give
    /// that number to an unrelated process in between, and settling would kill
    /// it. So the ended child must still hold its number after a peek.
    #[cfg(unix)]
    #[tokio::test]
    async fn peek_status_keeps_the_process_id_of_an_ended_child_reserved() {
        let mut child = ManagedChild::spawn(&mut Command::new("true")).unwrap();
        let pid = child.process_group.unwrap();
        // SAFETY: signal 0 only checks that the process id is in use.
        let in_use = || unsafe { libc::kill(pid, 0) } == 0;

        assert!(peek_until_ended(&mut child).await.success());
        assert!(in_use(), "peek_status reaped the child");

        assert!(child.try_wait().unwrap().unwrap().success());
        assert!(!in_use(), "try_wait must still reap the child");
        // After that the answer comes from the settled child.
        assert!(child.peek_status().unwrap().unwrap().success());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn peek_status_reports_the_same_status_as_try_wait() {
        for script in [
            "exit 0",
            "exit 3",
            "exit 255",
            "kill -KILL $$",
            "kill -ABRT $$",
        ] {
            let mut child = ManagedChild::spawn(Command::new("sh").args(["-c", script])).unwrap();
            let peeked = peek_until_ended(&mut child).await;
            let settled = child.try_wait().unwrap().unwrap();
            assert_eq!(peeked, settled, "{script}");
        }
    }

    #[tokio::test]
    async fn peek_status_of_a_running_child_is_none() {
        let mut child = ManagedChild::spawn(Command::new("sleep").arg("30")).unwrap();
        assert_eq!(child.peek_status().unwrap(), None);
        child.terminate(Duration::from_millis(20)).await.unwrap();
    }

    /// The /proc parse is the fragile half of the #1612 probe, and a zombie
    /// cannot be created deterministically, so it is pinned directly. Fields
    /// after the executable name shift if the name is split wrongly, which
    /// yields another process's group -- a wrong answer, not a missing one.
    #[cfg(target_os = "linux")]
    #[test]
    fn stat_parse_reads_group_and_state_past_an_awkward_name() {
        // pid (name) state ppid pgrp ...
        assert_eq!(
            stat_group_and_state("42 (bash) S 1 7 7 0 -1 4194304"),
            Some((7, 'S'))
        );
        // A zombie is the case the probe exists to exclude.
        assert_eq!(
            stat_group_and_state("43 (sleep) Z 1 7 7 0 -1 0"),
            Some((7, 'Z'))
        );
        // A name containing a space, a parenthesis, and the `") "` separator
        // itself. Splitting on the first `(` or on whitespace mis-reads these.
        assert_eq!(
            stat_group_and_state("44 (odd ) name) R 1 99 99 0 -1 0"),
            Some((99, 'R')),
            "the last `) ` is the only safe split point"
        );
        assert_eq!(stat_group_and_state("garbage with no parens"), None);
    }

    /// #1612: a successful call that leaves a live descendant must say so.
    /// `exec` reports the leader's exit status, and the group SIGKILL that
    /// follows settlement is invisible in it, so an agent that backgrounds a job
    /// is told the work succeeded while it is being destroyed.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_settled_call_reports_the_descendants_it_retired() {
        let mut command = Command::new("sh");
        // Background a long sleep and exit immediately: the leader settles while
        // the descendant is still running, which is the reported shape exactly.
        command.args(["-c", "sleep 30 &"]);
        command.stdin(Stdio::null());
        let mut child = ManagedChild::spawn(&mut command).unwrap();
        let status = child.wait().await.unwrap();
        assert!(status.success(), "the leader itself succeeded");
        assert!(
            child.retired_descendants(),
            "a live descendant was SIGKILLed at settlement and not reported"
        );
    }

    /// The other half: a call that leaves nothing behind must stay silent, or
    /// the warning becomes noise on every exec and gets ignored.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_call_that_leaves_nothing_reports_no_retirement() {
        let mut command = Command::new("sh");
        command.args(["-c", "exit 0"]);
        command.stdin(Stdio::null());
        let mut child = ManagedChild::spawn(&mut command).unwrap();
        child.wait().await.unwrap();
        assert!(
            !child.retired_descendants(),
            "nothing was running, so nothing was retired"
        );
    }

    /// A background job that *finished* before settlement must not be reported
    /// as destroyed. A zombie still answers `kill(-group, 0)` while no longer
    /// executing code, so a bare signal probe would claim this call killed work
    /// that in fact completed -- the same false confidence #1612 is about.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_finished_background_job_is_not_reported_as_retired() {
        let mut command = Command::new("sh");
        command.args(["-c", "true & wait"]);
        command.stdin(Stdio::null());
        let mut child = ManagedChild::spawn(&mut command).unwrap();
        child.wait().await.unwrap();
        assert!(
            !child.retired_descendants(),
            "the background job ran to completion; nothing was destroyed"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn terminate_retires_process_group_descendants() {
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 30 & wait"]);
        command.stdin(Stdio::null());
        let mut child = ManagedChild::spawn(&mut command).unwrap();
        let group = child.process_group.unwrap();
        child.terminate(Duration::from_millis(50)).await.unwrap();
        // A just-killed group member (the backgrounded job, often reparented
        // and sometimes caught mid fork-before-exec) can linger for a few
        // microseconds as a dying or zombie process before the kernel/reaper
        // removes it, and such a member still answers `kill(-group, 0)`. A
        // zombie is not running, so wait a bounded time for every real member
        // to disappear, then assert the group retains no running member.
        let running_members = || {
            let mut survivors = Vec::new();
            for entry in std::fs::read_dir("/proc").unwrap().flatten() {
                let name = entry.file_name();
                let Some(pid) = name.to_str().and_then(|s| s.parse::<i32>().ok()) else {
                    continue;
                };
                let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
                    continue;
                };
                let Some((_, rest)) = stat.rsplit_once(") ") else {
                    continue;
                };
                let fields: Vec<&str> = rest.split_whitespace().collect();
                let state = fields.first().copied().unwrap_or("?");
                let pgrp: i32 = fields.get(2).and_then(|s| s.parse().ok()).unwrap_or(0);
                // A zombie is not running; it no longer executes code.
                if pgrp == group && state != "Z" {
                    survivors.push(format!("pid={pid} state={state}"));
                }
            }
            survivors
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !running_members().is_empty() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let survivors = running_members();
        assert!(
            survivors.is_empty(),
            "process group {group} still has running members: {survivors:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn live_group_registry_tracks_spawn_settle_and_drop() {
        let mut command = Command::new("true");
        command.stdin(Stdio::null());
        let mut settled = ManagedChild::spawn(&mut command).unwrap();
        let settled_group = settled.process_group.unwrap();
        assert!(live_groups_snapshot().contains(&settled_group));
        settled.wait().await.unwrap();
        assert!(!live_groups_snapshot().contains(&settled_group));

        let mut command = Command::new("sleep");
        command.arg("30").stdin(Stdio::null());
        let dropped = ManagedChild::spawn(&mut command).unwrap();
        let dropped_group = dropped.process_group.unwrap();
        assert!(live_groups_snapshot().contains(&dropped_group));
        drop(dropped);
        assert!(!live_groups_snapshot().contains(&dropped_group));
    }

    /// The shutdown path cannot drop the futures that own a child (a signal
    /// arrives, or an in-flight call holds the session lock). Signalling the
    /// group must still retire every descendant and let the owner settle.
    #[cfg(unix)]
    #[tokio::test]
    async fn terminate_groups_retires_children_owned_by_another_task() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("grandchild.pid");
        let mut command = Command::new("sh");
        command
            .args([
                "-c",
                &format!(
                    "trap '' TERM; sleep 30 & echo $! > {}; wait",
                    pid_file.display()
                ),
            ])
            .stdin(Stdio::null());
        let mut child = ManagedChild::spawn(&mut command).unwrap();
        let group = child.process_group.unwrap();
        let owner = tokio::spawn(async move { child.wait().await });
        while std::fs::read_to_string(&pid_file).map_or(true, |s| s.trim().is_empty()) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let grandchild: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();

        // The leader ignores TERM, so this also proves the KILL escalation.
        terminate_groups(&[group], Duration::from_millis(200)).await;

        tokio::time::timeout(Duration::from_secs(5), owner)
            .await
            .expect("owner must settle once its group is retired")
            .unwrap()
            .unwrap();
        assert!(!live_groups_snapshot().contains(&group));
        // A killed grandchild is reparented and may stay a zombie until its new
        // parent reaps it (slow under some CI init processes). A zombie is not
        // running, so only a live, non-zombie process counts as a survivor.
        let running = || {
            std::fs::read_to_string(format!("/proc/{grandchild}/stat"))
                .ok()
                .and_then(|stat| {
                    stat.rsplit_once(") ")
                        .map(|(_, rest)| !rest.starts_with('Z'))
                })
                .unwrap_or(false)
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while running() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!running(), "grandchild survived group termination");
    }
}
