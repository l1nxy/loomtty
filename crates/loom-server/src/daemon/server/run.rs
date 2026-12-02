//! `loomtty run`: `RunStart` / `RunQuery` / `RunLogRead` / `RunStop` /
//! `RunWait` from control clients, and the life of every run.
//!
//! A run goes `Preparing` (`--tree` only) → `Running` → `Draining` →
//! `Finishing` (`--tree` only) → `Finished`.
//!
//! - **Start.** The request is validated in two stages: everything that
//!   can be checked before a build directory exists is checked before the
//!   run is registered (a failure answers `RunFinished { StartFailed }`
//!   without `RunStarted`); for `--tree` the working directory and the
//!   program are checked after the checkout. Registration creates
//!   `<id>.txt` (the log, with its writer thread) and `<id>.json` (the
//!   record), so a crash leaves evidence the next start can repair.
//! - **Preparing** runs the lock and the git checkout on a thread of its
//!   own ([`run_tree::prepare`]) and reports back under the server lock.
//! - **Running / Draining.** The pane is a loom-term run pane. The tick
//!   calls [`Server::tick_runs`] every [`RUN_POLL_INTERVAL`] at most
//!   while a run has a pane: harvested text goes to the log writer; once
//!   the child exited (`Draining`) the reason is fixed as `Exited`; once
//!   the output is complete (`Done`), and a requested tree kill has
//!   finished, the final screen is taken and the pane removed.
//! - **Ending early.** A stop, a timeout or an external close calls
//!   [`Server::request_end`]: the first reason wins (a natural exit
//!   observed first wins over all of them), and the process tree is
//!   killed (or the git step cancelled); the run then finishes the same
//!   way.
//! - **Finishing** happens on a thread ([`Server::begin_finishing`]): the
//!   after-`git status` of a tree run, then the log writer is drained and
//!   joined (final byte and line counts), then the tree lock is released,
//!   and only then, back under the server lock, [`Server::complete_run`]
//!   writes the final record and answers `RunFinished`. Every way a run
//!   ends goes through these two functions, which act once per run.
//! - **`--pipe` runs** have no pane: the program runs with pipes
//!   ([`run_pipe`]), which report its end to [`Server::pipe_finished`]
//!   instead of the tick; the rest is the same.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use loom_protocol::message::*;
use loom_session::run::{
    RUN_DEFAULT_TAIL_LINES, RUN_FRAME_BUDGET, RUN_LOG_CHUNK_MAX, RUN_LOG_MAX_BYTES,
    command_preview, new_run_id, truncate_on_char_boundary, validate_commit_hex, validate_run_id,
    validate_timeout_ms, validate_tree_cwd,
};
use loom_term::pane::{Pane, RunOutput, RunPaneStatus};
use loom_term::pty::TreeKillStatus;
use loom_term::run::RunCommand;
use tokio::sync::Mutex;

use super::super::session::Session;
use super::run_log::{self, LogCounts, LogWriter};
use super::run_pipe::{self, PipeProc};
use super::run_tree::{self, LockError, PrepareError, Snapshot, TreeLock};
use super::{Server, ServerResponse};

/// Longest gap between two looks at a run pane while a run has one: a
/// child that exits silently wakes nothing.
pub(crate) const RUN_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// Expired runs are cleaned at startup and then at most this often (on
/// `RunStart`).
const CLEANUP_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
/// `RunQuery { id: None }` with `limit` 0.
const DEFAULT_QUERY_LIMIT: u32 = 20;
const MAX_QUERY_LIMIT: u32 = 1000;
/// Cap on client-supplied text echoed in a `RunInfo` (cwd, message).
const ECHO_MAX: usize = 4096;
/// Allowance for the reply envelope around the per-item sizes.
const ENVELOPE_BYTES: usize = 256;
const LOG_CAP_MARK: &str = "--- loomtty: log truncated at 64 MiB ---\n";
const SHUTDOWN_MESSAGE: &str = "the server shut down before the run finished";
const RESTARTED_MESSAGE: &str = "the server stopped before the run finished";

/// `loomtty run` state held by [`Server`].
pub(crate) struct RunRegistry {
    /// `<state root>/runs`: logs, records, `locks/`.
    pub(crate) dir: PathBuf,
    /// `[run] session`: where a run's pane opens when the request names no
    /// session. Created on demand as an ephemeral session.
    pub(crate) default_session: String,
    /// `[run] keep_days`.
    pub(crate) keep_days: u32,
    /// The shared server, for the preparation, finishing and timeout tasks
    /// that report back under its lock. Set once the server is shared.
    pub(crate) handle: Weak<Mutex<Server>>,
    pub(super) active: HashMap<String, ActiveRun>,
    /// Run panes taken out of their session by an external close, kept
    /// until their process tree is gone and their output is taken.
    detached: HashMap<u64, Pane>,
    /// Build directory key -> id of the run holding it (beside the OS lock).
    tree_dirs: HashMap<String, String>,
    last_cleanup: Option<Instant>,
}

pub(super) struct ActiveRun {
    pub(super) info: RunInfo,
    started: Instant,
    /// Connections waiting for `RunFinished` (`RunStart { wait: true }`,
    /// `RunWait`).
    waiters: Vec<u64>,
    /// The pane, once opened.
    pane: Option<PaneSlot>,
    /// A `--pipe` run's process, once started and until it has ended.
    pub(super) pipe: Option<PipeProc>,
    /// Whether a pane was ever opened (the command started).
    ran: bool,
    /// Present until finishing takes it.
    log: Option<LogWriter>,
    counts: Arc<LogCounts>,
    /// Bytes handed to the log writer (tick side, for the 64 MiB cap).
    logged: u64,
    capped: bool,
    timer: Option<tokio::task::AbortHandle>,
    tree: Option<TreeRun>,
    /// Raised to cancel the tree preparation (its git step is killed).
    cancel: Arc<AtomicBool>,
    kill_started: bool,
    pub(super) finishing: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PaneSlot {
    session: String,
    pane_id: u64,
}

struct TreeRun {
    spec: RunTree,
    /// The command, resolved only after the checkout.
    argv: Vec<String>,
    env: Vec<(String, String)>,
    /// Build directory joined with the request's relative cwd.
    cwd: PathBuf,
    key: String,
    lock: Option<TreeLock>,
    before: Option<Snapshot>,
}

impl RunRegistry {
    pub(crate) fn new(dir: PathBuf) -> Self {
        RunRegistry {
            dir,
            default_session: loom_session::run::DEFAULT_RUN_SESSION.to_string(),
            keep_days: loom_session::run::DEFAULT_RUN_KEEP_DAYS,
            handle: Weak::new(),
            active: HashMap::new(),
            detached: HashMap::new(),
            tree_dirs: HashMap::new(),
            last_cleanup: None,
        }
    }

    /// Apply `[run]` (already validated by the config schema).
    pub(crate) fn configure(&mut self, session: &str, keep_days: u32) {
        if !session.is_empty() {
            self.default_session = session.to_string();
        }
        self.keep_days = keep_days.max(1);
    }

    /// Whether any run has not finished yet (keeps the server from idling
    /// out, also while a run has no pane).
    pub(crate) fn has_active(&self) -> bool {
        !self.active.is_empty()
    }

    /// Whether the tick must poll: some run has a live pane.
    pub(crate) fn needs_polling(&self) -> bool {
        self.active
            .values()
            .any(|run| run.pane.is_some() && !run.finishing)
    }

    /// Drop the `RunStart { wait }` / `RunWait` registrations of a client
    /// that went away. Its runs go on; their results stay readable.
    pub(crate) fn release_waits(&mut self, client_id: u64) {
        for run in self.active.values_mut() {
            run.waiters.retain(|&w| w != client_id);
        }
    }

    fn locks_dir(&self) -> PathBuf {
        self.dir.join("locks")
    }

    /// Startup: runs a previous server left unfinished become
    /// `ServerRestarted`; expired runs are deleted.
    pub(crate) fn startup_scan(&mut self) {
        for id in run_log::list_record_ids(&self.dir) {
            if self.active.contains_key(&id) {
                continue;
            }
            let path = run_log::record_path(&self.dir, &id);
            let Some((mut info, changed)) = run_log::read_record(&path) else {
                continue;
            };
            if info.state == RunState::Finished {
                continue;
            }
            let (bytes, lines) = run_log::count_log(&run_log::log_path(&self.dir, &id));
            info.state = RunState::Finished;
            info.reason = Some(RunEnd::ServerRestarted);
            info.output_bytes = bytes;
            info.output_lines = lines;
            if info.streams.is_some() {
                let size = |stream| {
                    std::fs::metadata(run_pipe::stream_path(&self.dir, &id, stream))
                        .map_or(0, |m| m.len())
                };
                info.streams = Some(RunStreams {
                    stdout_bytes: size(RunStream::Stdout),
                    stderr_bytes: size(RunStream::Stderr),
                });
            }
            if info.message.is_empty() {
                info.message = RESTARTED_MESSAGE.to_string();
            }
            match run_log::write_record(&self.dir, &info, &changed) {
                Ok(()) => log::info!("run {id}: marked ServerRestarted"),
                Err(e) => log::warn!("run {id}: cannot update record: {e}"),
            }
        }
        self.cleanup();
    }

    /// Delete the logs and records of runs older than `keep_days` (by file
    /// modification time), except active ones.
    fn cleanup(&mut self) {
        self.last_cleanup = Some(Instant::now());
        let keep = Duration::from_secs(u64::from(self.keep_days) * 24 * 60 * 60);
        let Some(cutoff) = SystemTime::now().checked_sub(keep) else {
            return;
        };
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.filter_map(|e| e.ok()) {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let stem = name.trim_start_matches('.');
            let Some(id) = stem
                .strip_suffix(".json.tmp")
                .or_else(|| stem.strip_suffix(".json"))
                .or_else(|| stem.strip_suffix(".txt"))
                .or_else(|| stem.strip_suffix(".out"))
                .or_else(|| stem.strip_suffix(".err"))
            else {
                continue;
            };
            if validate_run_id(id).is_err() || self.active.contains_key(id) {
                continue;
            }
            let expired = entry
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|t| t < cutoff);
            if expired && entry.file_type().is_ok_and(|t| t.is_file()) {
                match std::fs::remove_file(entry.path()) {
                    Ok(()) => log::debug!("run: removed expired {name}"),
                    Err(e) => log::warn!("run: cannot remove expired {name}: {e}"),
                }
            }
        }
    }

    fn maybe_cleanup(&mut self) {
        if self
            .last_cleanup
            .is_none_or(|t| t.elapsed() >= CLEANUP_INTERVAL)
        {
            self.cleanup();
        }
    }

    /// The current `RunInfo` of an active run (live output counts).
    fn live_info(run: &ActiveRun) -> RunInfo {
        let mut info = run.info.clone();
        info.output_bytes = run.counts.bytes();
        info.output_lines = run.counts.lines();
        if let Some(pipe) = &run.pipe {
            info.streams = Some(pipe.streams());
        }
        info
    }

    /// A pane of a run, wherever it is (its session, or detached).
    fn pane_mut<'a>(
        sessions: &'a mut HashMap<String, Session>,
        detached: &'a mut HashMap<u64, Pane>,
        slot: &PaneSlot,
    ) -> Option<&'a mut Pane> {
        if let Some(pane) = detached.get_mut(&slot.pane_id) {
            return Some(pane);
        }
        sessions
            .get_mut(&slot.session)
            .and_then(|s| s.panes.get_mut(&slot.pane_id))
    }
}

/// Send harvested text to the run's log, enforcing the 64 MiB cap.
fn feed_log(run: &mut ActiveRun, pane: &mut Pane, out: RunOutput) {
    if out.lost_lines > 0 {
        run.info.truncated = true;
    }
    if out.text.is_empty() || run.capped {
        return;
    }
    let Some(log) = run.log.as_mut() else {
        return;
    };
    let mut text = out.text;
    let room = RUN_LOG_MAX_BYTES.saturating_sub(run.logged);
    if text.len() as u64 > room {
        truncate_on_char_boundary(&mut text, room as usize);
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(LOG_CAP_MARK);
        run.capped = true;
        run.info.truncated = true;
        pane.stop_run_harvest();
    }
    run.logged += text.len() as u64;
    log.push(text);
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

fn cut(mut s: String, max: usize) -> String {
    truncate_on_char_boundary(&mut s, max);
    s
}

/// Wire size of a `RunInfo` inside a reply.
fn info_len(info: &RunInfo) -> usize {
    rmp_serde::to_vec(info).map_or(usize::MAX / 2, |v| v.len())
}

/// Wire size of a string inside a reply.
fn str_len(s: &str) -> usize {
    rmp_serde::to_vec(s).map_or(usize::MAX / 2, |v| v.len())
}

/// `RunFinished` within the frame budget: changed files are dropped from
/// the end until it fits.
fn finished_reply(info: RunInfo, mut changed_files: Vec<String>) -> ServerMessage {
    let mut size = ENVELOPE_BYTES + info_len(&info);
    let mut keep = 0;
    for path in &changed_files {
        let len = str_len(path);
        if size + len > RUN_FRAME_BUDGET {
            break;
        }
        size += len;
        keep += 1;
    }
    changed_files.truncate(keep);
    ServerMessage::RunFinished {
        info,
        changed_files,
    }
}

/// `RunInfo` of a request refused before it was registered.
fn refused_info(spec: &RunSpec, session: &str, message: String) -> RunInfo {
    RunInfo {
        id: String::new(),
        state: RunState::Finished,
        reason: Some(RunEnd::StartFailed),
        exit_code: None,
        command: command_preview(&spec.argv),
        cwd: cut(spec.cwd.clone().unwrap_or_default(), ECHO_MAX),
        session: cut(session.to_string(), ECHO_MAX),
        started_ms: now_ms(),
        duration_ms: Some(0),
        output_bytes: 0,
        output_lines: 0,
        truncated: false,
        message: cut(message, ECHO_MAX),
        streams: spec.is_pipe().then(RunStreams::default),
    }
}

/// What the first validation stage settled.
enum Plan {
    /// Start the command right away.
    Direct(RunCommand),
    /// Prepare the build directory first.
    Tree { key: String },
}

impl Server {
    pub(super) fn handle_run(
        &mut self,
        msg: ClientMessage,
        client_id: u64,
        responses: &mut Vec<ServerResponse>,
    ) {
        let first = responses.len();
        let result = match msg {
            ClientMessage::RunStart { spec, wait } => {
                self.run_start(spec, wait, client_id, responses);
                Ok(())
            }
            ClientMessage::RunQuery { id, limit } => self
                .run_query(id.as_deref(), limit)
                .map(|reply| responses.push(ServerResponse::SendToClient(client_id, reply))),
            ClientMessage::RunLogRead { id, range } => self
                .run_log_read(&id, range)
                .map(|reply| responses.push(ServerResponse::SendToClient(client_id, reply))),
            ClientMessage::RunStop { id } => self
                .run_stop(&id)
                .map(|reply| responses.push(ServerResponse::SendToClient(client_id, reply))),
            ClientMessage::RunWait { id } => self.run_wait(&id, client_id).map(|reply| {
                if let Some(reply) = reply {
                    responses.push(ServerResponse::SendToClient(client_id, reply));
                }
            }),
            ClientMessage::RunPipeRead {
                id,
                stream,
                offset,
                max_bytes,
            } => self
                .run_pipe_read(&id, stream, offset, max_bytes)
                .map(|reply| responses.push(ServerResponse::SendToClient(client_id, reply))),
            _ => Ok(()),
        };
        // `RunInfo` as this client decodes it.
        let peer_version = self.clients.get(&client_id).map_or(0, |c| c.peer_version);
        for response in &mut responses[first..] {
            if let ServerResponse::SendToClient(to, msg) = response
                && *to == client_id
            {
                let reply = std::mem::replace(msg, ServerMessage::ServerShutdown);
                *msg = run_pipe::reply_for(peer_version, reply);
            }
        }
        if let Err(message) = result {
            responses.push(ServerResponse::SendToClient(
                client_id,
                ServerMessage::Error {
                    message: format!("run: {message}"),
                },
            ));
        }
    }

    /// Send a run reply as the client decodes it (see
    /// [`run_pipe::reply_for`]).
    fn send_run_reply(&self, client_id: u64, reply: &ServerMessage) {
        let peer_version = self.clients.get(&client_id).map_or(0, |c| c.peer_version);
        self.send_to_client(client_id, &run_pipe::reply_for(peer_version, reply.clone()));
    }

    fn wake_tick(&self) {
        if let Some(notify) = &self.pty_notify {
            notify();
        }
    }

    // ── RunStart ────────────────────────────────────────────────────

    fn run_start(
        &mut self,
        spec: RunSpec,
        wait: bool,
        client_id: u64,
        responses: &mut Vec<ServerResponse>,
    ) {
        let session = if spec.session.is_empty() {
            self.runs.default_session.clone()
        } else {
            spec.session.clone()
        };
        let refuse = |responses: &mut Vec<ServerResponse>, message: String| {
            responses.push(ServerResponse::SendToClient(
                client_id,
                ServerMessage::RunFinished {
                    info: refused_info(&spec, &session, message),
                    changed_files: Vec::new(),
                },
            ));
        };

        let plan = match self.validate_start(&spec, &session) {
            Ok(plan) => plan,
            Err(message) => return refuse(responses, message),
        };

        let id = self.unused_run_id();
        self.runs.maybe_cleanup();
        if let Err(e) = run_log::create_dir_private(&self.runs.dir) {
            return refuse(
                responses,
                format!("cannot create {}: {e}", self.runs.dir.display()),
            );
        }
        let log_path = run_log::log_path(&self.runs.dir, &id);
        let log = match LogWriter::create(&log_path) {
            Ok(log) => log,
            Err(e) => {
                return refuse(
                    responses,
                    format!("cannot create {}: {e}", log_path.display()),
                );
            }
        };

        // A direct run's pane (or pipe process) starts before
        // registration: a spawn failure is then a plain refusal (no
        // RunStarted). The pipe watcher reports under the server lock, so
        // not before the run is registered.
        let (pane, pipe, cwd, state, tree) = match plan {
            Plan::Direct(command) => {
                let started = if spec.is_pipe() {
                    self.start_pipe(&id, &command)
                        .map(|pipe| (None, Some(pipe)))
                } else {
                    self.open_run_pane(&session, &command, responses)
                        .map(|pane_id| {
                            let slot = PaneSlot {
                                session: session.clone(),
                                pane_id,
                            };
                            (Some(slot), None)
                        })
                };
                match started {
                    Ok((pane, pipe)) => (
                        pane,
                        pipe,
                        command.cwd.display().to_string(),
                        RunState::Running,
                        None,
                    ),
                    Err(e) => {
                        let _ = log.close();
                        let _ = std::fs::remove_file(&log_path);
                        return refuse(responses, e);
                    }
                }
            }
            Plan::Tree { key } => {
                let spec_tree = spec.tree.clone().unwrap_or_else(|| RunTree {
                    repo: String::new(),
                    dir: String::new(),
                    commit: String::new(),
                });
                let cwd = run_tree::tree_cwd(
                    Path::new(&spec_tree.dir),
                    spec.cwd.as_deref().unwrap_or(""),
                );
                (
                    None,
                    None,
                    cwd.display().to_string(),
                    RunState::Preparing,
                    Some(TreeRun {
                        spec: spec_tree,
                        argv: spec.argv.clone(),
                        env: spec.env.clone(),
                        cwd,
                        key,
                        lock: None,
                        before: None,
                    }),
                )
            }
        };

        let info = RunInfo {
            id: id.clone(),
            state,
            reason: None,
            exit_code: None,
            command: command_preview(&spec.argv),
            cwd: cut(cwd, ECHO_MAX),
            // A pipe run has no pane, so no session.
            session: if spec.is_pipe() {
                String::new()
            } else {
                session.clone()
            },
            started_ms: now_ms(),
            duration_ms: None,
            output_bytes: 0,
            output_lines: 0,
            truncated: false,
            message: String::new(),
            streams: spec.is_pipe().then(RunStreams::default),
        };
        if let Err(e) = run_log::write_record(&self.runs.dir, &info, &[]) {
            log::warn!("run {id}: cannot write record: {e}");
        }
        log::info!("run {id}: started in session {session:?}: {}", info.command);
        let counts = log.counts();
        let ran = pane.is_some() || pipe.is_some();
        self.runs.active.insert(
            id.clone(),
            ActiveRun {
                info,
                started: Instant::now(),
                waiters: if wait { vec![client_id] } else { Vec::new() },
                pane,
                pipe,
                ran,
                log: Some(log),
                counts,
                logged: 0,
                capped: false,
                timer: None,
                tree,
                cancel: Arc::new(AtomicBool::new(false)),
                kill_started: false,
                finishing: false,
            },
        );
        responses.push(ServerResponse::SendToClient(
            client_id,
            ServerMessage::RunStarted { id: id.clone() },
        ));

        // The timeout counts from registration (it covers a stuck checkout).
        if let Some(ms) = spec.timeout_ms {
            let timer = self.arm_run_timer(&id, ms);
            if let Some(run) = self.runs.active.get_mut(&id) {
                run.timer = timer;
            }
        }

        if ran {
            self.wake_tick();
        } else {
            self.start_tree_preparation(&id);
        }
    }

    /// First validation stage (before registration).
    fn validate_start(&self, spec: &RunSpec, session: &str) -> Result<Plan, String> {
        loom_term::run::validate_argv_env(&spec.argv, &spec.env).map_err(|e| e.to_string())?;
        if let Some(ms) = spec.timeout_ms {
            validate_timeout_ms(ms)?;
        }
        loom_session::names::validate_name(session)
            .map_err(|e| format!("invalid session name {:?}: {e}", cut(session.into(), 80)))?;
        if session != self.runs.default_session && !self.sessions.contains_key(session) {
            return Err(format!("session {session:?} does not exist"));
        }
        match &spec.tree {
            None => {
                let cwd = match &spec.cwd {
                    Some(c) if !c.is_empty() => PathBuf::from(c),
                    _ => dirs::home_dir()
                        .ok_or("no working directory given and no home directory known")?,
                };
                loom_term::run::prepare_run_command(&spec.argv, &cwd, &spec.env)
                    .map(Plan::Direct)
                    .map_err(|e| e.to_string())
            }
            Some(tree) => {
                validate_commit_hex(&tree.commit)?;
                for (what, value) in [("repository", &tree.repo), ("build directory", &tree.dir)] {
                    if value.is_empty() || value.contains('\0') || value.starts_with('-') {
                        return Err(format!("invalid {what} path {:?}", cut(value.clone(), 200)));
                    }
                    if !Path::new(value).is_absolute() {
                        return Err(format!("{what} path {value:?} is not absolute"));
                    }
                }
                if !Path::new(&tree.repo).is_dir() {
                    return Err(format!("repository {:?} does not exist", tree.repo));
                }
                validate_tree_cwd(spec.cwd.as_deref().unwrap_or(""))?;
                let key = run_tree::dir_key(&tree.dir);
                if key == run_tree::dir_key(&tree.repo) {
                    return Err(format!(
                        "build directory {:?} is the repository itself",
                        tree.dir
                    ));
                }
                Ok(Plan::Tree { key })
            }
        }
    }

    fn unused_run_id(&self) -> String {
        loop {
            let id = new_run_id();
            if !self.runs.active.contains_key(&id)
                && !run_log::record_path(&self.runs.dir, &id).exists()
                && !run_log::log_path(&self.runs.dir, &id).exists()
            {
                return id;
            }
        }
    }

    /// Open a run pane in `session`; the default run session is created
    /// (ephemeral) when missing, any other must exist.
    fn open_run_pane(
        &mut self,
        session: &str,
        command: &RunCommand,
        responses: &mut Vec<ServerResponse>,
    ) -> Result<u64, String> {
        if !self.sessions.contains_key(session) {
            if session != self.runs.default_session {
                return Err(format!("session {session:?} does not exist"));
            }
            let mut created = Session::new(
                session,
                &self.default_shell,
                self.column_gap,
                self.terminal_colors.clone(),
            );
            created.column_sizing = self.column_sizing;
            created.pane_inset = self.pane_inset;
            created.pty_notify = self.pty_notify.clone();
            created.ephemeral = true;
            // Unlike every other session creation, `had_session` stays as
            // it is: a machine that only runs commands never idles out.
            self.sessions.insert(session.to_string(), created);
        }
        let Some(mut target) = self.sessions.remove(session) else {
            return Err(format!("session {session:?} does not exist"));
        };
        let result = target.create_run_pane(&mut self.next_pane_id, &mut self.clients, command);
        let result = match result {
            Ok(pane_id) => {
                Self::create_pane_and_sync_layout(
                    &mut target,
                    &mut self.clients,
                    session,
                    pane_id,
                    responses,
                );
                Ok(pane_id)
            }
            Err(e) => Err(format!("cannot start {}: {e:#}", command.program.display())),
        };
        self.sessions.insert(session.to_string(), target);
        result
    }

    fn arm_run_timer(&self, id: &str, ms: u64) -> Option<tokio::task::AbortHandle> {
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        let handle = self.runs.handle.clone();
        let id = id.to_string();
        let task = runtime.spawn(async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            if let Some(state) = handle.upgrade() {
                let mut server = state.lock().await;
                if server.request_end(&id, RunEnd::TimedOut, None) {
                    log::info!("run {id}: timed out after {ms} ms");
                }
            }
        });
        Some(task.abort_handle())
    }

    // ── Tree preparation ────────────────────────────────────────────

    /// Lock the build directory and start the git checkout on a thread.
    fn start_tree_preparation(&mut self, id: &str) {
        let locks_dir = self.runs.locks_dir();
        let Some(run) = self.runs.active.get_mut(id) else {
            return;
        };
        let Some(tree) = run.tree.as_mut() else {
            return;
        };
        let held_by = self.runs.tree_dirs.get(&tree.key).cloned();
        let lock = match held_by {
            Some(holder) => Err(LockError::Busy(Some(holder))),
            None => run_tree::acquire_lock(&run_tree::lock_path(&locks_dir, &tree.key), id),
        };
        let failure = match lock {
            Ok(lock) => {
                tree.lock = Some(lock);
                self.runs.tree_dirs.insert(tree.key.clone(), id.to_string());
                None
            }
            Err(LockError::Busy(holder)) => Some(match holder {
                Some(holder) => format!(
                    "build directory {} is in use by run {holder}",
                    tree.spec.dir
                ),
                None => format!("build directory {} is in use by another run", tree.spec.dir),
            }),
            Err(LockError::Io(e)) => Some(format!(
                "cannot lock build directory {}: {e}",
                tree.spec.dir
            )),
        };
        if let Some(message) = failure {
            self.fail_run(id, RunEnd::TreeFailed, message);
            return;
        }

        let tree_spec = tree.spec.clone();
        let cancel = run.cancel.clone();
        let sender = run.log.as_ref().and_then(LogWriter::sender);
        let handle = self.runs.handle.clone();
        let thread_id = id.to_string();
        let spawned = std::thread::Builder::new()
            .name("run-prepare".into())
            .spawn(move || {
                let result = {
                    let log = |line: String| {
                        if let Some(tx) = &sender {
                            let _ = tx.send(line);
                        }
                    };
                    run_tree::prepare(&tree_spec, &cancel, &log)
                };
                // The log sender must be gone before the lock is taken: a
                // shutdown holding the lock may be waiting for the writer.
                drop(sender);
                if let Some(state) = handle.upgrade() {
                    state.blocking_lock().run_prepared(&thread_id, result);
                }
            });
        if let Err(e) = spawned {
            self.fail_run(id, RunEnd::TreeFailed, format!("cannot start git: {e}"));
        }
    }

    /// Back from the preparation thread (under the server lock).
    fn run_prepared(&mut self, id: &str, result: Result<Option<Snapshot>, PrepareError>) {
        let shut_down = self.shut_down;
        let Some(run) = self.runs.active.get_mut(id) else {
            return;
        };
        if run.finishing {
            return;
        }
        // Stopped, timed out or shutting down meanwhile: no pane.
        if run.info.reason.is_some() || shut_down {
            if run.info.reason.is_none() {
                run.info.reason = Some(RunEnd::ServerRestarted);
                run.info.message = SHUTDOWN_MESSAGE.to_string();
            }
            self.begin_finishing(id);
            return;
        }
        let before = match result {
            Ok(before) => before,
            Err(PrepareError::Cancelled) => {
                self.fail_run(id, RunEnd::TreeFailed, "preparation cancelled".into());
                return;
            }
            Err(PrepareError::Failed(message)) => {
                self.fail_run(id, RunEnd::TreeFailed, message);
                return;
            }
        };
        let session = run.info.session.clone();
        let piped = run.info.streams.is_some();
        let Some(tree) = run.tree.as_mut() else {
            return;
        };
        tree.before = before;

        // Second validation stage: the build directory exists now.
        let command = match loom_term::run::prepare_run_command(&tree.argv, &tree.cwd, &tree.env) {
            Ok(command) => command,
            Err(e) => {
                self.fail_run(id, RunEnd::StartFailed, e.to_string());
                return;
            }
        };
        if piped {
            match self.start_pipe(id, &command) {
                Ok(pipe) => {
                    if let Some(run) = self.runs.active.get_mut(id) {
                        run.pipe = Some(pipe);
                        run.ran = true;
                        run.info.state = RunState::Running;
                    }
                }
                Err(message) => self.fail_run(id, RunEnd::StartFailed, message),
            }
            return;
        }
        let mut responses = Vec::new();
        match self.open_run_pane(&session, &command, &mut responses) {
            Ok(pane_id) => {
                if let Some(run) = self.runs.active.get_mut(id) {
                    run.pane = Some(PaneSlot { session, pane_id });
                    run.ran = true;
                    run.info.state = RunState::Running;
                }
                self.wake_tick();
            }
            Err(message) => self.fail_run(id, RunEnd::StartFailed, message),
        }
        self.dispatch_responses(responses);
    }

    /// End a run that never got (or no longer has) a pane with `reason`.
    fn fail_run(&mut self, id: &str, reason: RunEnd, message: String) {
        let Some(run) = self.runs.active.get_mut(id) else {
            return;
        };
        if run.info.reason.is_none() {
            run.info.reason = Some(reason);
            run.info.message = cut(message.clone(), ECHO_MAX);
            if let Some(log) = run.log.as_mut() {
                log.push(format!("{}{message}\n", run_tree::LOG_PREFIX));
            }
        }
        self.begin_finishing(id);
    }
}

impl Server {
    // ── RunQuery / RunLogRead / RunStop ─────────────────────────────

    fn run_query(&self, id: Option<&str>, limit: u32) -> Result<ServerMessage, String> {
        let mut runs: Vec<RunInfo> = match id {
            Some(id) => {
                validate_run_id(id)?;
                match self.runs.active.get(id) {
                    Some(run) => vec![RunRegistry::live_info(run)],
                    None => run_log::read_record(&run_log::record_path(&self.runs.dir, id))
                        .map(|(info, _)| info)
                        .into_iter()
                        .collect(),
                }
            }
            None => {
                let mut all: Vec<RunInfo> = self
                    .runs
                    .active
                    .values()
                    .map(RunRegistry::live_info)
                    .collect();
                for id in run_log::list_record_ids(&self.runs.dir) {
                    if self.runs.active.contains_key(&id) {
                        continue;
                    }
                    if let Some((info, _)) =
                        run_log::read_record(&run_log::record_path(&self.runs.dir, &id))
                    {
                        all.push(info);
                    }
                }
                all.sort_by(|a, b| (b.started_ms, &b.id).cmp(&(a.started_ms, &a.id)));
                let limit = match limit {
                    0 => DEFAULT_QUERY_LIMIT,
                    n => n.min(MAX_QUERY_LIMIT),
                };
                all.truncate(limit as usize);
                all
            }
        };
        // Newest first, cut to the frame budget.
        let mut size = ENVELOPE_BYTES;
        let mut keep = 0;
        for info in &runs {
            let len = info_len(info);
            if size + len > RUN_FRAME_BUDGET {
                break;
            }
            size += len;
            keep += 1;
        }
        runs.truncate(keep);
        Ok(ServerMessage::RunList { runs })
    }

    fn run_log_read(&self, id: &str, range: RunLogRange) -> Result<ServerMessage, String> {
        validate_run_id(id)?;
        let path = run_log::log_path(&self.runs.dir, id);
        let active = self.runs.active.get(id);
        if active.is_none() && !path.exists() {
            return Err(format!("no run {id}"));
        }
        if self.is_pipe_run(id) {
            return Err(format!(
                "run {id} ran with --pipe: its stdout and stderr are kept apart; \
                 read them with loomtty 0.5.0 or newer (loomtty runs log)"
            ));
        }
        let clamp = |max: u32| match max {
            0 => RUN_LOG_CHUNK_MAX,
            n => n.min(RUN_LOG_CHUNK_MAX),
        };
        let read = match range {
            RunLogRange::Bytes { offset, max_bytes } => {
                run_log::read_bytes(&path, offset, clamp(max_bytes))
            }
            RunLogRange::Tail { lines, max_bytes } => {
                let lines = if lines == 0 {
                    RUN_DEFAULT_TAIL_LINES
                } else {
                    lines
                };
                let max = clamp(max_bytes);
                run_log::read_tail(&path, lines, max).map(|mut chunk| {
                    // While the run is going, what the pane shows now (not
                    // in the log yet) is appended; nothing is written.
                    if let Some(screen) = active.and_then(|run| self.run_screen(run)) {
                        let file_len = chunk.data.len();
                        let mut data = std::mem::take(&mut chunk.data);
                        data.push_str(&screen);
                        let mut start = run_log::last_lines_start(&data, lines);
                        let over = (data.len() - start).saturating_sub(max as usize);
                        start += over;
                        while !data.is_char_boundary(start) {
                            start += 1;
                        }
                        chunk.offset += start.min(file_len) as u64;
                        chunk.data = data.split_off(start);
                    }
                    chunk
                })
            }
        };
        let chunk = read.map_err(|e| format!("cannot read the log of {id}: {e}"))?;
        Ok(ServerMessage::RunLogChunk {
            id: id.to_string(),
            offset: chunk.offset,
            next_offset: chunk.next_offset,
            data: chunk.data,
            eof: chunk.eof,
            running: active.is_some(),
        })
    }

    /// The visible screen of a run's pane, if it has one.
    fn run_screen(&self, run: &ActiveRun) -> Option<String> {
        let slot = run.pane.as_ref()?;
        let pane = match self.runs.detached.get(&slot.pane_id) {
            Some(pane) => pane,
            None => self.sessions.get(&slot.session)?.panes.get(&slot.pane_id)?,
        };
        Some(pane.run_screen_text())
    }

    fn run_stop(&mut self, id: &str) -> Result<ServerMessage, String> {
        validate_run_id(id)?;
        if !self.runs.active.contains_key(id) {
            if run_log::record_path(&self.runs.dir, id).exists() {
                return Ok(ServerMessage::RunStopReply {
                    id: id.to_string(),
                    stopped: false,
                });
            }
            return Err(format!("no run {id}"));
        }
        let stopped = self.request_end(id, RunEnd::Stopped, None);
        if stopped {
            log::info!("run {id}: stopped");
        }
        Ok(ServerMessage::RunStopReply {
            id: id.to_string(),
            stopped,
        })
    }

    /// `RunWait`: a run still going gets `client_id` as one more waiter
    /// (answered by [`complete_run`](Self::complete_run)); a finished
    /// run's `RunFinished` comes from its record right away.
    fn run_wait(&mut self, id: &str, client_id: u64) -> Result<Option<ServerMessage>, String> {
        validate_run_id(id)?;
        if let Some(run) = self.runs.active.get_mut(id) {
            if !run.waiters.contains(&client_id) {
                run.waiters.push(client_id);
            }
            return Ok(None);
        }
        match run_log::read_record(&run_log::record_path(&self.runs.dir, id)) {
            Some((info, changed)) => Ok(Some(finished_reply(info, changed))),
            None => Err(format!("no run {id}")),
        }
    }

    // ── Run panes ───────────────────────────────────────────────────

    /// Tick hook: advance every run pane (see the module docs).
    pub(crate) fn tick_runs(&mut self) {
        if self.runs.active.is_empty() {
            return;
        }
        let ids: Vec<String> = self.runs.active.keys().cloned().collect();
        let mut responses = Vec::new();
        for id in ids {
            self.poll_run(&id, &mut responses);
        }
        self.dispatch_responses(responses);
    }

    /// Feed a run pane's output to the log and act on its status: fix
    /// `Exited` once the child exited; once its output is complete (and a
    /// tree kill, if any, has finished) take the final text, remove the
    /// pane and start finishing.
    fn poll_run(&mut self, id: &str, responses: &mut Vec<ServerResponse>) {
        let RunRegistry {
            active, detached, ..
        } = &mut self.runs;
        let Some(run) = active.get_mut(id) else {
            return;
        };
        if run.finishing {
            return;
        }
        let Some(slot) = run.pane.clone() else {
            return;
        };
        let Some(pane) = RunRegistry::pane_mut(&mut self.sessions, detached, &slot) else {
            // Gone without going through a close hook: nothing to wait for.
            log::warn!("run {id}: pane {} vanished", slot.pane_id);
            run.info.reason.get_or_insert(RunEnd::PaneClosed);
            run.pane = None;
            self.begin_finishing(id);
            return;
        };
        pane.process_pty_output();
        let out = pane.take_run_output();
        feed_log(run, pane, out);
        let status = pane.run_status();
        if let Some(RunPaneStatus::Draining { exit_code } | RunPaneStatus::Done { exit_code }) =
            status
        {
            run.info.exit_code = Some(exit_code);
            if run.info.reason.is_none() {
                // A natural exit: final, whatever arrives later.
                run.info.reason = Some(RunEnd::Exited);
                if let Some(timer) = run.timer.take() {
                    timer.abort();
                }
            }
            if run.info.state == RunState::Running {
                run.info.state = RunState::Draining;
            }
        }
        let kill_done = !run.kill_started || pane.poll_kill_tree() != TreeKillStatus::InProgress;
        if !(matches!(status, Some(RunPaneStatus::Done { .. })) && kill_done) {
            return;
        }
        let rest = pane.finish_run_output();
        feed_log(run, pane, rest);
        let exit_code = run.info.exit_code;
        run.pane = None;

        if detached.remove(&slot.pane_id).is_none()
            && let Some(mut session) = self.sessions.remove(&slot.session)
        {
            session.close_pane(slot.pane_id, &mut self.clients);
            responses.push(ServerResponse::BroadcastToSession(
                slot.session.clone(),
                ServerMessage::PaneClosed {
                    pane_id: slot.pane_id,
                    exit_code,
                },
            ));
            Self::layout_changed(
                &mut session,
                &mut self.clients,
                &slot.session,
                true,
                responses,
            );
            self.sessions.insert(slot.session.clone(), session);
        }
        self.begin_finishing(id);
    }

    /// End a run early with `reason` (stop, timeout, external close,
    /// shutdown). The first reason wins, and a natural exit that already
    /// happened wins over all of them: the pane is looked at first.
    /// Returns whether this call decided the reason. The process tree is
    /// killed (or the tree preparation cancelled); the run then finishes
    /// through the usual path.
    fn request_end(&mut self, id: &str, reason: RunEnd, message: Option<String>) -> bool {
        let mut responses = Vec::new();
        self.poll_run(id, &mut responses);
        self.dispatch_responses(responses);

        let RunRegistry {
            active, detached, ..
        } = &mut self.runs;
        let Some(run) = active.get_mut(id) else {
            return false;
        };
        if run.finishing || run.info.reason.is_some() {
            return false;
        }
        // A pipe run whose program exited on its own ends as `Exited` once
        // its output is in.
        if run.pipe.as_ref().is_some_and(PipeProc::exited) {
            return false;
        }
        run.info.reason = Some(reason);
        if let Some(message) = message {
            run.info.message = cut(message, ECHO_MAX);
        }
        if let Some(timer) = run.timer.take() {
            timer.abort();
        }
        if let Some(pipe) = &run.pipe {
            // The watcher kills the tree and reports back.
            pipe.kill();
            run.kill_started = true;
            return true;
        }
        match run.pane.clone() {
            Some(slot) => {
                if let Some(pane) = RunRegistry::pane_mut(&mut self.sessions, detached, &slot) {
                    pane.begin_kill_tree();
                }
                run.kill_started = true;
                self.wake_tick();
            }
            // Preparing: the git step is killed; the preparation thread
            // reports back and the run finishes from there.
            None => run.cancel.store(true, Ordering::Release),
        }
        true
    }

    /// External close of a run pane (close-pane, kill-session, template
    /// overwrite): the pane leaves its session but stays with the run
    /// until its process tree is gone; the run ends as `PaneClosed` (or
    /// `Exited`, if the child had exited already). Returns whether
    /// `pane_id` was a run pane. The caller removes it from the layout.
    pub(super) fn detach_run_pane(&mut self, session: &str, pane_id: u64) -> bool {
        let Some(id) = self
            .runs
            .active
            .iter()
            .find(|(_, run)| {
                !run.finishing
                    && run
                        .pane
                        .as_ref()
                        .is_some_and(|s| s.session == session && s.pane_id == pane_id)
            })
            .map(|(id, _)| id.clone())
        else {
            return false;
        };
        let Some(pane) = self
            .sessions
            .get_mut(session)
            .and_then(|s| s.panes.remove(&pane_id))
        else {
            return false;
        };
        self.runs.detached.insert(pane_id, pane);
        if self.request_end(&id, RunEnd::PaneClosed, None) {
            log::info!("run {id}: pane {pane_id} closed");
        }
        true
    }

    /// [`detach_run_pane`](Self::detach_run_pane) for every run pane of a
    /// session about to be removed.
    pub(super) fn detach_run_panes_of_session(&mut self, session: &str) {
        let panes: Vec<u64> = self
            .runs
            .active
            .values()
            .filter_map(|run| run.pane.as_ref())
            .filter(|slot| slot.session == session)
            .map(|slot| slot.pane_id)
            .collect();
        for pane_id in panes {
            self.detach_run_pane(session, pane_id);
        }
    }

    // ── Finishing ───────────────────────────────────────────────────

    /// Start finishing a run whose pane is gone (or never opened); acts
    /// once. On a thread: the after-`git status` of a tree run, draining
    /// and joining the log writer, releasing the tree lock; then
    /// [`complete_run`](Self::complete_run) under the server lock.
    pub(super) fn begin_finishing(&mut self, id: &str) {
        let Some(run) = self.runs.active.get_mut(id) else {
            return;
        };
        if run.finishing {
            return;
        }
        run.finishing = true;
        if let Some(timer) = run.timer.take() {
            timer.abort();
        }
        run.cancel.store(true, Ordering::Release);
        let mut log = run.log.take();
        let ran = run.ran;
        let tree = run
            .tree
            .as_mut()
            .map(|t| (PathBuf::from(&t.spec.dir), t.before.take(), t.lock.take()));
        if ran && tree.is_some() {
            run.info.state = RunState::Finishing;
        }
        let handle = self.runs.handle.clone();
        let thread_id = id.to_string();
        let work = move || {
            let mut changed = Vec::new();
            let mut lock = None;
            if let Some((dir, before, tree_lock)) = tree {
                lock = tree_lock;
                if let (true, Some(before)) = (ran, before) {
                    let mut warn = |line: String| {
                        if let Some(log) = log.as_mut() {
                            log.push_blocking(line);
                        }
                    };
                    changed = run_tree::changed_files(&dir, &before, &mut warn);
                }
            }
            let counts = log.map_or((0, 0), LogWriter::close);
            // Released only now: the process tree is gone and git is done.
            drop(lock);
            match handle.upgrade() {
                Some(state) => state
                    .blocking_lock()
                    .complete_run(&thread_id, counts, changed),
                None => log::warn!("run {thread_id}: finished after the server went away"),
            }
        };
        if let Err(e) = std::thread::Builder::new()
            .name("run-finish".into())
            .spawn(work)
        {
            log::error!("run {id}: cannot start the finishing thread: {e}");
        }
    }

    /// The last step of every run (under the server lock): final record,
    /// `RunFinished` to every waiter, the run leaves the registry.
    fn complete_run(&mut self, id: &str, counts: (u64, u64), changed: Vec<String>) {
        let Some(mut run) = self.runs.active.remove(id) else {
            return;
        };
        if let Some(tree) = &run.tree
            && self.runs.tree_dirs.get(&tree.key).is_some_and(|h| h == id)
        {
            self.runs.tree_dirs.remove(&tree.key);
        }
        let info = &mut run.info;
        info.state = RunState::Finished;
        info.reason.get_or_insert(RunEnd::Exited);
        info.duration_ms = Some(millis(run.started.elapsed()));
        (info.output_bytes, info.output_lines) = counts;
        if let Err(e) = run_log::write_record(&self.runs.dir, info, &changed) {
            log::warn!("run {id}: cannot write record: {e}");
        }
        log::info!(
            "run {id}: finished ({:?}, exit {:?}, {} lines)",
            info.reason,
            info.exit_code,
            info.output_lines
        );
        let reply = finished_reply(run.info, changed);
        for waiter in run.waiters {
            self.send_run_reply(waiter, &reply);
        }
        // The idle check may be waiting for the last run to end.
        self.wake_tick();
    }

    /// Graceful shutdown: every run that is not finishing yet ends now
    /// (`ServerRestarted`): remaining output is taken, the log flushed and
    /// closed, the final record written, waiters answered.
    pub(crate) fn shutdown_runs(&mut self) {
        let ids: Vec<String> = self
            .runs
            .active
            .iter()
            .filter(|(_, run)| !run.finishing)
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            let RunRegistry {
                active, detached, ..
            } = &mut self.runs;
            let Some(mut run) = active.remove(&id) else {
                continue;
            };
            run.cancel.store(true, Ordering::Release);
            if let Some(timer) = run.timer.take() {
                timer.abort();
            }
            if let Some(slot) = run.pane.take()
                && let Some(pane) = RunRegistry::pane_mut(&mut self.sessions, detached, &slot)
            {
                pane.process_pty_output();
                let out = pane.take_run_output();
                feed_log(&mut run, pane, out);
                let rest = pane.finish_run_output();
                feed_log(&mut run, pane, rest);
            }
            if let Some(pipe) = run.pipe.take() {
                let (streams, capped) = pipe.shut_down();
                run.info.streams = Some(streams);
                run.info.truncated |= capped;
            }
            if run.info.reason.is_none() {
                run.info.reason = Some(RunEnd::ServerRestarted);
                run.info.message = SHUTDOWN_MESSAGE.to_string();
            }
            if let Some(tree) = &run.tree {
                self.runs.tree_dirs.remove(&tree.key);
            }
            let counts = run.log.take().map_or((0, 0), LogWriter::close);
            run.info.state = RunState::Finished;
            run.info.duration_ms = Some(millis(run.started.elapsed()));
            (run.info.output_bytes, run.info.output_lines) = counts;
            if let Err(e) = run_log::write_record(&self.runs.dir, &run.info, &[]) {
                log::warn!("run {id}: cannot write record: {e}");
            }
            let reply = finished_reply(run.info.clone(), Vec::new());
            for waiter in &run.waiters {
                self.send_run_reply(*waiter, &reply);
            }
        }
    }
}

#[cfg(test)]
#[path = "run_tests.rs"]
mod tests;
