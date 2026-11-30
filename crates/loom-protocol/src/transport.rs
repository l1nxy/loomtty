use std::path::PathBuf;

/// Default TCP port for remote connections.
pub const DEFAULT_REMOTE_PORT: u16 = 7890;

/// Secure fallback directory under /tmp with a user-specific subdirectory.
///
/// Uses the same pattern as tmux (`/tmp/tmux-<uid>/`):
/// 1. `mkdir(2)` is atomic and does NOT follow symlinks — safe against pre-creation.
/// 2. On EEXIST, open with `O_DIRECTORY | O_NOFOLLOW` to get an fd that is
///    guaranteed to refer to a real directory (not a symlink).
/// 3. `fstat(fd)` + `fchmod(fd)` operate on the fd, eliminating any TOCTOU gap
///    between checking and modifying.
#[cfg(unix)]
fn secure_tmp_fallback() -> PathBuf {
    use nix::fcntl::{OFlag, open};
    use nix::sys::stat::{Mode, fchmod, fstat};
    use nix::unistd::close;

    let uid = unsafe { libc::getuid() };
    let dir = PathBuf::from(format!("/tmp/loom-{uid}"));

    // Step 1: Attempt atomic creation with restrictive permissions.
    // mkdir(2) does not follow symlinks, so a pre-planted symlink causes EEXIST.
    match std::fs::create_dir(&dir) {
        Ok(()) => {
            // Freshly created — permissions set by umask; force 0o700 below via fd.
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            // Something exists at this path — verify via fd below.
        }
        Err(e) => {
            log::error!("failed to create fallback dir {}: {e}", dir.display());
            return PathBuf::from("/nonexistent-loom-fallback");
        }
    }

    // Step 2: Open with O_DIRECTORY | O_NOFOLLOW.
    // - O_NOFOLLOW: open(2) fails with ELOOP if the path is a symlink.
    // - O_DIRECTORY: open(2) fails with ENOTDIR if the path is not a directory.
    // Together these guarantee the fd refers to a real, non-symlink directory.
    let fd = match open(
        &dir,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(e) => {
            log::error!(
                "cannot open fallback dir {} (symlink or not a directory?): {e}",
                dir.display()
            );
            return PathBuf::from("/nonexistent-loom-fallback");
        }
    };

    // Step 3: fstat(fd) — verify ownership on the actual opened directory.
    // No TOCTOU: fstat operates on the fd, not the path.
    let stat = match fstat(fd) {
        Ok(s) => s,
        Err(e) => {
            let _ = close(fd);
            log::error!("fstat failed on fallback dir fd: {e}");
            return PathBuf::from("/nonexistent-loom-fallback");
        }
    };
    if stat.st_uid != uid {
        let _ = close(fd);
        log::error!(
            "fallback directory {} is owned by uid {} (expected {}), refusing to use",
            dir.display(),
            stat.st_uid,
            uid
        );
        return PathBuf::from("/nonexistent-loom-fallback");
    }

    // Step 4: fchmod(fd) — set restrictive permissions without TOCTOU.
    if let Err(e) = fchmod(fd, Mode::S_IRWXU) {
        log::warn!("fchmod 0700 failed on fallback dir: {e}");
    }

    let _ = close(fd);
    dir
}

#[cfg(not(unix))]
fn secure_tmp_fallback() -> PathBuf {
    PathBuf::from(if cfg!(windows) {
        r"C:\Users\Default\AppData\Local"
    } else {
        "/tmp"
    })
}

/// Non-empty value of an environment override, or `None`.
fn env_override(name: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(name).filter(|v| !v.is_empty())
}

/// XDG_RUNTIME_DIR with proper fallback.
///
/// `LOOM_RUNTIME_DIR` (non-empty) overrides the platform lookup, so an
/// isolated server instance gets its own `server.log`, shell-integration
/// directory and Unix socket path (see also `LOOM_PIPE_NAME`,
/// `LOOM_STATE_DIR`, `LOOM_CONFIG_FILE`).
pub fn runtime_dir() -> PathBuf {
    if let Some(dir) = env_override("LOOM_RUNTIME_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(rd) = dirs::runtime_dir() {
        return rd;
    }

    // macOS: use $TMPDIR (per-user session temp, like tmux uses /tmp)
    #[cfg(target_os = "macos")]
    {
        if let Ok(tmpdir) = std::env::var("TMPDIR") {
            let p = PathBuf::from(tmpdir);
            if p.exists() {
                return p;
            }
        }
    }

    // Linux: probe /run/user/<uid> when XDG_RUNTIME_DIR is unset
    #[cfg(target_os = "linux")]
    {
        let uid = unsafe { libc::getuid() };
        let probe = PathBuf::from(format!("/run/user/{}", uid));
        if probe.exists() {
            return probe;
        }
    }

    dirs::cache_dir().unwrap_or_else(|| {
        if cfg!(windows) {
            PathBuf::from(r"C:\Users\Default\AppData\Local")
        } else {
            secure_tmp_fallback()
        }
    })
}

/// Derive a localhost TCP port from a session name (for Windows IPC).
/// Returns a port in the range 49152..65535 (ephemeral range).
pub fn port_for_session(session_name: &str) -> u16 {
    let mut hash: u32 = 5381;
    for b in session_name.bytes() {
        hash = hash.wrapping_mul(33).wrapping_add(b as u32);
    }
    // Map to ephemeral port range 49152..65535
    49152 + (hash % (65535 - 49152)) as u16
}

/// Fixed socket path for the single loom-server process.
pub fn server_socket_path() -> PathBuf {
    runtime_dir().join("loom").join("loom.sock")
}

/// Fixed TCP port for the single loom-server on Windows (legacy fallback).
pub fn server_port() -> u16 {
    port_for_session("__loom_server__")
}

/// Default named pipe of the loom server on Windows.
pub const DEFAULT_PIPE_NAME: &str = r"\\.\pipe\loom-server";

/// Named pipe path for the loom server on Windows.
///
/// `LOOM_PIPE_NAME` (non-empty) overrides it so a second server can run
/// beside the user's. A bare name is placed under `\\.\pipe\`.
#[cfg(windows)]
pub fn server_pipe_name() -> String {
    pipe_name_from(env_override("LOOM_PIPE_NAME").as_deref())
}

/// Resolve a pipe name from an optional override value (pure helper behind
/// [`server_pipe_name`], also used by tests on every platform).
pub fn pipe_name_from(value: Option<&std::ffi::OsStr>) -> String {
    let Some(value) = value.map(|v| v.to_string_lossy().trim().to_string()) else {
        return DEFAULT_PIPE_NAME.to_string();
    };
    if value.is_empty() {
        return DEFAULT_PIPE_NAME.to_string();
    }
    if value.starts_with(r"\\") {
        value
    } else {
        format!(r"\\.\pipe\{value}")
    }
}

/// Get the directory for session state files.
pub fn state_dir() -> PathBuf {
    state_dir_override().unwrap_or_else(|| default_state_root().join("sessions"))
}

/// Root of the peer mailboxes (`<mail_dir>/<name>/new`, `.../seen`).
///
/// Normally `mail/` next to the default `sessions/` directory. When the
/// state directory is overridden (`LOOM_STATE_DIR`, or
/// `LOOM_TEST_STATE_DIR` in debug builds) it is `mail/` inside that
/// directory, so an isolated server never shares mailboxes with the
/// user's.
pub fn mail_dir() -> PathBuf {
    mail_dir_from(state_dir_override(), default_state_root)
}

/// Pure helper behind [`mail_dir`].
fn mail_dir_from(state_override: Option<PathBuf>, root: impl FnOnce() -> PathBuf) -> PathBuf {
    match state_override {
        Some(dir) => dir.join("mail"),
        None => root().join("mail"),
    }
}

/// Directory of the `loomtty run` records (`<runs_dir>/<id>.txt` and
/// `<id>.json`).
///
/// Normally `runs/` next to the default `sessions/` and `mail/`
/// directories. When the state directory is overridden (`LOOM_STATE_DIR`,
/// or `LOOM_TEST_STATE_DIR` in debug builds) it is `runs/` inside that
/// directory, so an isolated server never shares run records with the
/// user's.
pub fn runs_dir() -> PathBuf {
    runs_dir_from(state_dir_override(), default_state_root)
}

/// Pure helper behind [`runs_dir`].
fn runs_dir_from(state_override: Option<PathBuf>, root: impl FnOnce() -> PathBuf) -> PathBuf {
    match state_override {
        Some(dir) => dir.join("runs"),
        None => root().join("runs"),
    }
}

/// Explicit state directory from the environment, if any.
fn state_dir_override() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("LOOM_STATE_DIR").filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(path));
    }

    #[cfg(debug_assertions)]
    if let Some(sd) = std::env::var_os("LOOM_TEST_STATE_DIR") {
        return Some(PathBuf::from(sd));
    }

    None
}

/// `<platform state dir>/loom`: parent of the default `sessions/`,
/// `mail/` and `runs/` directories.
fn default_state_root() -> PathBuf {
    if let Some(sd) = dirs::state_dir() {
        return sd.join("loom");
    }

    // macOS: preserve old behavior (~/.local/state) for backward compat
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = dirs::home_dir() {
            let legacy = home.join(".local").join("state");
            if legacy.exists() {
                return legacy.join("loom");
            }
        }
    }

    dirs::data_local_dir()
        .unwrap_or_else(|| {
            if cfg!(windows) {
                PathBuf::from(r"C:\Users\Default\AppData\Roaming")
            } else {
                secure_tmp_fallback()
            }
        })
        .join("loom")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn pipe_name_defaults_without_override() {
        assert_eq!(pipe_name_from(None), DEFAULT_PIPE_NAME);
        assert_eq!(pipe_name_from(Some(OsStr::new(""))), DEFAULT_PIPE_NAME);
        assert_eq!(pipe_name_from(Some(OsStr::new("  "))), DEFAULT_PIPE_NAME);
    }

    #[test]
    fn pipe_name_override_is_prefixed_when_bare() {
        assert_eq!(
            pipe_name_from(Some(OsStr::new("loom-review"))),
            r"\\.\pipe\loom-review"
        );
        assert_eq!(
            pipe_name_from(Some(OsStr::new(r"\\.\pipe\custom"))),
            r"\\.\pipe\custom"
        );
    }

    #[test]
    fn runtime_dir_honours_override_and_ignores_empty() {
        // Only this test touches LOOM_RUNTIME_DIR in this crate.
        let dir = std::env::temp_dir().join("loom-runtime-override-test");
        unsafe { std::env::set_var("LOOM_RUNTIME_DIR", &dir) };
        assert_eq!(runtime_dir(), dir);
        assert_eq!(server_socket_path(), dir.join("loom").join("loom.sock"));
        unsafe { std::env::set_var("LOOM_RUNTIME_DIR", "") };
        assert_ne!(runtime_dir(), PathBuf::from(""));
        unsafe { std::env::remove_var("LOOM_RUNTIME_DIR") };
    }

    #[test]
    fn mail_dir_from_uses_override_or_root() {
        let over = PathBuf::from("isolated-state");
        assert_eq!(
            mail_dir_from(Some(over.clone()), || panic!("root must not be consulted")),
            over.join("mail")
        );
        let root = PathBuf::from("state-root").join("loom");
        assert_eq!(mail_dir_from(None, || root.clone()), root.join("mail"));
    }

    #[test]
    fn runs_dir_from_uses_override_or_root() {
        let over = PathBuf::from("isolated-state");
        assert_eq!(
            runs_dir_from(Some(over.clone()), || panic!("root must not be consulted")),
            over.join("runs")
        );
        let root = PathBuf::from("state-root").join("loom");
        assert_eq!(runs_dir_from(None, || root.clone()), root.join("runs"));
    }

    #[test]
    fn mail_and_runs_dirs_are_siblings_of_sessions_or_inside_override() {
        // Only this test touches LOOM_STATE_DIR in this crate.
        let had_test_override = std::env::var_os("LOOM_TEST_STATE_DIR").is_some();
        if std::env::var_os("LOOM_STATE_DIR").is_none() && !had_test_override {
            let sessions = state_dir();
            let mail = mail_dir();
            let runs = runs_dir();
            assert_eq!(sessions.file_name(), Some(OsStr::new("sessions")));
            assert_eq!(mail.file_name(), Some(OsStr::new("mail")));
            assert_eq!(runs.file_name(), Some(OsStr::new("runs")));
            assert_eq!(mail.parent(), sessions.parent());
            assert_eq!(runs.parent(), sessions.parent());
        }

        let dir = std::env::temp_dir().join("loom-state-override-test");
        unsafe { std::env::set_var("LOOM_STATE_DIR", &dir) };
        assert_eq!(state_dir(), dir);
        assert_eq!(mail_dir(), dir.join("mail"));
        assert_eq!(runs_dir(), dir.join("runs"));
        unsafe { std::env::remove_var("LOOM_STATE_DIR") };
    }
}
