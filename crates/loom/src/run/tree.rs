//! `loomtty run --tree`, caller side: snapshot the working tree as a
//! commit without touching the real index, branch or files, and push it
//! to each host. Uses the system `git` through [`std::process::Command`]
//! (never a shell).

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Untracked files larger than this are refused unless `--allow-large`.
pub(crate) const LARGE_FILE_BYTES: u64 = 50 * 1024 * 1024;

/// Ref namespace a tree is pushed to on the host's repository.
pub(crate) const RUN_REF_PREFIX: &str = "refs/loomtty/run/";

/// Tree name used when HEAD is detached.
pub(crate) const DETACHED_TREE_NAME: &str = "detached";

/// Identity and message of a snapshot commit, fixed so it works without
/// any user git config.
const SNAPSHOT_NAME: &str = "loomtty";
const SNAPSHOT_EMAIL: &str = "loomtty@localhost";
const SNAPSHOT_MESSAGE: &str = "loomtty run snapshot";

/// Run `git -C <dir> <args>` with `envs` added; return trimmed stdout, or
/// git's stderr as the error.
fn git<I, S>(dir: &Path, args: I, envs: &[(&str, &OsStr)]) -> Result<String, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let args: Vec<std::ffi::OsString> = args.into_iter().map(|a| a.as_ref().to_owned()).collect();
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        .args(&args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let shown = args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ");
    let out = cmd.output().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            "git is not installed or not in PATH (--tree needs it)".to_string()
        } else {
            format!("cannot run git {shown}: {e}")
        }
    })?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stderr = stderr.trim();
        return Err(if stderr.is_empty() {
            format!("git {shown} failed ({})", out.status)
        } else {
            format!("git {shown} failed: {stderr}")
        });
    }
    String::from_utf8(out.stdout)
        .map(|s| s.trim_end_matches(['\n', '\r']).to_string())
        .map_err(|_| format!("git {shown} printed non-UTF-8 output"))
}

/// Raw stdout of a `git` command (for `-z` output), or the error.
fn git_raw(dir: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("cannot run git {}: {e}", args.join(" ")))?;
    if !out.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(out.stdout)
}

/// NUL-separated paths from `git ... -z`.
fn split_z(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|&b| b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| String::from_utf8_lossy(p).into_owned())
        .collect()
}

/// The repository the caller stands in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RepoInfo {
    /// The working tree's root.
    pub root: PathBuf,
    /// The current directory relative to `root`, `/`-separated, without a
    /// trailing `/` (empty at the root).
    pub prefix: String,
    /// The current branch's short name (`None` when HEAD is detached).
    pub branch: Option<String>,
}

/// Find the repository around `cwd`.
pub(crate) fn inspect(cwd: &Path) -> Result<RepoInfo, String> {
    let top = git(cwd, ["rev-parse", "--show-toplevel"], &[])
        .map_err(|e| format!("--tree needs a git repository: {e}"))?;
    let prefix = git(cwd, ["rev-parse", "--show-prefix"], &[])?;
    let branch = git(cwd, ["symbolic-ref", "--quiet", "--short", "HEAD"], &[]).ok();
    Ok(RepoInfo {
        root: PathBuf::from(top),
        prefix: prefix.trim_end_matches('/').to_string(),
        branch: branch.filter(|b| !b.is_empty()),
    })
}

/// `--repo` default: the repository root's directory name.
pub(crate) fn default_repo_name(root: &Path) -> Option<String> {
    root.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
}

/// `--name` default: the branch with `/` replaced by `-`, or `detached`.
/// The result still has to pass the tree-name check; it is never
/// rewritten beyond that.
pub(crate) fn default_tree_name(branch: Option<&str>) -> String {
    match branch {
        Some(b) => b.replace('/', "-"),
        None => DETACHED_TREE_NAME.to_string(),
    }
}

/// The commit to send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Snapshot {
    /// Full commit id.
    pub commit: String,
    /// True when the working tree matched HEAD and HEAD itself is sent.
    pub is_head: bool,
}

/// A temporary index file, removed (with its lock file) when dropped.
struct TempIndex(PathBuf);

impl TempIndex {
    fn new() -> TempIndex {
        let mut bytes = [0u8; 8];
        let _ = getrandom::fill(&mut bytes);
        let suffix: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        TempIndex(
            std::env::temp_dir().join(format!("loomtty-run-index-{}-{suffix}", std::process::id())),
        )
    }
}

impl Drop for TempIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let mut lock = self.0.clone().into_os_string();
        lock.push(".lock");
        let _ = std::fs::remove_file(PathBuf::from(lock));
    }
}

/// Check the repository at `root` and turn its working tree (tracked
/// changes plus untracked, non-ignored files) into a commit whose parent
/// is HEAD. All checks run before any object is written. The real index,
/// the branch and the working files are left as they are.
pub(crate) fn snapshot(root: &Path, allow_large: bool) -> Result<Snapshot, String> {
    snapshot_with(root, allow_large, &TempIndex::new().0)
}

/// [`snapshot`] with the temporary index at `temp` (tests check that it
/// is gone afterwards).
fn snapshot_with(root: &Path, allow_large: bool, temp: &Path) -> Result<Snapshot, String> {
    let head = git(
        root,
        ["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
        &[],
    )
    .map_err(|_| {
        "this repository has no commit yet (unborn HEAD); --tree sends a snapshot on top \
             of HEAD, so commit once first"
            .to_string()
    })?;
    loom_session::run::validate_commit_hex(&head)
        .map_err(|e| format!("unexpected HEAD id {head:?}: {e}"))?;

    let conflicts = split_z(&git_raw(root, &["ls-files", "--unmerged", "-z"])?);
    if !conflicts.is_empty() {
        let mut paths: Vec<String> = conflicts
            .iter()
            // `<mode> <object> <stage>\t<path>`
            .filter_map(|l| l.split_once('\t').map(|(_, p)| p.to_string()))
            .collect();
        paths.dedup();
        return Err(format!(
            "unresolved merge conflicts in {}; resolve them before --tree",
            paths.join(", ")
        ));
    }

    let untracked = split_z(&git_raw(
        root,
        &["ls-files", "--others", "--exclude-standard", "-z"],
    )?);
    let large: Vec<(String, u64)> = untracked
        .into_iter()
        .filter_map(|p| {
            let meta = std::fs::symlink_metadata(root.join(&p)).ok()?;
            (meta.is_file() && meta.len() > LARGE_FILE_BYTES).then_some((p, meta.len()))
        })
        .collect();
    if !large.is_empty() && !allow_large {
        let list = large
            .iter()
            .map(|(p, n)| format!("{p} ({} MiB)", n / (1024 * 1024)))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "untracked files over {} MiB would be sent: {list}; add them to .gitignore, \
             or pass --allow-large to send them",
            LARGE_FILE_BYTES / (1024 * 1024)
        ));
    }

    // Work on a copy of the real index (`--git-path` finds it in a linked
    // worktree too), so `add -A` starts from its stat cache and the real
    // one is never written.
    let index = git(root, ["rev-parse", "--git-path", "index"], &[])?;
    let index = {
        let p = PathBuf::from(index);
        if p.is_absolute() { p } else { root.join(p) }
    };
    let result = (|| {
        if index.exists() {
            std::fs::copy(&index, temp)
                .map_err(|e| format!("cannot copy the index to {}: {e}", temp.display()))?;
        }
        let env: [(&str, &OsStr); 1] = [("GIT_INDEX_FILE", temp.as_os_str())];
        git(root, ["add", "--all"], &env)?;
        let tree = git(root, ["write-tree"], &env)?;
        let head_tree = git(root, ["rev-parse", "HEAD^{tree}"], &[])?;
        if tree == head_tree {
            return Ok(Snapshot {
                commit: head.clone(),
                is_head: true,
            });
        }
        let ident: [(&str, &OsStr); 4] = [
            ("GIT_AUTHOR_NAME", OsStr::new(SNAPSHOT_NAME)),
            ("GIT_AUTHOR_EMAIL", OsStr::new(SNAPSHOT_EMAIL)),
            ("GIT_COMMITTER_NAME", OsStr::new(SNAPSHOT_NAME)),
            ("GIT_COMMITTER_EMAIL", OsStr::new(SNAPSHOT_EMAIL)),
        ];
        let commit = git(
            root,
            [
                "commit-tree",
                "--no-gpg-sign",
                "-p",
                head.as_str(),
                "-m",
                SNAPSHOT_MESSAGE,
                tree.as_str(),
            ],
            &ident,
        )?;
        loom_session::run::validate_commit_hex(&commit)
            .map_err(|e| format!("unexpected commit id {commit:?}: {e}"))?;
        Ok(Snapshot {
            commit,
            is_head: false,
        })
    })();
    let _ = std::fs::remove_file(temp);
    let mut lock = temp.as_os_str().to_owned();
    lock.push(".lock");
    let _ = std::fs::remove_file(PathBuf::from(lock));
    result
}

/// What `git push` delivers a tree with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Push {
    /// The ssh destination (`[user@]host`).
    pub ssh_host: String,
    pub ssh_port: u16,
    /// The host's repository path (`[remote.hosts.repos.<name>] repo`).
    pub repo: String,
    pub commit: String,
    pub tree: String,
}

impl Push {
    /// The ssh command git runs for the push. It goes in `GIT_SSH_COMMAND`
    /// on the git child: that wins over a `GIT_SSH_COMMAND` the caller
    /// exported, which `core.sshCommand` would lose to.
    fn ssh_command(&self) -> String {
        format!(
            "ssh -p {} -o BatchMode=yes -o ConnectTimeout=10 \
             -o StrictHostKeyChecking=accept-new -o ServerAliveInterval=30 \
             -o ServerAliveCountMax=3",
            self.ssh_port
        )
    }

    /// The address: always scp-style (`host:path`), since the `ssh://`
    /// form gives a Windows host a path with a leading `/` before the
    /// drive letter.
    fn remote(&self) -> String {
        format!("{}:{}", self.ssh_host, self.repo)
    }

    /// `git push` of the snapshot from the repository at `root` to
    /// `remote`. Settings a user config could turn on are pinned off:
    /// recursing into submodules would push the user's own submodule
    /// commits to their upstream, and tags or signing have no place here.
    fn command(&self, root: &Path, remote: &str) -> Command {
        let mut cmd = Command::new("git");
        cmd.arg("-C")
            .arg(root)
            .args([
                "-c",
                "push.followTags=false",
                "push",
                "--force",
                // Not a publish: the user's pre-push hooks are not for this.
                "--no-verify",
                "--no-recurse-submodules",
                "--no-signed",
                "--quiet",
                remote,
            ])
            .arg(format!("{}:{RUN_REF_PREFIX}{}", self.commit, self.tree))
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_SSH_COMMAND", self.ssh_command())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    /// Push from the repository at `root`.
    pub(crate) fn run(&self, root: &Path) -> Result<(), String> {
        run_push(self.command(root, &self.remote()))
    }
}

fn run_push(mut cmd: Command) -> Result<(), String> {
    let out = cmd
        .output()
        .map_err(|e| format!("cannot run git push: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stderr = stderr.trim();
    Err(if stderr.is_empty() {
        format!("git push failed ({})", out.status)
    } else {
        format!("git push failed:\n{stderr}")
    })
}

/// `RunTree.dir`: `<builds>/<tree>` with forward slashes.
pub(crate) fn build_dir(builds: &str, tree: &str) -> String {
    let builds = builds.replace('\\', "/");
    let builds = builds.trim_end_matches('/');
    format!("{builds}/{tree}")
}

#[cfg(test)]
mod tests {
    use super::*;

    // Merges also require an identity, even when they end in a conflict.
    fn test_git(dir: &Path) -> Command {
        let mut command = Command::new("git");
        command
            .arg("-C")
            .arg(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid");
        command
    }

    fn g(dir: &Path, args: &[&str]) -> String {
        let out = test_git(dir).args(args).output().expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// A throwaway repository with one commit: `a.txt`, `sub/b.txt` and a
    /// `.gitignore` for `*.log`.
    fn repo() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("proj");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        g(&root, &["init", "-q", "-b", "main"]);
        g(&root, &["config", "core.autocrlf", "false"]);
        g(&root, &["config", "commit.gpgsign", "false"]);
        std::fs::write(root.join("a.txt"), "a\n").unwrap();
        std::fs::write(root.join("sub/b.txt"), "b\n").unwrap();
        std::fs::write(root.join(".gitignore"), "*.log\n").unwrap();
        g(&root, &["add", "-A"]);
        g(&root, &["commit", "-q", "-m", "init"]);
        (dir, root)
    }

    /// Bytes of every file under `dir` except the `.git` directory or file,
    /// plus the real index, to prove a snapshot changed nothing.
    fn fingerprint(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        fn walk(dir: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
            let mut entries: Vec<_> = std::fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().path())
                .collect();
            entries.sort();
            for p in entries {
                if p.file_name().is_some_and(|n| n == ".git") {
                    continue;
                }
                if p.is_dir() {
                    walk(&p, out);
                } else {
                    out.push((p.clone(), std::fs::read(&p).unwrap()));
                }
            }
        }
        let mut out = Vec::new();
        walk(root, &mut out);
        let index = PathBuf::from(g(root, &["rev-parse", "--git-path", "index"]));
        let index = if index.is_absolute() {
            index
        } else {
            root.join(index)
        };
        out.push((index.clone(), std::fs::read(&index).unwrap()));
        out.push(("HEAD".into(), g(root, &["rev-parse", "HEAD"]).into_bytes()));
        out.push((
            "branch".into(),
            g(root, &["symbolic-ref", "-q", "HEAD"]).into_bytes(),
        ));
        out
    }

    fn files_in(root: &Path, commit: &str) -> Vec<String> {
        g(root, &["ls-tree", "-r", "--name-only", commit])
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn temp_path(dir: &Path) -> PathBuf {
        dir.join("snapshot-index")
    }

    #[test]
    fn clean_tree_uses_head() {
        let (dir, root) = repo();
        let before = fingerprint(&root);
        let temp = temp_path(dir.path());
        let snap = snapshot_with(&root, false, &temp).unwrap();
        assert!(snap.is_head);
        assert_eq!(snap.commit, g(&root, &["rev-parse", "HEAD"]));
        assert_eq!(fingerprint(&root), before);
        assert!(!temp.exists());
    }

    #[test]
    fn dirty_and_untracked_files_are_in_the_snapshot_and_nothing_else_changes() {
        let (dir, root) = repo();
        std::fs::write(root.join("a.txt"), "changed\n").unwrap();
        std::fs::write(root.join("sub/new.txt"), "new\n").unwrap();
        std::fs::write(root.join("debug.log"), "ignored\n").unwrap();
        // A staged change the real index must keep exactly as it is.
        std::fs::write(root.join("staged.txt"), "s\n").unwrap();
        g(&root, &["add", "staged.txt"]);
        let before = fingerprint(&root);
        let temp = temp_path(dir.path());
        let snap = snapshot_with(&root, false, &temp).unwrap();
        assert!(!snap.is_head);
        assert_eq!(fingerprint(&root), before, "working tree or index changed");
        assert!(!temp.exists(), "temporary index left behind");

        let files = files_in(&root, &snap.commit);
        assert!(files.contains(&"sub/new.txt".to_string()), "{files:?}");
        assert!(files.contains(&"staged.txt".to_string()), "{files:?}");
        assert!(!files.contains(&"debug.log".to_string()), "{files:?}");
        assert_eq!(
            g(&root, &["show", &format!("{}:a.txt", snap.commit)]),
            "changed"
        );
        // Parent is HEAD; identity fixed.
        assert_eq!(
            g(&root, &["rev-parse", &format!("{}^", snap.commit)]),
            g(&root, &["rev-parse", "HEAD"])
        );
        assert_eq!(
            g(&root, &["log", "-1", "--format=%an <%ae>|%s", &snap.commit]),
            "loomtty <loomtty@localhost>|loomtty run snapshot"
        );
        // Still dirty in the real index: the snapshot did not stage a.txt.
        assert!(g(&root, &["diff", "--name-only"]).contains("a.txt"));
    }

    #[test]
    fn linked_worktree_snapshots_its_own_tree() {
        let (dir, root) = repo();
        let wt = dir.path().join("wt");
        g(
            &root,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feat/x",
                wt.to_str().unwrap(),
            ],
        );
        std::fs::write(wt.join("a.txt"), "in worktree\n").unwrap();
        std::fs::write(wt.join("wt-only.txt"), "w\n").unwrap();
        let main_before = fingerprint(&root);
        let wt_before = fingerprint(&wt);
        let temp = temp_path(dir.path());
        let snap = snapshot_with(&wt, false, &temp).unwrap();
        assert_eq!(fingerprint(&root), main_before);
        assert_eq!(fingerprint(&wt), wt_before);
        assert!(!temp.exists());
        assert!(files_in(&wt, &snap.commit).contains(&"wt-only.txt".to_string()));
        assert_eq!(
            g(&wt, &["show", &format!("{}:a.txt", snap.commit)]),
            "in worktree"
        );
        let info = inspect(&wt).unwrap();
        assert_eq!(info.branch.as_deref(), Some("feat/x"));
        assert_eq!(default_tree_name(info.branch.as_deref()), "feat-x");
    }

    #[test]
    fn conflicts_are_refused_before_anything_is_written() {
        let (dir, root) = repo();
        g(&root, &["checkout", "-q", "-b", "other"]);
        std::fs::write(root.join("a.txt"), "other\n").unwrap();
        g(&root, &["commit", "-q", "-am", "other"]);
        g(&root, &["checkout", "-q", "main"]);
        std::fs::write(root.join("a.txt"), "main\n").unwrap();
        g(&root, &["commit", "-q", "-am", "main"]);
        let out = test_git(&root)
            .args(["merge", "-q", "other"])
            .output()
            .unwrap();
        assert!(
            !out.status.success() && !g(&root, &["ls-files", "--unmerged"]).is_empty(),
            "expected a merge conflict: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let temp = temp_path(dir.path());
        let err = snapshot_with(&root, false, &temp).unwrap_err();
        assert!(err.contains("unresolved merge conflicts in a.txt"), "{err}");
        assert!(!temp.exists());
    }

    #[test]
    fn large_untracked_files_are_refused_unless_allowed() {
        let (dir, root) = repo();
        let big = root.join("big.bin");
        let f = std::fs::File::create(&big).unwrap();
        f.set_len(LARGE_FILE_BYTES + 1).unwrap();
        drop(f);
        // An ignored large file does not count.
        let ignored = std::fs::File::create(root.join("huge.log")).unwrap();
        ignored.set_len(LARGE_FILE_BYTES + 1).unwrap();
        drop(ignored);
        let before = fingerprint(&root);
        let temp = temp_path(dir.path());
        let err = snapshot_with(&root, false, &temp).unwrap_err();
        assert!(err.contains("big.bin (50 MiB)"), "{err}");
        assert!(!err.contains("huge.log"), "{err}");
        assert!(err.contains("--allow-large"), "{err}");
        assert!(!temp.exists());
        // Refused before any object was written: nothing changed.
        assert_eq!(fingerprint(&root), before);

        let snap = snapshot_with(&root, true, &temp).unwrap();
        assert!(files_in(&root, &snap.commit).contains(&"big.bin".to_string()));
        assert!(!temp.exists());
    }

    #[test]
    fn unborn_head_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("empty");
        std::fs::create_dir_all(&root).unwrap();
        g(&root, &["init", "-q"]);
        std::fs::write(root.join("x.txt"), "x").unwrap();
        let err = snapshot_with(&root, false, &temp_path(dir.path())).unwrap_err();
        assert!(err.contains("unborn HEAD"), "{err}");
    }

    #[test]
    fn temp_index_guard_removes_its_files() {
        let t = TempIndex::new();
        let path = t.0.clone();
        std::fs::write(&path, b"x").unwrap();
        let mut lock = path.clone().into_os_string();
        lock.push(".lock");
        std::fs::write(PathBuf::from(&lock), b"x").unwrap();
        drop(t);
        assert!(!path.exists());
        assert!(!PathBuf::from(lock).exists());
    }

    #[test]
    fn inspect_finds_root_prefix_and_branch() {
        let (_dir, root) = repo();
        let info = inspect(&root.join("sub")).unwrap();
        assert_eq!(
            std::fs::canonicalize(&info.root).unwrap(),
            std::fs::canonicalize(&root).unwrap()
        );
        assert_eq!(info.prefix, "sub");
        assert_eq!(info.branch.as_deref(), Some("main"));
        assert_eq!(inspect(&root).unwrap().prefix, "");
        assert_eq!(default_repo_name(&root).as_deref(), Some("proj"));

        let head = g(&root, &["rev-parse", "HEAD"]);
        g(&root, &["checkout", "-q", "--detach", &head]);
        let info = inspect(&root).unwrap();
        assert_eq!(info.branch, None);
        assert_eq!(default_tree_name(None), "detached");
    }

    #[test]
    fn tree_names_derive_from_branches() {
        assert_eq!(default_tree_name(Some("main")), "main");
        assert_eq!(default_tree_name(Some("feat/run-tree")), "feat-run-tree");
        assert_eq!(default_tree_name(Some("a/b/c")), "a-b-c");
        // Not rewritten beyond `/`: an invalid result is refused later.
        assert_eq!(default_tree_name(Some("x..y")), "x..y");
        assert!(loom_session::run::validate_tree_name(&default_tree_name(Some("x..y"))).is_err());
    }

    fn sample_push() -> Push {
        Push {
            ssh_host: "me@build".into(),
            ssh_port: 2222,
            repo: "G:/code/proj".into(),
            commit: "a".repeat(40),
            tree: "main".into(),
        }
    }

    #[test]
    fn push_uses_an_scp_style_address_and_keepalive() {
        let push = sample_push();
        let cmd = push.command(Path::new("proj"), &push.remote());
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(&args[..2], ["-C", "proj"]);
        let push_at = args.iter().position(|a| a == "push").unwrap();
        assert_eq!(
            &args[push_at..push_at + 5],
            [
                "push",
                "--force",
                "--no-verify",
                "--no-recurse-submodules",
                "--no-signed"
            ]
        );
        assert!(args.contains(&"push.followTags=false".to_string()));
        let n = args.len();
        assert_eq!(args[n - 2], "me@build:G:/code/proj");
        assert_eq!(
            args[n - 1],
            format!("{}:refs/loomtty/run/main", "a".repeat(40))
        );
        assert!(!args.iter().any(|a| a.starts_with("ssh://")));
        // The ssh command goes in GIT_SSH_COMMAND on the child, so the
        // caller's own GIT_SSH_COMMAND cannot replace port and options.
        let ssh = cmd
            .get_envs()
            .find(|(k, _)| *k == "GIT_SSH_COMMAND")
            .and_then(|(_, v)| v)
            .expect("GIT_SSH_COMMAND set")
            .to_string_lossy()
            .into_owned();
        assert!(ssh.starts_with("ssh -p 2222 -o BatchMode=yes"), "{ssh}");
        assert!(ssh.contains("ServerAliveInterval=30"));
        assert!(ssh.contains("ServerAliveCountMax=3"));
        assert!(ssh.contains("StrictHostKeyChecking=accept-new"));
    }

    #[test]
    fn push_delivers_to_a_local_bare_repository() {
        // `git push` to a plain path exercises the same command without ssh.
        let (dir, root) = repo();
        let bare = dir.path().join("remote.git");
        g(
            dir.path(),
            &["init", "-q", "--bare", bare.to_str().unwrap()],
        );
        std::fs::write(root.join("a.txt"), "pushed\n").unwrap();
        let snap = snapshot_with(&root, false, &temp_path(dir.path())).unwrap();
        let push = Push {
            commit: snap.commit.clone(),
            ..sample_push()
        };
        run_push(push.command(&root, bare.to_str().unwrap())).unwrap();
        assert_eq!(
            g(&bare, &["rev-parse", "refs/loomtty/run/main"]),
            snap.commit
        );
    }

    #[test]
    fn push_never_pushes_the_users_submodule_commits() {
        let (dir, root) = repo();
        // A submodule whose upstream is a local bare repository.
        let upstream_src = dir.path().join("lib-src");
        std::fs::create_dir_all(&upstream_src).unwrap();
        g(&upstream_src, &["init", "-q", "-b", "main"]);
        g(&upstream_src, &["config", "commit.gpgsign", "false"]);
        std::fs::write(upstream_src.join("lib.txt"), "lib\n").unwrap();
        g(&upstream_src, &["add", "-A"]);
        g(&upstream_src, &["commit", "-q", "-m", "lib"]);
        let upstream = dir.path().join("lib.git");
        g(
            dir.path(),
            &[
                "clone",
                "-q",
                "--bare",
                upstream_src.to_str().unwrap(),
                upstream.to_str().unwrap(),
            ],
        );
        let published = g(&upstream, &["rev-parse", "refs/heads/main"]);
        g(
            &root,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                upstream.to_str().unwrap(),
                "lib",
            ],
        );
        g(&root, &["commit", "-q", "-m", "add lib"]);
        // An unpushed commit inside the submodule, and a config that asks
        // git to push submodules along.
        let lib = root.join("lib");
        g(&lib, &["config", "commit.gpgsign", "false"]);
        std::fs::write(lib.join("lib.txt"), "local\n").unwrap();
        g(&lib, &["commit", "-q", "-am", "local only"]);
        g(&root, &["config", "submodule.recurse", "true"]);
        g(&root, &["config", "push.recurseSubmodules", "on-demand"]);

        let bare = dir.path().join("remote.git");
        g(
            dir.path(),
            &["init", "-q", "--bare", bare.to_str().unwrap()],
        );
        let snap = snapshot_with(&root, false, &temp_path(dir.path())).unwrap();
        let push = Push {
            commit: snap.commit.clone(),
            ..sample_push()
        };
        let mut cmd = push.command(&root, bare.to_str().unwrap());
        // Local file transport, which the submodule push would use.
        cmd.env("GIT_ALLOW_PROTOCOL", "file");
        run_push(cmd).unwrap();
        assert_eq!(
            g(&bare, &["rev-parse", "refs/loomtty/run/main"]),
            snap.commit
        );
        assert_eq!(
            g(&upstream, &["rev-parse", "refs/heads/main"]),
            published,
            "the submodule's upstream was pushed to"
        );
    }

    #[test]
    fn build_dirs_use_forward_slashes() {
        assert_eq!(build_dir("D:\\builds\\proj", "main"), "D:/builds/proj/main");
        assert_eq!(build_dir("/srv/builds/", "feat-x"), "/srv/builds/feat-x");
    }
}
