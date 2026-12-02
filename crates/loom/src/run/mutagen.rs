//! `run --on HOST` in a directory a Mutagen session syncs to HOST: the
//! remote working directory is derived from the current one, and the
//! session is flushed before the run starts.
//!
//! Only sessions with one `local` end and one `ssh` end count. No
//! `mutagen` binary, no daemon or no session: nothing happens and `run`
//! behaves as without Mutagen.

use crate::rpc::SshTarget;
use serde_json::Value;
use std::process::Stdio;
use std::time::Duration;

/// Bound for `mutagen sync list` (it answers at once or not at all).
const LIST_TIMEOUT: Duration = Duration::from_secs(10);
/// Bound for `mutagen sync flush`.
const FLUSH_TIMEOUT: Duration = Duration::from_secs(120);

/// A host name and port as `ssh -G` resolves them.
pub(crate) type HostPort = (String, u16);

/// A session's `ssh` end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Remote {
    pub host: String,
    pub user: Option<String>,
    pub port: Option<u16>,
    pub path: String,
}

impl Remote {
    /// The ssh destination: `[user@]host`.
    fn destination(&self) -> String {
        match &self.user {
            Some(user) => format!("{user}@{}", self.host),
            None => self.host.clone(),
        }
    }
}

/// A session with one local and one ssh end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Session {
    pub identifier: String,
    pub name: String,
    pub local_path: String,
    pub remote: Remote,
    pub paused: bool,
    pub conflicts: usize,
}

impl Session {
    /// The name, or the identifier of an unnamed session.
    pub(crate) fn label(&self) -> &str {
        if self.name.is_empty() {
            &self.identifier
        } else {
            &self.name
        }
    }
}

/// What a host's run syncs before it starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Sync {
    pub session: Session,
    /// The remote directory derived from the current one (no `--cwd`).
    pub derived_cwd: Option<String>,
}

/// The sessions in `mutagen sync list --template '{{json .}}'` output
/// that have one local and one ssh end. Anything else is left out.
pub(crate) fn parse_sessions(json: &str) -> Vec<Session> {
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(json) else {
        return Vec::new();
    };
    items.iter().filter_map(parse_session).collect()
}

fn parse_session(v: &Value) -> Option<Session> {
    let text = |v: &Value, key: &str| v.get(key).and_then(Value::as_str).map(str::to_string);
    let (alpha, beta) = (v.get("alpha")?, v.get("beta")?);
    fn protocol(end: &Value) -> Option<&str> {
        end.get("protocol").and_then(Value::as_str)
    }
    let (local, remote) = match (protocol(alpha)?, protocol(beta)?) {
        ("local", "ssh") => (alpha, beta),
        ("ssh", "local") => (beta, alpha),
        _ => return None,
    };
    let remote = Remote {
        host: text(remote, "host").filter(|h| !h.is_empty())?,
        user: text(remote, "user").filter(|u| !u.is_empty()),
        port: remote
            .get("port")
            .and_then(Value::as_u64)
            .and_then(|p| u16::try_from(p).ok())
            .filter(|&p| p != 0),
        path: text(remote, "path")?,
    };
    Some(Session {
        identifier: text(v, "identifier").filter(|i| !i.is_empty())?,
        name: text(v, "name").unwrap_or_default(),
        local_path: text(local, "path")?,
        remote,
        paused: v.get("paused").and_then(Value::as_bool).unwrap_or(false),
        conflicts: v
            .get("conflicts")
            .and_then(Value::as_array)
            .map_or(0, Vec::len),
    })
}

fn has_drive(path: &str) -> bool {
    let b = path.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

/// `/` separators and no trailing `/` (a bare `/` or `C:/` keeps it).
fn normalize(path: &str) -> String {
    let path = path.replace('\\', "/");
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() && path.starts_with('/') {
        "/".to_string()
    } else if trimmed.len() == 2 && has_drive(trimmed) {
        format!("{trimmed}/")
    } else {
        trimmed.to_string()
    }
}

/// `/x` or `C:/x` (Mutagen also takes paths relative to the home
/// directory, which cannot be mapped).
fn is_absolute(path: &str) -> bool {
    path.starts_with('/') || (has_drive(path) && matches!(path.as_bytes().get(2), Some(b'/')))
}

/// The part of `path` below `root` (`""` for the root itself), matching
/// whole components; paths with a drive letter compare without case. Both
/// are [`normalize`]d.
fn below<'a>(path: &'a str, root: &str) -> Option<&'a str> {
    let head = path.get(..root.len())?;
    let same = if has_drive(root) {
        head.eq_ignore_ascii_case(root)
    } else {
        head == root
    };
    if !same {
        return None;
    }
    let rest = &path[root.len()..];
    if rest.is_empty() || root.ends_with('/') {
        Some(rest)
    } else {
        rest.strip_prefix('/')
    }
}

fn join(root: &str, rest: &str) -> String {
    if rest.is_empty() {
        root.to_string()
    } else if root.ends_with('/') {
        format!("{root}{rest}")
    } else {
        format!("{root}/{rest}")
    }
}

/// Whether a session's ssh end is the loomtty host `target`: the same
/// name, the same host without `user@`, or the same `hostname` and `port`
/// in `ssh -G` (`resolve`, called only when the names differ).
fn same_host(
    remote: &Remote,
    target: &SshTarget,
    resolve: &mut impl FnMut(&str, Option<u16>) -> Option<HostPort>,
) -> bool {
    let bare = target
        .host
        .rsplit_once('@')
        .map_or(target.host.as_str(), |(_, h)| h);
    if remote.host == target.name || remote.host == bare {
        return true;
    }
    match (
        resolve(&remote.destination(), remote.port),
        resolve(&target.host, Some(target.ssh_port)),
    ) {
        (Some(a), Some(b)) => a.0.eq_ignore_ascii_case(&b.0) && a.1 == b.1,
        _ => false,
    }
}

/// The session a run on `target` syncs. With `cwd_arg` (`--cwd`) it is
/// the session whose remote root holds that directory; without, the one
/// whose local root holds `local_cwd`, and the remote directory is
/// derived from it. Several matches: the longest root wins.
pub(crate) fn find(
    sessions: &[Session],
    target: &SshTarget,
    local_cwd: &str,
    cwd_arg: Option<&str>,
    resolve: &mut impl FnMut(&str, Option<u16>) -> Option<HostPort>,
) -> Option<Sync> {
    // (root length, session, derived directory)
    let mut candidates: Vec<(usize, &Session, Option<String>)> = Vec::new();
    for s in sessions
        .iter()
        .filter(|s| is_absolute(&normalize(&s.remote.path)))
    {
        let remote_root = normalize(&s.remote.path);
        match cwd_arg {
            Some(dir) => {
                if below(&normalize(dir), &remote_root).is_some() {
                    candidates.push((remote_root.len(), s, None));
                }
            }
            None => {
                let local_root = normalize(&s.local_path);
                if let Some(rest) = below(&normalize(local_cwd), &local_root) {
                    candidates.push((local_root.len(), s, Some(join(&remote_root, rest))));
                }
            }
        }
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    candidates
        .into_iter()
        .find(|(_, s, _)| same_host(&s.remote, target, resolve))
        .map(|(_, s, derived_cwd)| Sync {
            session: s.clone(),
            derived_cwd,
        })
}

/// What to print once the flush is done, or why the run must not start.
/// `flush` is `mutagen sync flush` ([`flush`] outside tests); `conflicts`
/// counts the session's conflicts after it ([`conflicts`]; `None` = the
/// count from before). With `pipe` the `synced` line is left out: stderr
/// is the program's.
pub(crate) async fn sync_before_run(
    label: &str,
    sync: &Sync,
    pipe: bool,
    flush: impl AsyncFnOnce(&str) -> Result<(), String>,
    conflicts: impl AsyncFnOnce(&str) -> Option<usize>,
) -> Result<Vec<String>, String> {
    let name = sync.session.label();
    if sync.session.paused {
        return Err(format!(
            "mutagen session {name} is paused: resume it (mutagen sync resume {name}) \
             or pass --no-sync to run without syncing"
        ));
    }
    if let Err(e) = flush(&sync.session.identifier).await {
        return Err(format!(
            "mutagen sync flush {name} failed: {e} (pass --no-sync to run without syncing)"
        ));
    }
    let mut lines = Vec::new();
    if !pipe {
        lines.push(match &sync.derived_cwd {
            Some(dir) => format!("[{label}] mutagen {name} synced; running in {dir}"),
            None => format!("[{label}] mutagen {name} synced"),
        });
    }
    // The flush cycle may have found conflicts, or resolved them.
    let count = conflicts(&sync.session.identifier)
        .await
        .unwrap_or(sync.session.conflicts);
    if count > 0 {
        lines.push(format!(
            "[{label}] warning: mutagen {name} has {count} conflict(s) (mutagen sync list {name})"
        ));
    }
    Ok(lines)
}

fn tokio_command(program: &str) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(program);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Never start the Mutagen daemon just for a run.
        .env("MUTAGEN_DISABLE_AUTOSTART", "1")
        .kill_on_drop(true);
    // A console program started from the GUI-subsystem client.
    #[cfg(windows)]
    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    cmd
}

/// The sessions Mutagen knows, or none when it is not installed or its
/// daemon is not running.
pub(crate) async fn list() -> Vec<Session> {
    let mut cmd = tokio_command("mutagen");
    cmd.args(["sync", "list", "--template", "{{json .}}"]);
    match tokio::time::timeout(LIST_TIMEOUT, cmd.output()).await {
        Ok(Ok(out)) if out.status.success() => {
            parse_sessions(&String::from_utf8_lossy(&out.stdout))
        }
        _ => Vec::new(),
    }
}

/// The conflicts of session `identifier` now, or `None` when Mutagen
/// does not say.
pub(crate) async fn conflicts(identifier: &str) -> Option<usize> {
    let mut cmd = tokio_command("mutagen");
    cmd.args(["sync", "list", "--template", "{{json .}}", identifier]);
    let out = tokio::time::timeout(LIST_TIMEOUT, cmd.output())
        .await
        .ok()?
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_sessions(&String::from_utf8_lossy(&out.stdout))
        .into_iter()
        .find(|s| s.identifier == identifier)
        .map(|s| s.conflicts)
}

/// `mutagen sync flush <identifier>`: one full sync cycle.
pub(crate) async fn flush(identifier: &str) -> Result<(), String> {
    let mut cmd = tokio_command("mutagen");
    cmd.args(["sync", "flush", identifier]);
    let out = match tokio::time::timeout(FLUSH_TIMEOUT, cmd.output()).await {
        Err(_) => {
            return Err(format!(
                "it did not finish within {} s",
                FLUSH_TIMEOUT.as_secs()
            ));
        }
        Ok(Err(e)) => return Err(format!("cannot run mutagen: {e}")),
        Ok(Ok(out)) => out,
    };
    if out.status.success() {
        return Ok(());
    }
    Err(last_line(&String::from_utf8_lossy(&out.stderr))
        .or_else(|| last_line(&String::from_utf8_lossy(&out.stdout)))
        .unwrap_or_else(|| format!("mutagen exited with {}", out.status)))
}

/// The last non-empty line (Mutagen redraws its status line with `\r`).
fn last_line(text: &str) -> Option<String> {
    text.split(['\r', '\n'])
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .map(str::to_string)
}

/// `hostname` and `port` from `ssh -G` (reads the ssh config, does not
/// connect).
pub(crate) fn ssh_resolve(destination: &str, port: Option<u16>) -> Option<HostPort> {
    let mut cmd = std::process::Command::new("ssh");
    cmd.arg("-G");
    if let Some(port) = port {
        cmd.args(["-p", &port.to_string()]);
    }
    cmd.arg("--")
        .arg(destination)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    parse_ssh_g(&String::from_utf8_lossy(&out.stdout))
}

fn parse_ssh_g(text: &str) -> Option<HostPort> {
    let mut hostname = None;
    let mut port = None;
    for line in text.lines() {
        match line.trim().split_once(' ') {
            Some(("hostname", v)) => hostname = Some(v.trim().to_ascii_lowercase()),
            Some(("port", v)) => port = v.trim().parse().ok(),
            _ => {}
        }
    }
    Some((hostname?, port?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(name: &str, host: &str) -> SshTarget {
        SshTarget {
            name: name.into(),
            host: host.into(),
            port: 7898,
            ssh_port: 22,
        }
    }

    fn session(name: &str, local: &str, host: &str, remote: &str) -> Session {
        Session {
            identifier: format!("sync_{name}"),
            name: name.into(),
            local_path: local.into(),
            remote: Remote {
                host: host.into(),
                user: None,
                port: None,
                path: remote.into(),
            },
            paused: false,
            conflicts: 0,
        }
    }

    fn no_resolve(_: &str, _: Option<u16>) -> Option<(String, u16)> {
        panic!("ssh -G must not run here")
    }

    #[test]
    fn sessions_parse_with_the_local_end_on_either_side() {
        let json = r#"[
          {"identifier":"sync_a","name":"tools","paused":false,
           "alpha":{"protocol":"local","path":"C:\\Users\\me\\dev\\x\\tools"},
           "beta":{"protocol":"ssh","host":"workpc","path":"G:/work/x/tools"}},
          {"identifier":"sync_b","name":"","paused":true,
           "alpha":{"protocol":"ssh","host":"mac.example","user":"me","port":2222,"path":"/Users/me/x"},
           "beta":{"protocol":"local","path":"/home/me/x"},
           "conflicts":[{"root":"a"},{"root":"b"}]},
          {"identifier":"sync_c","name":"both-local",
           "alpha":{"protocol":"local","path":"/a"},"beta":{"protocol":"local","path":"/b"}},
          {"identifier":"sync_d","name":"docker",
           "alpha":{"protocol":"local","path":"/a"},"beta":{"protocol":"docker","host":"c","path":"/b"}}
        ]"#;
        let s = parse_sessions(json);
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].local_path, "C:\\Users\\me\\dev\\x\\tools");
        assert_eq!(s[0].remote.host, "workpc");
        assert_eq!(s[0].remote.path, "G:/work/x/tools");
        assert_eq!(s[0].label(), "tools");
        assert!(!s[0].paused);
        assert_eq!(s[1].local_path, "/home/me/x");
        assert_eq!(s[1].remote.user.as_deref(), Some("me"));
        assert_eq!(s[1].remote.port, Some(2222));
        assert_eq!(s[1].remote.destination(), "me@mac.example");
        assert!(s[1].paused);
        assert_eq!(s[1].conflicts, 2);
        assert_eq!(s[1].label(), "sync_b");
        assert!(parse_sessions("").is_empty());
        assert!(parse_sessions("null").is_empty());
        assert!(parse_sessions("[]").is_empty());
    }

    #[test]
    fn the_current_directory_maps_to_the_remote_root() {
        let sessions = [session("x", "C:\\Users\\me\\dev\\x", "workpc", "D:/work/x")];
        let t = target("workpc", "me@pc.example");
        let at =
            |cwd: &str| find(&sessions, &t, cwd, None, &mut no_resolve).and_then(|s| s.derived_cwd);
        assert_eq!(
            at("C:\\Users\\me\\dev\\x\\crates\\loom").as_deref(),
            Some("D:/work/x/crates/loom")
        );
        // A remote root written with backslashes.
        let back = [session(
            "x",
            "C:\\Users\\me\\dev\\x",
            "workpc",
            "D:\\work\\x\\",
        )];
        assert_eq!(
            find(&back, &t, "C:\\Users\\me\\dev\\x\\a", None, &mut no_resolve)
                .and_then(|s| s.derived_cwd)
                .as_deref(),
            Some("D:/work/x/a")
        );
        // The root itself, a trailing separator, another drive-letter case.
        assert_eq!(at("C:\\Users\\me\\dev\\x").as_deref(), Some("D:/work/x"));
        assert_eq!(at("c:/users/me/dev/x/").as_deref(), Some("D:/work/x"));
        // Whole components only.
        assert_eq!(at("C:\\Users\\me\\dev\\xy"), None);
        assert_eq!(at("C:\\Users\\me\\dev"), None);
        // Another host.
        assert!(
            find(
                &sessions,
                &target("mac", "me@mac.example"),
                "C:\\Users\\me\\dev\\x",
                None,
                &mut |_, _| None
            )
            .is_none()
        );
    }

    #[test]
    fn unix_paths_keep_their_case() {
        let sessions = [session("x", "/home/me/x", "mac", "/Users/me/x")];
        let t = target("mac", "me@mac.example");
        let found = find(&sessions, &t, "/home/me/x/a b/c", None, &mut no_resolve).unwrap();
        assert_eq!(found.derived_cwd.as_deref(), Some("/Users/me/x/a b/c"));
        assert!(find(&sessions, &t, "/home/me/X/a", None, &mut no_resolve).is_none());
        // A root of `/` holds everything.
        let root = [session("r", "/", "mac", "/srv")];
        assert_eq!(
            find(&root, &t, "/etc", None, &mut no_resolve)
                .unwrap()
                .derived_cwd
                .as_deref(),
            Some("/srv/etc")
        );
    }

    #[test]
    fn the_longest_root_wins_and_relative_remotes_are_skipped() {
        let sessions = [
            session("outer", "/home/me/x", "mac", "/Users/me/x"),
            session("inner", "/home/me/x/tools", "mac", "/Users/me/tools"),
            session("rel", "/home/me/x/tools/a", "mac", "~/a"),
        ];
        let t = target("mac", "me@mac.example");
        let found = find(&sessions, &t, "/home/me/x/tools/a/b", None, &mut no_resolve).unwrap();
        assert_eq!(found.session.name, "inner");
        assert_eq!(found.derived_cwd.as_deref(), Some("/Users/me/tools/a/b"));
        let found = find(&sessions, &t, "/home/me/x/src", None, &mut no_resolve).unwrap();
        assert_eq!(found.session.name, "outer");
    }

    #[test]
    fn an_explicit_cwd_matches_the_remote_root() {
        let sessions = [
            session("x", "C:\\dev\\x", "workpc", "D:/work/x"),
            session("y", "C:\\dev\\y", "workpc", "D:\\work\\x\\y"),
        ];
        let t = target("workpc", "me@pc.example");
        let found = |dir: &str| {
            find(&sessions, &t, "C:\\elsewhere", Some(dir), &mut no_resolve)
                .map(|s| (s.session.name, s.derived_cwd))
        };
        assert_eq!(found("D:\\work\\x\\crates"), Some(("x".into(), None)));
        assert_eq!(found("d:/work/x/y/z"), Some(("y".into(), None)));
        assert_eq!(found("D:/work/xz"), None);
        assert_eq!(found("/D/work/x"), None);
    }

    #[test]
    fn hosts_match_by_name_bare_host_or_ssh_config() {
        let t = target("mac", "linxy@100.96.252.63");
        let by_name = session("a", "/a", "mac", "/a");
        let by_host = session("b", "/a", "100.96.252.63", "/a");
        let by_config = session("c", "/a", "macmini", "/a");
        assert!(same_host(&by_name.remote, &t, &mut no_resolve));
        assert!(same_host(&by_host.remote, &t, &mut no_resolve));
        let mut calls = Vec::new();
        let mut resolve = |dest: &str, port: Option<u16>| {
            calls.push((dest.to_string(), port));
            match dest {
                "macmini" => Some(("100.96.252.63".to_string(), 22)),
                "linxy@100.96.252.63" => Some(("100.96.252.63".to_string(), 22)),
                _ => None,
            }
        };
        assert!(same_host(&by_config.remote, &t, &mut resolve));
        assert_eq!(
            calls,
            [
                ("macmini".to_string(), None),
                ("linxy@100.96.252.63".to_string(), Some(22))
            ]
        );
        // Same hostname, another port: another machine.
        let mut other_port = |dest: &str, _: Option<u16>| match dest {
            "macmini" => Some(("100.96.252.63".to_string(), 2222)),
            _ => Some(("100.96.252.63".to_string(), 22)),
        };
        assert!(!same_host(&by_config.remote, &t, &mut other_port));
        // ssh -G failing is no match.
        assert!(!same_host(&by_config.remote, &t, &mut |_, _| None));
        // A session's user and port go to ssh -G.
        let mut with_user = session("d", "/a", "mac.example", "/a");
        with_user.remote.user = Some("me".into());
        with_user.remote.port = Some(2200);
        let mut seen = None;
        same_host(&with_user.remote, &t, &mut |dest, port| {
            seen.get_or_insert((dest.to_string(), port));
            None
        });
        assert_eq!(seen, Some(("me@mac.example".to_string(), Some(2200))));
    }

    #[test]
    fn ssh_config_is_resolved_only_for_path_matches() {
        let sessions = [
            session("elsewhere", "/other", "macmini", "/x"),
            session("here", "/home/me/x", "macmini", "/Users/me/x"),
        ];
        let t = target("mac", "linxy@100.96.252.63");
        let mut calls = 0;
        let found = find(&sessions, &t, "/home/me/x", None, &mut |_, _| {
            calls += 1;
            Some(("100.96.252.63".to_string(), 22))
        });
        assert_eq!(found.unwrap().session.name, "here");
        assert_eq!(calls, 2);
    }

    #[test]
    fn ssh_g_output_gives_hostname_and_port() {
        let out = "user linxy\nhostname 100.96.252.63\nport 22\naddressfamily any\n";
        assert_eq!(parse_ssh_g(out), Some(("100.96.252.63".into(), 22)));
        assert_eq!(
            parse_ssh_g("hostname Build.Example\r\nport 2222\r\n"),
            Some(("build.example".into(), 2222))
        );
        assert_eq!(parse_ssh_g("hostname x\n"), None);
    }

    #[tokio::test]
    async fn a_flush_reports_what_it_did_or_stops_the_run() {
        let mut sync = Sync {
            session: session("loomtty-run2", "/a", "workpc", "D:/work/a"),
            derived_cwd: Some("D:/work/a/crates".into()),
        };
        let mut flushed = Vec::new();
        let mut counted = Vec::new();
        let lines = sync_before_run(
            "workpc",
            &sync,
            false,
            async |id: &str| {
                flushed.push(id.to_string());
                Ok(())
            },
            async |id: &str| {
                counted.push(id.to_string());
                Some(0)
            },
        )
        .await
        .unwrap();
        assert_eq!(flushed, ["sync_loomtty-run2"]);
        assert_eq!(counted, ["sync_loomtty-run2"]);
        assert_eq!(
            lines,
            ["[workpc] mutagen loomtty-run2 synced; running in D:/work/a/crates"]
        );

        // The count after the flush decides, not the one from before.
        sync.derived_cwd = None;
        let lines = sync_before_run(
            "workpc",
            &sync,
            false,
            async |_: &str| Ok(()),
            async |_: &str| Some(3),
        )
        .await
        .unwrap();
        assert_eq!(lines[0], "[workpc] mutagen loomtty-run2 synced");
        assert!(lines[1].contains("has 3 conflict(s)"), "{}", lines[1]);
        sync.session.conflicts = 2;
        let lines = sync_before_run(
            "workpc",
            &sync,
            false,
            async |_: &str| Ok(()),
            async |_: &str| Some(0),
        )
        .await
        .unwrap();
        assert_eq!(lines, ["[workpc] mutagen loomtty-run2 synced"]);
        // No count after the flush: the one from before.
        let lines = sync_before_run(
            "workpc",
            &sync,
            false,
            async |_: &str| Ok(()),
            async |_: &str| None,
        )
        .await
        .unwrap();
        assert!(lines[1].contains("has 2 conflict(s)"), "{}", lines[1]);

        // --pipe: no `synced` line; a warning is still given.
        let lines = sync_before_run(
            "workpc",
            &sync,
            true,
            async |_: &str| Ok(()),
            async |_: &str| Some(0),
        )
        .await
        .unwrap();
        assert!(lines.is_empty(), "{lines:?}");
        let lines = sync_before_run(
            "workpc",
            &sync,
            true,
            async |_: &str| Ok(()),
            async |_: &str| Some(1),
        )
        .await
        .unwrap();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("has 1 conflict(s)"), "{}", lines[0]);

        let err = sync_before_run(
            "workpc",
            &sync,
            false,
            async |_: &str| Err("unable to connect to beta".to_string()),
            async |_: &str| -> Option<usize> { panic!("not counted after a failed flush") },
        )
        .await
        .unwrap_err();
        assert!(err.contains("unable to connect to beta"), "{err}");
        assert!(err.contains("--no-sync"), "{err}");

        sync.session.paused = true;
        let err = sync_before_run(
            "workpc",
            &sync,
            false,
            async |_: &str| -> Result<(), String> { panic!("a paused session is not flushed") },
            async |_: &str| -> Option<usize> { panic!("not counted") },
        )
        .await
        .unwrap_err();
        assert!(err.contains("is paused"), "{err}");
        assert!(err.contains("--no-sync"), "{err}");
    }

    #[test]
    fn last_line_skips_redrawn_status_lines() {
        assert_eq!(
            last_line("Forcing synchronization cycle...\r          \rError: unable to flush\n")
                .as_deref(),
            Some("Error: unable to flush")
        );
        assert_eq!(last_line(" \n"), None);
    }
}
