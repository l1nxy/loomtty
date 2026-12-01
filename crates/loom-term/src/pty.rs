use anyhow::{Context, Result};
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

/// Cross-platform PTY wrapper using portable-pty.
/// Uses a background reader thread because portable-pty's reader is blocking.
/// Callback invoked by the PTY reader thread when output is available.
/// Allows the server tick loop to wake immediately instead of polling.
pub type PtyOutputNotify = Arc<dyn Fn() + Send + Sync>;

pub struct Pty {
    /// Option so Drop can take it and control shutdown order on Windows.
    /// On Windows, MasterPty::drop calls ClosePseudoConsole which blocks until
    /// the ConPTY output pipe is fully consumed — we must drain the channel
    /// concurrently to prevent deadlock (see Drop impl).
    master: Option<Box<dyn MasterPty + Send>>,
    /// PTY input handle. Must stay alive until after ClosePseudoConsole —
    /// closing it early destroys the console and force-kills the child.
    /// `None` once [`Pty::begin_drain_close`] handed it to the close thread.
    writer: Mutex<Option<Box<dyn Write + Send>>>,
    child: Mutex<Box<dyn portable_pty::Child + Send + Sync>>,
    /// Channel receiving PTY output from the reader thread.
    output_rx: mpsc::Receiver<Vec<u8>>,
    /// Set to true when the reader thread detects EOF.
    reader_done: Arc<AtomicBool>,
    /// Set once `try_wait` has reaped the child: its pid (and on Unix its
    /// process group id) may be reused from then on, so the tree must not
    /// be signalled any more.
    reaped: AtomicBool,
    /// Process-tree termination in progress (run panes).
    tree_kill: Option<TreeKill>,
    /// Windows: anonymous Job object holding the child and its descendants
    /// (run panes only).
    #[cfg(windows)]
    job: Option<win_job::Job>,
    /// Windows: set by the background thread of [`Pty::begin_drain_close`]
    /// once ClosePseudoConsole returned and the writer was dropped.
    #[cfg(windows)]
    drain_close_done: Option<Arc<AtomicBool>>,
}

/// Grace period between SIGTERM / TerminateJobObject and giving up waiting
/// (Windows) or escalating to SIGKILL (Unix).
pub const TREE_KILL_GRACE: std::time::Duration = std::time::Duration::from_secs(3);

/// Upper bound for reaping the leader after SIGKILL before the kill is
/// reported done anyway (a process stuck in uninterruptible sleep).
#[cfg(unix)]
const TREE_KILL_REAP_CAP: std::time::Duration = std::time::Duration::from_secs(2);

/// Progress of [`Pty::begin_kill_tree`], as reported by
/// [`Pty::poll_kill_tree`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeKillStatus {
    /// No kill was requested.
    Idle,
    /// Signals were sent; the tree is not confirmed gone yet.
    InProgress,
    /// The tree is gone (or the grace cap expired; see the poll docs).
    Done,
}

#[derive(Debug)]
struct TreeKill {
    started: std::time::Instant,
    stage: TreeKillStage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TreeKillStage {
    /// Unix: SIGTERM sent to the group; the leader is not reaped.
    /// Windows: TerminateJobObject (or TerminateProcess) called.
    Terminating,
    /// Unix: SIGKILL sent to the group at this instant; reaping the leader.
    #[cfg(unix)]
    Killed(std::time::Instant),
    Done,
}

/// Query the user's login shell via getpwuid_r (thread-safe).
#[cfg(unix)]
fn get_pw_shell() -> Option<String> {
    let uid = unsafe { libc::getuid() };
    let mut buf = vec![0u8; 4096];
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut result = std::ptr::null_mut();
    let ret = unsafe {
        libc::getpwuid_r(
            uid,
            &mut pwd,
            buf.as_mut_ptr() as *mut libc::c_char,
            buf.len(),
            &mut result,
        )
    };
    if ret != 0 || result.is_null() {
        return None;
    }
    let shell = unsafe { std::ffi::CStr::from_ptr(pwd.pw_shell) };
    shell.to_str().ok().map(|s| s.to_string())
}

/// Non-unix platforms have no passwd database, so there's no login shell to
/// query. A `None`-returning stub lets the call site stay a plain `fn` ref.
#[cfg(not(unix))]
fn get_pw_shell() -> Option<String> {
    None
}

/// `$SHELL`, else the passwd login shell, else `/bin/sh`.
fn default_shell() -> String {
    std::env::var("SHELL")
        .ok()
        .filter(|s| !s.is_empty())
        // `or_else` keeps the passwd lookup lazy: only fall back to
        // `get_pw_shell()` when `$SHELL` is unset/empty. `or(..)` would
        // run the (possibly NSS/LDAP-blocking) lookup on every pane
        // spawn even when `$SHELL` is already valid.
        .or_else(get_pw_shell)
        .unwrap_or_else(|| "/bin/sh".to_string())
}

/// UTF-8 `LANG` for the user's macOS locale (e.g. `zh_CN.UTF-8`), falling
/// back to `en_US.UTF-8` when the system locale has no UTF-8 variant
/// installed (e.g. `en_CN`). Resolved once per process.
#[cfg(target_os = "macos")]
fn macos_utf8_lang() -> &'static str {
    static LANG: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    LANG.get_or_init(|| {
        std::process::Command::new("/usr/bin/defaults")
            .args(["read", "-g", "AppleLocale"])
            .output()
            .ok()
            .and_then(|out| String::from_utf8(out.stdout).ok())
            // "zh-Hans_CN" / "en_US@rg=cnzzzz" → "zh_CN" / "en_US".
            .and_then(|raw| {
                let raw = raw.trim().split('@').next()?;
                let lang = raw.split(['-', '_']).next()?;
                let region = raw.rsplit('_').next().filter(|r| *r != raw)?;
                Some(format!("{lang}_{region}.UTF-8"))
            })
            .filter(|l| std::path::Path::new("/usr/share/locale").join(l).is_dir())
            .unwrap_or_else(|| "en_US.UTF-8".to_string())
    })
}

impl Pty {
    pub fn spawn(cols: u16, rows: u16, shell: &str) -> Result<Self> {
        Self::spawn_with_opts(cols, rows, shell, None, None)
    }

    /// Spawn a PTY with optional command override and working directory.
    pub fn spawn_with_opts(
        cols: u16,
        rows: u16,
        shell: &str,
        command: Option<&str>,
        cwd: Option<&std::path::Path>,
    ) -> Result<Self> {
        Self::spawn_inner(cols, rows, shell, command, cwd, None)
    }

    /// Spawn a PTY with an output notification callback.
    /// The callback fires from the reader thread whenever PTY output is available,
    /// allowing the server tick loop to wake immediately instead of polling.
    pub fn spawn_with_notify(
        cols: u16,
        rows: u16,
        shell: &str,
        command: Option<&str>,
        cwd: Option<&std::path::Path>,
        notify: PtyOutputNotify,
    ) -> Result<Self> {
        Self::spawn_inner(cols, rows, shell, command, cwd, Some(notify))
    }

    /// Spawn a run pane's command: `command.program` (an absolute path, see
    /// [`crate::run::prepare_run_command`]) with `command.args` verbatim, no
    /// shell in between, in `command.cwd`, with `command.env` applied after
    /// the terminal variables. On Windows the child is put into an
    /// anonymous Job object right after spawn so [`Pty::begin_kill_tree`]
    /// reaches its descendants; on Unix it already leads its own process
    /// group (portable-pty calls `setsid`).
    pub fn spawn_run(
        cols: u16,
        rows: u16,
        command: &crate::run::RunCommand,
        output_notify: Option<PtyOutputNotify>,
    ) -> Result<Self> {
        let mut cmd = CommandBuilder::new(&command.program);
        cmd.args(&command.args);
        apply_terminal_env(&mut cmd);
        for (key, value) in &command.env {
            cmd.env(key, value);
        }
        // Verified by the caller; portable-pty would silently fall back to
        // the home directory for a missing one, so check once more.
        anyhow::ensure!(
            command.cwd.is_dir(),
            "working directory {} does not exist",
            command.cwd.display()
        );
        cmd.cwd(&command.cwd);

        #[allow(unused_mut)]
        let mut pty = Self::spawn_command(cols, rows, cmd, output_notify)?;
        #[cfg(windows)]
        {
            pty.job = win_job::Job::for_child(&pty);
        }
        Ok(pty)
    }

    fn spawn_inner(
        cols: u16,
        rows: u16,
        shell: &str,
        command: Option<&str>,
        cwd: Option<&std::path::Path>,
        output_notify: Option<PtyOutputNotify>,
    ) -> Result<Self> {
        // Determine the program to run:
        // 1. If command is provided and non-empty, use it
        // 2. Otherwise fall back to shell / $SHELL / getpwuid
        let mut cmd = if let Some(c) = command.filter(|c| !c.is_empty()) {
            if cfg!(windows) {
                let mut b = CommandBuilder::new("cmd.exe");
                b.arg("/C");
                b.arg(c);
                b
            } else {
                let mut b = CommandBuilder::new("sh");
                b.arg("-c");
                b.arg(c);
                b
            }
        } else if !shell.is_empty() {
            CommandBuilder::new(shell)
        } else if cfg!(windows) {
            CommandBuilder::new("cmd.exe")
        } else {
            CommandBuilder::new(default_shell())
        };

        #[cfg(target_os = "macos")]
        if shell.is_empty() {
            configure_macos_login_shell(&mut cmd, command);
        }

        apply_terminal_env(&mut cmd);

        // Set working directory if provided.
        if let Some(dir) = cwd
            && dir.is_dir()
        {
            cmd.cwd(dir);
        }

        Self::spawn_command(cols, rows, cmd, output_notify)
    }

    fn spawn_command(
        cols: u16,
        rows: u16,
        cmd: CommandBuilder,
        output_notify: Option<PtyOutputNotify>,
    ) -> Result<Self> {
        let pty_system = native_pty_system();

        let pair = pty_system
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("openpty failed")?;

        // pair.master is the PTY master fd

        let child = pair.slave.spawn_command(cmd).context("spawn failed")?;
        drop(pair.slave);

        let mut reader = pair
            .master
            .try_clone_reader()
            .context("clone reader failed")?;
        let writer = pair.master.take_writer().context("take writer failed")?;

        // Spawn background reader thread with bounded channel to prevent
        // memory spikes when PTY output exceeds processing bandwidth (e.g. cat large_file).
        // 64 slots × 64KB buffer = ~4MB max buffered.  The larger queue lets
        // the reader thread keep draining the OS PTY buffer while the tick
        // loop processes previous batches, avoiding pipeline stalls on bulk output.
        let (output_tx, output_rx) = mpsc::sync_channel(64);
        let reader_done = Arc::new(AtomicBool::new(false));
        let reader_done_clone = reader_done.clone();

        std::thread::Builder::new()
            .name("pty-reader".into())
            .spawn(move || {
                let mut buf = [0u8; 65536];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => {
                            reader_done_clone.store(true, Ordering::Release);
                            if let Some(ref notify) = output_notify {
                                notify();
                            }
                            break;
                        }
                        Ok(n) => {
                            if output_tx.send(buf[..n].to_vec()).is_err() {
                                break; // Receiver dropped
                            }
                            if let Some(ref notify) = output_notify {
                                notify();
                            }
                        }
                        Err(_) => {
                            reader_done_clone.store(true, Ordering::Release);
                            if let Some(ref notify) = output_notify {
                                notify();
                            }
                            break;
                        }
                    }
                }
            })
            .context("failed to spawn pty reader thread")?;

        Ok(Pty {
            master: Some(pair.master),
            writer: Mutex::new(Some(writer)),
            child: Mutex::new(child),
            output_rx,
            reader_done,
            reaped: AtomicBool::new(false),
            tree_kill: None,
            #[cfg(windows)]
            job: None,
            #[cfg(windows)]
            drain_close_done: None,
        })
    }

    /// Spawn with just a CWD override (convenience for OSC 7 CWD inheritance).
    pub fn spawn_with_cwd(
        cols: u16,
        rows: u16,
        shell: &str,
        cwd: Option<&std::path::Path>,
    ) -> Result<Self> {
        Self::spawn_with_opts(cols, rows, shell, None, cwd)
    }

    /// Drain all available output from the reader thread (non-blocking).
    pub fn drain_output(&self) -> Vec<Vec<u8>> {
        let mut chunks = Vec::new();
        while let Ok(chunk) = self.output_rx.try_recv() {
            chunks.push(chunk);
        }
        chunks
    }

    /// Check if the reader thread has finished (EOF).
    pub fn reader_eof(&self) -> bool {
        self.reader_done.load(Ordering::Acquire)
    }

    /// Write data to the PTY.
    pub fn write(&self, data: &[u8]) -> std::io::Result<()> {
        match self
            .writer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
        {
            Some(writer) => writer.write_all(data),
            None => Err(std::io::ErrorKind::BrokenPipe.into()),
        }
    }

    /// Reap the child if it has exited (non-blocking), returning its exit code.
    /// `Some(code)` = exited (from `portable_pty::ExitStatus`); `None` = still
    /// running or not yet reapable.
    ///
    /// Unix: while [`begin_kill_tree`](Self::begin_kill_tree) is in its
    /// SIGTERM grace period this returns `None` without reaping, so the
    /// leader's pid keeps the process group id reserved until SIGKILL was
    /// sent; [`poll_kill_tree`](Self::poll_kill_tree) reaps it afterwards.
    pub fn try_wait(&self) -> Option<i32> {
        if self.reap_paused() {
            return None;
        }
        let code = self
            .child
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .try_wait()
            .ok()
            .flatten()
            .map(|status| status.exit_code() as i32);
        if code.is_some() {
            self.reaped.store(true, Ordering::Release);
        }
        code
    }

    fn reap_paused(&self) -> bool {
        cfg!(unix)
            && self
                .tree_kill
                .as_ref()
                .is_some_and(|kill| kill.stage == TreeKillStage::Terminating)
    }

    /// Start terminating the child's whole process tree without blocking.
    /// Call [`poll_kill_tree`](Self::poll_kill_tree) until it reports
    /// [`TreeKillStatus::Done`]. A second call is a no-op.
    ///
    /// Unix: SIGTERM to the child's process group; the leader is not reaped
    /// during the grace period. Windows: `TerminateJobObject` on the run
    /// pane's Job (exit code 1), or `TerminateProcess` on the child alone
    /// when it is not in a Job (ordinary panes, or the assignment failed).
    ///
    /// When the child was already reaped (it exited on its own) nothing is
    /// signalled: its pid may already belong to someone else. Background
    /// processes it left behind are not touched in that case.
    pub fn begin_kill_tree(&mut self) {
        if self.tree_kill.is_some() {
            return;
        }
        let started = std::time::Instant::now();
        if self.reaped.load(Ordering::Acquire) {
            self.tree_kill = Some(TreeKill {
                started,
                stage: TreeKillStage::Done,
            });
            return;
        }
        #[cfg(unix)]
        let stage = match self.child_pid().and_then(|pid| i32::try_from(pid).ok()) {
            Some(pgid) if pgid > 0 => {
                if unsafe { libc::kill(-pgid, libc::SIGTERM) } != 0 {
                    log::debug!(
                        "SIGTERM to process group {pgid} failed: {}",
                        std::io::Error::last_os_error()
                    );
                }
                TreeKillStage::Terminating
            }
            _ => TreeKillStage::Done,
        };
        #[cfg(windows)]
        let stage = {
            match &self.job {
                Some(job) => job.terminate(),
                None => {
                    let _ = self.child.lock().unwrap_or_else(|e| e.into_inner()).kill();
                }
            }
            TreeKillStage::Terminating
        };
        self.tree_kill = Some(TreeKill { started, stage });
    }

    /// Advance a kill started by [`begin_kill_tree`](Self::begin_kill_tree);
    /// never blocks.
    ///
    /// Unix: once the leader has exited (observed with
    /// `waitid(WNOHANG | WNOWAIT)`, so it is not reaped) and the group has
    /// no other member, or after [`TREE_KILL_GRACE`], SIGKILL goes to the
    /// group and the leader is reaped; `Done` follows the reap. Where the
    /// OS still counts the unreaped leader as a group member (Linux), the
    /// full grace period runs before SIGKILL.
    ///
    /// Windows: `Done` once the Job reports no active process, or after
    /// [`TREE_KILL_GRACE`] (logged as a warning).
    pub fn poll_kill_tree(&mut self) -> TreeKillStatus {
        let Some(kill) = self.tree_kill.as_ref() else {
            return TreeKillStatus::Idle;
        };
        let started = kill.started;
        let stage = kill.stage;
        let next = match stage {
            TreeKillStage::Done => TreeKillStage::Done,
            #[cfg(unix)]
            TreeKillStage::Terminating => {
                let pgid = self
                    .child_pid()
                    .and_then(|pid| i32::try_from(pid).ok())
                    .unwrap_or(0);
                let group_gone =
                    pgid > 0 && unix_tree::leader_exited(pgid) && unix_tree::group_empty(pgid);
                if group_gone || started.elapsed() >= TREE_KILL_GRACE {
                    if pgid > 0 {
                        unsafe { libc::kill(-pgid, libc::SIGKILL) };
                    }
                    self.reap_after_kill(TreeKillStage::Killed(std::time::Instant::now()))
                } else {
                    TreeKillStage::Terminating
                }
            }
            #[cfg(unix)]
            TreeKillStage::Killed(_) => self.reap_after_kill(stage),
            #[cfg(windows)]
            TreeKillStage::Terminating => {
                let gone = match &self.job {
                    Some(job) => job.active_processes() == Some(0),
                    None => self.try_wait().is_some(),
                };
                if gone {
                    TreeKillStage::Done
                } else if started.elapsed() >= TREE_KILL_GRACE {
                    log::warn!("process tree still alive {TREE_KILL_GRACE:?} after termination");
                    TreeKillStage::Done
                } else {
                    TreeKillStage::Terminating
                }
            }
        };
        if let Some(kill) = self.tree_kill.as_mut() {
            kill.stage = next;
        }
        if next == TreeKillStage::Done {
            TreeKillStatus::Done
        } else {
            TreeKillStatus::InProgress
        }
    }

    #[cfg(unix)]
    fn reap_after_kill(&self, stage: TreeKillStage) -> TreeKillStage {
        let TreeKillStage::Killed(at) = stage else {
            return stage;
        };
        // Not paused any more: the stage stored in `tree_kill` may still say
        // `Terminating` here, so reap directly.
        let reaped = self
            .child
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .try_wait()
            .ok()
            .flatten()
            .is_some();
        if reaped {
            self.reaped.store(true, Ordering::Release);
            TreeKillStage::Done
        } else if at.elapsed() >= TREE_KILL_REAP_CAP {
            log::warn!("process group leader not reapable {TREE_KILL_REAP_CAP:?} after SIGKILL");
            TreeKillStage::Done
        } else {
            stage
        }
    }

    /// Run panes, after the child exited: let the remaining output reach
    /// the reader without losing it.
    ///
    /// Windows: ConPTY holds rendered output until the pseudoconsole is
    /// closed, so the master and then the writer are dropped on a
    /// background thread (ClosePseudoConsole blocks until its output pipe
    /// is consumed); the output channel stays alive and the caller keeps
    /// draining it until [`reader_eof`](Self::reader_eof). Unix: nothing to
    /// do; the reader sees EOF once every slave fd is closed. Idempotent.
    pub fn begin_drain_close(&mut self) {
        #[cfg(windows)]
        {
            if self.drain_close_done.is_some() {
                return;
            }
            let master = self.master.take();
            let writer = self.writer.lock().unwrap_or_else(|e| e.into_inner()).take();
            let done = Arc::new(AtomicBool::new(false));
            let done_in_thread = done.clone();
            if let Err(e) = std::thread::Builder::new()
                .name("pty-drain-close".into())
                .spawn(move || {
                    // Master first: the writer must outlive ClosePseudoConsole.
                    drop(master);
                    drop(writer);
                    done_in_thread.store(true, Ordering::Release);
                })
            {
                log::warn!("failed to spawn pty drain-close thread: {e}");
            }
            self.drain_close_done = Some(done);
        }
    }

    /// Get the child shell's PID.
    pub fn child_pid(&self) -> Option<u32> {
        self.child
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .process_id()
    }

    /// Get the master PTY file descriptor (for `tcgetpgrp` on Unix).
    #[cfg(unix)]
    pub fn master_raw_fd(&self) -> Option<std::os::unix::io::RawFd> {
        self.master.as_ref().and_then(|m| m.as_raw_fd())
    }

    /// Heuristic check for password input mode: canonical mode (`ICANON`) with
    /// echo disabled (`!ECHO`).
    ///
    /// Programs like `sudo`, `ssh`, and `passwd` disable terminal echo when
    /// reading passwords, which this detects.
    ///
    /// **Known false positives:** `read -s` in bash/zsh, explicit `stty -echo`.
    /// **Known false negatives:** raw-mode password prompts (e.g. some TUI apps),
    /// programs that read directly from `/dev/tty` (e.g. ssh in some
    /// configurations).
    /// **Windows:** Always returns `false` — ConPTY does not expose termios state.
    #[cfg(unix)]
    pub fn is_password_input(&self) -> bool {
        if let Some(ref master) = self.master
            && let Some(termios) = master.get_termios()
        {
            let bits = termios.local_flags.bits();
            let canonical = (bits & libc::ICANON) != 0;
            let echo = (bits & libc::ECHO) != 0;
            return canonical && !echo;
        }
        false
    }

    #[cfg(not(unix))]
    pub fn is_password_input(&self) -> bool {
        false
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        if let Some(ref master) = self.master
            && let Err(e) = master.resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
        {
            log::warn!("pty resize failed: {e}");
        }
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        // Kill child process to avoid orphans. A reaped child is gone and
        // its pid may already belong to another process: leave it alone.
        if !self.reaped.load(Ordering::Acquire)
            && let Ok(mut child) = self.child.lock()
        {
            let _ = child.kill();
        }

        // A run pane's drain-close (see `begin_drain_close`) may still be
        // waiting in ClosePseudoConsole. Keep its output pipe consumed after
        // we are gone, or that thread never finishes.
        #[cfg(windows)]
        if let Some(done) = &self.drain_close_done
            && !done.load(Ordering::Acquire)
        {
            let (_tx, placeholder) = mpsc::sync_channel(1);
            let output_rx = std::mem::replace(&mut self.output_rx, placeholder);
            // Ends when the reader thread exits and drops its sender.
            let _ = std::thread::Builder::new()
                .name("pty-drain-rest".into())
                .spawn(move || while output_rx.recv().is_ok() {});
        }

        if let Some(master) = self.master.take() {
            if cfg!(windows) {
                // On Windows, MasterPty::drop calls ClosePseudoConsole which blocks
                // until the ConPTY output pipe is fully consumed. Our reader thread
                // reads that pipe and sends chunks through a bounded channel. If the
                // channel is full and nobody drains it, the reader blocks on send(),
                // the pipe stalls, and ClosePseudoConsole deadlocks.
                //
                // Fix: drop the master on a background thread (so ClosePseudoConsole
                // runs there) while we drain the channel here, keeping the reader
                // thread unblocked so it can finish consuming the pipe.
                //
                // Note: the writer (PTY input handle) must outlive ClosePseudoConsole.
                // Since writer is a later struct field, it drops after this fn returns,
                // and we wait for ClosePseudoConsole below — so ordering is correct.
                let close_done = Arc::new(AtomicBool::new(false));
                let close_done2 = close_done.clone();
                match std::thread::Builder::new()
                    .name("pty-close".into())
                    .spawn(move || {
                        drop(master);
                        close_done2.store(true, Ordering::Release);
                    }) {
                    Ok(_handle) => {
                        // Drain the channel while ClosePseudoConsole runs.
                        // Safety timeout prevents infinite hang if something goes wrong.
                        let deadline =
                            std::time::Instant::now() + std::time::Duration::from_secs(5);
                        while !close_done.load(Ordering::Acquire)
                            && std::time::Instant::now() < deadline
                        {
                            while self.output_rx.try_recv().is_ok() {}
                            std::thread::sleep(std::time::Duration::from_millis(1));
                        }
                        // If timeout expired, the close thread is leaked — OS will
                        // clean up on process exit. This is better than deadlocking.
                    }
                    Err(_) => {
                        // Thread spawn failed — master was consumed by the closure and
                        // dropped with it, so ClosePseudoConsole runs on this thread.
                        // Best-effort drain to reduce blocking time.
                        while self.output_rx.try_recv().is_ok() {}
                    }
                }
            } else {
                // On Unix, closing the master fd is instant — no deadlock risk.
                drop(master);
            }
        }
        // Reader thread exits once the pipe returns EOF/error after
        // ClosePseudoConsole completes (or fd close on Unix).
    }
}

/// Terminal variables every pane's child gets on top of the base
/// environment (`TERM`, `COLORTERM`, terminal identification, shell
/// integration, and on macOS a UTF-8 `LANG` when no locale is set).
pub(crate) fn apply_terminal_env(cmd: &mut CommandBuilder) {
    // launchd hands GUI apps no locale, so shells fall back to the "C"
    // locale and mangle non-ASCII input/output. Mirror Terminal.app and
    // derive a UTF-8 LANG from the system locale when none is set.
    #[cfg(target_os = "macos")]
    if ["LANG", "LC_ALL", "LC_CTYPE"]
        .iter()
        .all(|k| std::env::var_os(k).is_none_or(|v| v.is_empty()))
    {
        cmd.env("LANG", macos_utf8_lang());
    }

    // Ensure child knows its terminal type.
    cmd.env("TERM", "xterm-256color");
    cmd.env("COLORTERM", "truecolor");

    // Terminal identification — used by neofetch/fastfetch, shell integrations, etc.
    let version = env!("CARGO_PKG_VERSION");
    cmd.env("TERM_PROGRAM", "loomtty");
    cmd.env("TERM_PROGRAM_VERSION", version);
    // LC_TERMINAL / LC_TERMINAL_VERSION are respected by many tools as an
    // alternative to TERM_PROGRAM and survive across sudo/ssh boundaries.
    cmd.env("LC_TERMINAL", "loomtty");
    cmd.env("LC_TERMINAL_VERSION", version);

    // Shell integration: set env vars so shells auto-source integration scripts.
    if let Ok(integration_dir) = std::env::var("LOOM_SHELL_INTEGRATION_DIR") {
        cmd.env("LOOM_SHELL_INTEGRATION_DIR", &integration_dir);

        // Bash: BASH_ENV is only sourced by non-interactive bash (scripts,
        // subshells). For interactive shells, users should add to .bashrc:
        //   [[ -n "$LOOM_SHELL_INTEGRATION_DIR" ]] && source "$LOOM_SHELL_INTEGRATION_DIR/loom.bash"
        let bash_script = format!("{}/loom.bash", integration_dir);
        cmd.env("BASH_ENV", &bash_script);

        // Fish: XDG_DATA_DIRS-based vendor_conf.d is complex; rely on
        // LOOM_SHELL_INTEGRATION_DIR env var + TERM_PROGRAM detection
        // for manual sourcing or use the fish integration event.
    }
}

#[cfg(unix)]
pub(crate) mod unix_tree {
    /// Whether the group leader `pid` has exited, without reaping it.
    pub(crate) fn leader_exited(pid: libc::pid_t) -> bool {
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let ret = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        ret == 0 && unsafe { info.si_pid() } == pid
    }

    /// Whether process group `pgid` has no member left that a signal can
    /// reach. macOS reports EPERM for a group whose only member is the
    /// unreaped leader, Linux still counts that zombie (so this stays false
    /// there until the leader is reaped).
    pub(crate) fn group_empty(pgid: libc::pid_t) -> bool {
        unsafe { libc::kill(-pgid, 0) != 0 }
    }
}

#[cfg(windows)]
pub(crate) mod win_job {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
        JobObjectBasicAccountingInformation, QueryInformationJobObject, TerminateJobObject,
    };

    /// Anonymous Job object owning a run pane's child and the processes it
    /// starts. Created without `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, so
    /// dropping it leaves processes that are still running alone.
    #[derive(Debug)]
    pub(crate) struct Job(HANDLE);

    // SAFETY: a Job handle is a kernel handle usable from any thread.
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    impl Job {
        /// Put the PTY's child into a new Job. `None` (logged) when the Job
        /// cannot be created or the child already exited.
        pub(super) fn for_child(pty: &super::Pty) -> Option<Job> {
            let process = pty
                .child
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_raw_handle()?;
            Job::for_process(process as HANDLE)
        }

        /// Put `process` into a new Job. `None` (logged) when the Job
        /// cannot be created or the process already exited.
        pub(crate) fn for_process(process: HANDLE) -> Option<Job> {
            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if handle.is_null() {
                log::warn!(
                    "CreateJobObjectW failed: {}",
                    std::io::Error::last_os_error()
                );
                return None;
            }
            let job = Job(handle);
            if unsafe { AssignProcessToJobObject(job.0, process) } == 0 {
                log::debug!(
                    "AssignProcessToJobObject failed (child already exited?): {}",
                    std::io::Error::last_os_error()
                );
                return None;
            }
            Some(job)
        }

        pub(crate) fn terminate(&self) {
            if unsafe { TerminateJobObject(self.0, 1) } == 0 {
                log::warn!(
                    "TerminateJobObject failed: {}",
                    std::io::Error::last_os_error()
                );
            }
        }

        /// Number of processes still running in the Job.
        pub(crate) fn active_processes(&self) -> Option<u32> {
            let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { std::mem::zeroed() };
            let ok = unsafe {
                QueryInformationJobObject(
                    self.0,
                    JobObjectBasicAccountingInformation,
                    (&mut info as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                    std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                    std::ptr::null_mut(),
                )
            };
            (ok != 0).then_some(info.ActiveProcesses)
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }
}

/// Finder launches do not inherit an interactive shell's PATH. A login shell
/// reads /etc/zprofile (path_helper), ~/.zprofile, or the equivalent startup
/// files. Explicit commands and configured shell programs keep their own argv.
#[cfg(target_os = "macos")]
fn configure_macos_login_shell(cmd: &mut CommandBuilder, command: Option<&str>) {
    if command.is_some_and(|command| !command.is_empty()) {
        return;
    }
    let shell = cmd
        .get_argv()
        .first()
        .and_then(|program| std::path::Path::new(program).file_name())
        .and_then(|name| name.to_str());
    if matches!(shell, Some("zsh" | "bash" | "sh" | "fish" | "ksh" | "dash")) {
        cmd.arg("-l");
    }
}

#[cfg(all(test, target_os = "macos"))]
mod macos_tests {
    use super::*;

    #[test]
    fn standard_interactive_shells_are_login_shells() {
        for shell in ["/bin/zsh", "/bin/bash", "/opt/homebrew/bin/fish"] {
            let mut cmd = CommandBuilder::new(shell);
            configure_macos_login_shell(&mut cmd, None);
            assert_eq!(cmd.get_argv()[1], "-l");
        }
    }

    #[test]
    fn explicit_commands_and_custom_programs_keep_their_arguments() {
        let mut cmd = CommandBuilder::new("sh");
        cmd.args(["-c", "printf hello"]);
        let original = cmd.get_argv().clone();
        configure_macos_login_shell(&mut cmd, Some("printf hello"));
        assert_eq!(*cmd.get_argv(), original);
        let mut cmd = CommandBuilder::new("custom-shell");
        configure_macos_login_shell(&mut cmd, None);
        assert_eq!(cmd.get_argv().len(), 1);
    }
}
