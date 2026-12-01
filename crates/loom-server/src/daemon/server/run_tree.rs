//! `loomtty run --tree`, server half: the build-directory lock, the git
//! checkout before the command and the change report after it.
//!
//! Every git call here runs on a run's own thread, never under the server
//! lock, and can be cancelled: the waiting loop ends git and the processes
//! it started when the run's cancel flag is raised.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use loom_protocol::message::RunTree;
use loom_session::run::{RUN_CHANGED_FILES_MAX, RUN_CHANGED_FILES_MAX_BYTES, validate_run_id};
use loom_term::run::ChildTree;

use super::run_log::{create_dir_private, open_private};

/// Cap on each `git status` (before and after the command).
pub(super) const STATUS_TIMEOUT: Duration = Duration::from_secs(30);
/// How often a waiting git call checks for exit and cancellation.
const GIT_POLL: Duration = Duration::from_millis(20);
/// Prefix of every line the tree steps write to the run log.
pub(super) const LOG_PREFIX: &str = "[loomtty] ";

// ── Lock ────────────────────────────────────────────────────────────

/// Stable key of a build directory: the absolute path with `.` and `..`
/// resolved lexically, `/` separators, no trailing separator, and lower
/// case on Windows (paths there compare case-insensitively).
pub(super) fn dir_key(dir: &str) -> String {
    let path = std::path::absolute(dir).unwrap_or_else(|_| PathBuf::from(dir));
    let mut parts: Vec<String> = Vec::new();
    let mut prefix = String::new();
    for component in path.components() {
        match component {
            Component::Prefix(p) => prefix = p.as_os_str().to_string_lossy().into_owned(),
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => {
                parts.pop();
            }
            Component::Normal(part) => parts.push(part.to_string_lossy().into_owned()),
        }
    }
    let key = format!("{}/{}", prefix.replace('\\', "/"), parts.join("/"));
    if cfg!(windows) {
        key.to_lowercase()
    } else {
        key
    }
}

/// 64-bit FNV-1a, for lock file names.
fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Lock file of a build directory (by its [`dir_key`]).
pub(super) fn lock_path(locks_dir: &Path, key: &str) -> PathBuf {
    locks_dir.join(format!("{:016x}.lock", fnv1a64(key.as_bytes())))
}

/// An OS lock on a build directory's lock file, released on drop (also
/// when the server dies).
#[derive(Debug)]
pub(super) struct TreeLock {
    file: fs::File,
}

impl Drop for TreeLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

#[derive(Debug)]
pub(super) enum LockError {
    /// Another run holds it; its id, if known.
    Busy(Option<String>),
    Io(io::Error),
}

/// The file naming a lock's holder (`<lock>.owner`). Kept apart from the
/// lock file itself because a locked file cannot be read on Windows.
fn owner_path(lock: &Path) -> PathBuf {
    let mut name = lock.as_os_str().to_owned();
    name.push(".owner");
    PathBuf::from(name)
}

/// Lock `path` for run `id`. The lock file is opened without truncating
/// it; a failed attempt reads the holder's id from the owner file, which
/// only the new holder rewrites, after it got the lock.
pub(super) fn acquire_lock(path: &Path, id: &str) -> Result<TreeLock, LockError> {
    if let Some(parent) = path.parent() {
        create_dir_private(parent).map_err(LockError::Io)?;
    }
    let file = open_private(path, false).map_err(LockError::Io)?;
    match file.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => {
            let holder = fs::read_to_string(owner_path(path)).ok().and_then(|text| {
                let holder = text.trim();
                validate_run_id(holder).ok().map(|()| holder.to_string())
            });
            return Err(LockError::Busy(holder));
        }
        Err(fs::TryLockError::Error(e)) => return Err(LockError::Io(e)),
    }
    let mut owner = open_private(&owner_path(path), true).map_err(LockError::Io)?;
    owner.write_all(id.as_bytes()).map_err(LockError::Io)?;
    Ok(TreeLock { file })
}

// ── git ─────────────────────────────────────────────────────────────

struct GitOutput {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

#[derive(Debug)]
enum GitError {
    Cancelled,
    TimedOut,
    Io(io::Error),
}

/// How long the output pipes are still read after git exited. A process
/// git left behind (a hook's background job) can hold them open for good.
const PIPE_DRAIN: Duration = Duration::from_secs(2);

/// Variables that point git at a repository, index or object store and
/// would override `-C <dir>`: a server started from inside a git hook
/// carries them.
const GIT_REPO_ENV: [&str; 8] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_PREFIX",
    "GIT_NAMESPACE",
];

fn git_command(args: &[&OsStr]) -> Command {
    let mut cmd = Command::new("git");
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("GIT_TERMINAL_PROMPT", "0");
    for name in GIT_REPO_ENV {
        cmd.env_remove(name);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Run `git <args>` to completion. Polls for exit; when `cancel` is raised
/// or `timeout` passes, ends git together with every process it started
/// (`git worktree add` checks out in a child, hooks are children too) and
/// waits until they are gone.
fn git(
    args: &[&OsStr],
    cancel: &AtomicBool,
    timeout: Option<Duration>,
) -> Result<GitOutput, GitError> {
    let mut child = ChildTree::spawn(&mut git_command(args)).map_err(GitError::Io)?;
    let stdout = child.child_mut().stdout.take().map(PipeReader::spawn);
    let stderr = child.child_mut().stderr.take().map(PipeReader::spawn);
    let deadline = timeout.map(|t| Instant::now() + t);
    let outcome = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {}
            Err(e) => break Err(GitError::Io(e)),
        }
        let stop = if cancel.load(Ordering::Acquire) {
            Some(GitError::Cancelled)
        } else if deadline.is_some_and(|d| Instant::now() >= d) {
            Some(GitError::TimedOut)
        } else {
            None
        };
        if let Some(reason) = stop {
            child.kill_tree();
            break Err(reason);
        }
        std::thread::sleep(GIT_POLL);
    };
    let status = outcome?;
    // The pipes close as git exits unless something it left behind still
    // holds them: wait a little, then go on with what was read.
    let drain_until = Instant::now() + PIPE_DRAIN;
    while ![&stdout, &stderr]
        .iter()
        .all(|r| r.as_ref().is_none_or(PipeReader::done))
        && Instant::now() < drain_until
        && !cancel.load(Ordering::Acquire)
    {
        std::thread::sleep(GIT_POLL);
    }
    Ok(GitOutput {
        status,
        stdout: stdout.map(|r| r.take()).unwrap_or_default(),
        stderr: stderr.map(|r| r.take()).unwrap_or_default(),
    })
}

/// Reads a pipe to its end on a thread of its own; what was read so far
/// can be taken at any time.
struct PipeReader {
    data: Arc<Mutex<Vec<u8>>>,
    done: Arc<AtomicBool>,
}

impl PipeReader {
    fn spawn<R: Read + Send + 'static>(mut pipe: R) -> PipeReader {
        let data = Arc::new(Mutex::new(Vec::new()));
        let done = Arc::new(AtomicBool::new(false));
        let (data_in, done_in) = (data.clone(), done.clone());
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match pipe.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => data_in
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .extend_from_slice(&buf[..n]),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
            done_in.store(true, Ordering::Release);
        });
        PipeReader { data, done }
    }

    fn done(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }

    fn take(self) -> Vec<u8> {
        std::mem::take(&mut *self.data.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

fn show_args(args: &[&OsStr]) -> String {
    args.iter()
        .map(|a| {
            let a = a.to_string_lossy();
            if a.is_empty() || a.contains([' ', '\t', '"']) {
                format!("{a:?}")
            } else {
                a.into_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Write a git command and its output to the run log, each line prefixed.
fn log_git(log: &dyn Fn(String), args: &[&OsStr], output: Option<&GitOutput>) {
    log(format!("{LOG_PREFIX}$ git {}\n", show_args(args)));
    if let Some(output) = output {
        for stream in [&output.stdout, &output.stderr] {
            for line in String::from_utf8_lossy(stream).lines() {
                let line = line.trim_end_matches('\r');
                if !line.is_empty() {
                    log(format!("{LOG_PREFIX}{line}\n"));
                }
            }
        }
    }
}

/// Why preparing a tree stopped.
#[derive(Debug)]
pub(super) enum PrepareError {
    /// The run was stopped (or timed out) meanwhile.
    Cancelled,
    /// A step failed; the message says which and why.
    Failed(String),
}

/// One logged git step that must succeed.
fn step(
    args: &[&OsStr],
    what: &str,
    cancel: &AtomicBool,
    log: &dyn Fn(String),
) -> Result<GitOutput, PrepareError> {
    match git(args, cancel, None) {
        Ok(output) => {
            log_git(log, args, Some(&output));
            if output.status.success() {
                Ok(output)
            } else {
                let stderr = String::from_utf8_lossy(&output.stderr);
                let detail = stderr.lines().rev().find(|l| !l.trim().is_empty());
                Err(PrepareError::Failed(match detail {
                    Some(d) => format!("{what} failed: {}", d.trim()),
                    None => format!("{what} failed ({})", output.status),
                }))
            }
        }
        Err(GitError::Cancelled) => {
            log_git(log, args, None);
            Err(PrepareError::Cancelled)
        }
        Err(GitError::TimedOut) => Err(PrepareError::Failed(format!("{what} timed out"))),
        Err(GitError::Io(e)) => Err(PrepareError::Failed(format!("cannot run git: {e}"))),
    }
}

/// The git common directory of the repository or worktree at `path`,
/// canonicalized.
fn common_dir(path: &Path, cancel: &AtomicBool) -> Result<PathBuf, PrepareError> {
    let args: [&OsStr; 4] = [
        OsStr::new("-C"),
        path.as_os_str(),
        OsStr::new("rev-parse"),
        OsStr::new("--git-common-dir"),
    ];
    let output = match git(&args, cancel, None) {
        Ok(o) if o.status.success() => o,
        Ok(_) => {
            return Err(PrepareError::Failed(format!(
                "{} is not a git working tree",
                path.display()
            )));
        }
        Err(GitError::Cancelled) => return Err(PrepareError::Cancelled),
        Err(e) => return Err(PrepareError::Failed(format!("cannot run git: {e:?}"))),
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let raw = PathBuf::from(text.trim());
    let full = if raw.is_absolute() {
        raw
    } else {
        path.join(raw)
    };
    fs::canonicalize(&full)
        .map_err(|e| PrepareError::Failed(format!("cannot resolve {}: {e}", full.display())))
}

/// Bring the build directory `tree.dir` to `tree.commit`, then take the
/// `git status` snapshot the change report compares against.
///
/// 1. `git -C <repo> worktree prune` (a build directory deleted by hand
///    is forgotten);
/// 2. no directory: `git -C <repo> worktree add --detach -- <dir> <commit>`;
///    and mark it as a build directory (see [`BUILD_DIR_MARKER`]);
/// 3. a directory whose `.git` is a regular file (a worktree), whose git
///    common directory is the repository's and that carries the marker:
///    `checkout --detach --force <commit>`;
/// 4. anything else fails without touching the directory.
///
/// Returns the snapshot, or `None` (with a warning in the log) when
/// `git status` failed: the run then reports no changed files.
pub(super) fn prepare(
    tree: &RunTree,
    cancel: &AtomicBool,
    log: &dyn Fn(String),
) -> Result<Option<Snapshot>, PrepareError> {
    let repo = Path::new(&tree.repo);
    let dir = Path::new(&tree.dir);
    let commit = OsStr::new(&tree.commit);
    let dash_c = OsStr::new("-C");

    step(
        &[
            dash_c,
            repo.as_os_str(),
            OsStr::new("worktree"),
            OsStr::new("prune"),
        ],
        "git worktree prune",
        cancel,
        log,
    )?;
    match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let added = step(
                &[
                    dash_c,
                    repo.as_os_str(),
                    OsStr::new("worktree"),
                    OsStr::new("add"),
                    OsStr::new("--detach"),
                    OsStr::new("--"),
                    dir.as_os_str(),
                    commit,
                ],
                "git worktree add",
                cancel,
                log,
            );
            // The directory did not exist and the lock is held: a worktree
            // there now is this run's, even when the add was cut short.
            let marked = if dir.join(".git").is_file() {
                mark_build_dir(dir)
            } else {
                Ok(())
            };
            added?;
            marked?;
        }
        Err(e) => {
            return Err(PrepareError::Failed(format!(
                "cannot inspect build directory {}: {e}",
                dir.display()
            )));
        }
        Ok(meta) if !meta.is_dir() => {
            return Err(PrepareError::Failed(format!(
                "build directory {} exists and is not a directory",
                dir.display()
            )));
        }
        Ok(_) => {
            check_worktree_of(dir, repo, cancel)?;
            step(
                &[
                    dash_c,
                    dir.as_os_str(),
                    OsStr::new("checkout"),
                    OsStr::new("--detach"),
                    OsStr::new("--force"),
                    commit,
                    OsStr::new("--"),
                ],
                "git checkout",
                cancel,
                log,
            )?;
        }
    }
    if cancel.load(Ordering::Acquire) {
        return Err(PrepareError::Cancelled);
    }
    match snapshot(dir, cancel) {
        Ok(s) => Ok(Some(s)),
        Err(GitError::Cancelled) => Err(PrepareError::Cancelled),
        Err(e) => {
            log(format!(
                "{LOG_PREFIX}warning: git status before the command failed ({}); changed files will not be reported\n",
                describe(&e)
            ));
            Ok(None)
        }
    }
}

/// Name of the file in a build directory's git directory that says
/// loomtty created it.
const BUILD_DIR_MARKER: &str = "loomtty-run";

/// The git directory of the worktree at `dir`, from its `.git` file
/// (`gitdir: <path>`, absolute or relative to `dir`).
fn worktree_git_dir(dir: &Path) -> io::Result<PathBuf> {
    let text = fs::read_to_string(dir.join(".git"))?;
    let path = text
        .lines()
        .next()
        .and_then(|l| l.strip_prefix("gitdir:"))
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .ok_or_else(|| io::Error::other("no gitdir line in .git"))?;
    Ok(dir.join(path))
}

/// Mark a worktree this run created as a loomtty build directory.
fn mark_build_dir(dir: &Path) -> Result<(), PrepareError> {
    worktree_git_dir(dir)
        .and_then(|git_dir| {
            fs::write(
                git_dir.join(BUILD_DIR_MARKER),
                "created by loomtty run --tree\n",
            )
        })
        .map_err(|e| {
            PrepareError::Failed(format!(
                "cannot mark build directory {}: {e}",
                dir.display()
            ))
        })
}

/// Refuse anything but a build directory loomtty created from `repo`:
/// `.git` must be a regular file (a repository's own `.git` is a
/// directory), the git common directories must match, and the worktree
/// must carry loomtty's marker (a worktree the user made by hand does not).
fn check_worktree_of(dir: &Path, repo: &Path, cancel: &AtomicBool) -> Result<(), PrepareError> {
    let dot_git = dir.join(".git");
    match fs::symlink_metadata(&dot_git) {
        Ok(meta) if meta.is_file() => {}
        Ok(meta) if meta.is_dir() => {
            return Err(PrepareError::Failed(format!(
                "build directory {} is a git repository of its own, not a worktree of {}; left untouched",
                dir.display(),
                repo.display()
            )));
        }
        _ => {
            return Err(PrepareError::Failed(format!(
                "build directory {} exists but is not a git worktree; left untouched (remove it or pick another tree name)",
                dir.display()
            )));
        }
    }
    let ours = common_dir(dir, cancel)?;
    let theirs = common_dir(repo, cancel)?;
    if ours != theirs {
        return Err(PrepareError::Failed(format!(
            "build directory {} is a worktree of another repository ({}), not of {}; left untouched",
            dir.display(),
            ours.display(),
            repo.display()
        )));
    }
    let marked =
        worktree_git_dir(dir).is_ok_and(|git_dir| git_dir.join(BUILD_DIR_MARKER).is_file());
    if !marked {
        return Err(PrepareError::Failed(format!(
            "build directory {} is a worktree of {} that loomtty did not create; left untouched (remove it or pick another tree name)",
            dir.display(),
            repo.display()
        )));
    }
    Ok(())
}

fn describe(e: &GitError) -> String {
    match e {
        GitError::Cancelled => "cancelled".into(),
        GitError::TimedOut => format!("no answer within {}s", STATUS_TIMEOUT.as_secs()),
        GitError::Io(e) => e.to_string(),
    }
}

// ── Change report ───────────────────────────────────────────────────

/// One `git status` entry: its status code and the file's size and
/// modification time (so a file that was already modified and is modified
/// again still counts as changed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Entry {
    status: String,
    size: Option<u64>,
    modified: Option<SystemTime>,
}

/// `git status --porcelain -z` of a build directory, by path.
pub(super) type Snapshot = BTreeMap<String, Entry>;

fn snapshot(dir: &Path, cancel: &AtomicBool) -> Result<Snapshot, GitError> {
    let args: [&OsStr; 5] = [
        OsStr::new("-C"),
        dir.as_os_str(),
        OsStr::new("status"),
        OsStr::new("--porcelain"),
        OsStr::new("-z"),
    ];
    let output = git(&args, cancel, Some(STATUS_TIMEOUT))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(GitError::Io(io::Error::other(
            stderr
                .trim()
                .lines()
                .last()
                .unwrap_or("git status failed")
                .to_string(),
        )));
    }
    Ok(parse_status(&output.stdout, dir))
}

/// Parse `git status --porcelain -z`: `XY <path>` records separated by
/// NUL; a rename or copy is followed by one more field (the old path).
fn parse_status(raw: &[u8], dir: &Path) -> Snapshot {
    let mut entries = Snapshot::new();
    let mut fields = raw.split(|&b| b == 0).filter(|f| !f.is_empty());
    while let Some(record) = fields.next() {
        if record.len() < 4 {
            continue;
        }
        let status = String::from_utf8_lossy(&record[..2]).into_owned();
        let path = String::from_utf8_lossy(&record[3..]).into_owned();
        if matches!(record[0], b'R' | b'C') {
            fields.next();
        }
        let meta = fs::symlink_metadata(dir.join(&path)).ok();
        entries.insert(
            path,
            Entry {
                status,
                size: meta.as_ref().map(|m| m.len()),
                modified: meta.and_then(|m| m.modified().ok()),
            },
        );
    }
    entries
}

/// Paths whose `git status` entry is new or different after the command,
/// sorted, at most [`RUN_CHANGED_FILES_MAX`] entries and
/// [`RUN_CHANGED_FILES_MAX_BYTES`] bytes. A failed or slow `git status`
/// writes a warning to the log and reports nothing.
pub(super) fn changed_files(
    dir: &Path,
    before: &Snapshot,
    log: &mut dyn FnMut(String),
) -> Vec<String> {
    let never = AtomicBool::new(false);
    let after = match snapshot(dir, &never) {
        Ok(after) => after,
        Err(e) => {
            log(format!(
                "{LOG_PREFIX}warning: git status after the command failed ({}); changed files are not reported\n",
                describe(&e)
            ));
            return Vec::new();
        }
    };
    diff(before, &after)
}

fn diff(before: &Snapshot, after: &Snapshot) -> Vec<String> {
    let mut out = Vec::new();
    let mut bytes = 0;
    for (path, entry) in after {
        if before.get(path) == Some(entry) {
            continue;
        }
        if out.len() >= RUN_CHANGED_FILES_MAX || bytes + path.len() > RUN_CHANGED_FILES_MAX_BYTES {
            break;
        }
        bytes += path.len();
        out.push(path.clone());
    }
    out
}

/// `dir` joined with a validated relative `cwd` (either separator).
pub(super) fn tree_cwd(dir: &Path, cwd: &str) -> PathBuf {
    let mut out = dir.to_path_buf();
    for part in cwd.split(['/', '\\']) {
        if !part.is_empty() && part != "." {
            out.push(part);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn os_args(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn dir_key_normalises_spelling() {
        let base = std::env::temp_dir();
        let a = dir_key(&base.join("builds").join("x").to_string_lossy());
        let b = dir_key(&format!(
            "{}/builds/./y/../x/",
            base.to_string_lossy().replace('\\', "/")
        ));
        assert_eq!(a, b);
        assert_ne!(a, dir_key(&base.join("builds").join("y").to_string_lossy()));
        assert_eq!(lock_path(Path::new("l"), &a), lock_path(Path::new("l"), &b));
    }

    #[test]
    fn parse_status_handles_renames_and_spaces() {
        let raw = b" M src/a.rs\0R  new name.txt\0old name.txt\0?? dir/\0";
        let s = parse_status(raw, Path::new("."));
        let keys: Vec<&str> = s.keys().map(String::as_str).collect();
        assert_eq!(keys, ["dir/", "new name.txt", "src/a.rs"]);
        assert_eq!(s["src/a.rs"].status, " M");
        assert_eq!(s["new name.txt"].status, "R ");
    }

    #[test]
    fn diff_reports_new_and_changed_entries_only() {
        let entry = |status: &str, size| Entry {
            status: status.into(),
            size: Some(size),
            modified: None,
        };
        let before = Snapshot::from([
            ("same".to_string(), entry(" M", 1)),
            ("again".to_string(), entry(" M", 1)),
            ("gone".to_string(), entry("??", 1)),
        ]);
        let after = Snapshot::from([
            ("same".to_string(), entry(" M", 1)),
            ("again".to_string(), entry(" M", 2)),
            ("new".to_string(), entry("??", 1)),
        ]);
        assert_eq!(diff(&before, &after), ["again", "new"]);
    }

    #[test]
    fn diff_respects_count_and_byte_limits() {
        let after: Snapshot = (0..500)
            .map(|i| {
                (
                    format!("f{i:04}"),
                    Entry {
                        status: "??".into(),
                        size: None,
                        modified: None,
                    },
                )
            })
            .collect();
        assert_eq!(diff(&Snapshot::new(), &after).len(), RUN_CHANGED_FILES_MAX);
        let long: Snapshot = (0..10)
            .map(|i| {
                (
                    format!("{i}{}", "x".repeat(20_000)),
                    Entry {
                        status: "??".into(),
                        size: None,
                        modified: None,
                    },
                )
            })
            .collect();
        let out = diff(&Snapshot::new(), &long);
        assert!(out.iter().map(String::len).sum::<usize>() <= RUN_CHANGED_FILES_MAX_BYTES);
        assert_eq!(out.len(), 3);
    }

    #[test]
    fn tree_cwd_joins_either_separator() {
        let base = Path::new("base");
        assert_eq!(tree_cwd(base, ""), base);
        assert_eq!(tree_cwd(base, "."), base);
        assert_eq!(
            tree_cwd(base, r"a\b/./c"),
            base.join("a").join("b").join("c")
        );
    }

    #[test]
    fn lock_is_exclusive_and_names_its_holder() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("locks").join("x.lock");
        let held = acquire_lock(&path, "aaaaaaaaaaaa").unwrap();
        match acquire_lock(&path, "bbbbbbbbbbbb") {
            Err(LockError::Busy(Some(holder))) => assert_eq!(holder, "aaaaaaaaaaaa"),
            other => panic!("expected busy, got {other:?}"),
        }
        // The failed attempt did not wipe the holder's id.
        assert_eq!(
            fs::read_to_string(owner_path(&path)).unwrap(),
            "aaaaaaaaaaaa"
        );
        drop(held);
        let again = acquire_lock(&path, "bbbbbbbbbbbb").unwrap();
        assert_eq!(
            fs::read_to_string(owner_path(&path)).unwrap(),
            "bbbbbbbbbbbb"
        );
        drop(again);
    }

    #[test]
    fn git_ignores_repository_variables_of_the_server() {
        let args = os_args(&["status"]);
        let refs: Vec<&OsStr> = args.iter().map(OsString::as_os_str).collect();
        let cmd = git_command(&refs);
        let removed: Vec<&OsStr> = cmd
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .map(|(name, _)| name)
            .collect();
        for name in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_COMMON_DIR",
        ] {
            assert!(removed.contains(&OsStr::new(name)), "{name} is passed on");
        }
    }

    #[test]
    fn git_helper_reports_exit_and_cancel() {
        let never = AtomicBool::new(false);
        let args = os_args(&["--version"]);
        let refs: Vec<&OsStr> = args.iter().map(OsString::as_os_str).collect();
        let out = git(&refs, &never, None).expect("git runs");
        assert!(out.status.success());
        assert!(String::from_utf8_lossy(&out.stdout).starts_with("git version"));
        let cancelled = AtomicBool::new(true);
        assert!(matches!(
            git(&refs, &cancelled, None),
            Err(GitError::Cancelled) | Ok(_)
        ));
    }
}
