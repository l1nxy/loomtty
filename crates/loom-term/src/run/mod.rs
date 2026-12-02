//! Start-up rules for run panes (`loomtty run`): a command given as an
//! argument list, started without a shell.
//!
//! The server calls [`prepare_run_command`] (or the smaller pieces it is
//! built from) *before* it creates a pane, so a bad request becomes a clear
//! error message instead of a pane that dies at once. The result,
//! [`RunCommand`], carries an absolute program path, which
//! [`Pane::new_run`](crate::pane::Pane::new_run) hands to `portable-pty`
//! unchanged: its own program search (which silently prefers
//! `<cwd>/<name>` on Unix and replaces extensions on Windows) and its silent
//! fallback to the home directory for a missing working directory are never
//! reached.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::{Path, PathBuf};

mod child_tree;
#[cfg(test)]
mod tests;

pub use child_tree::{CHILD_TREE_GRACE, ChildTree};

/// A validated run command, ready for [`Pane::new_run`](crate::pane::Pane::new_run).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunCommand {
    /// Absolute path of the program, resolved by [`resolve_program`].
    pub program: PathBuf,
    /// Arguments after the program name, passed verbatim.
    pub args: Vec<String>,
    /// Existing absolute working directory.
    pub cwd: PathBuf,
    /// Extra environment, applied in order after the terminal variables
    /// every pane gets (`TERM`, `COLORTERM`, `TERM_PROGRAM`, ...).
    pub env: Vec<(String, String)>,
}

/// Why a run command cannot be started. `Display` gives a complete English
/// sentence suitable for `RunInfo.message`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunSpawnError {
    /// The argument list is empty.
    EmptyArgv,
    /// The program name (`argv[0]`) is the empty string.
    EmptyProgram,
    /// `argv[index]` contains a NUL byte.
    NulInArgument { index: usize },
    /// An environment variable name is empty or contains `=` or NUL.
    BadEnvName { name: String },
    /// An environment variable value contains a NUL byte.
    NulInEnvValue { name: String },
    /// The working directory is not an absolute path (or contains NUL).
    CwdNotAbsolute { cwd: PathBuf },
    /// The working directory does not exist.
    CwdMissing { cwd: PathBuf },
    /// The working directory exists but is not a directory.
    CwdNotDirectory { cwd: PathBuf },
    /// A bare program name was not found in the child's `PATH`.
    ProgramNotFound { program: String },
    /// A program given as a path does not exist.
    ProgramMissing { path: PathBuf },
    /// The program path exists but is not a regular file.
    ProgramNotFile { path: PathBuf },
    /// Unix: the program file has no execute permission.
    ProgramNotExecutable { path: PathBuf },
    /// Windows: the program is a `.cmd` / `.bat` script, which Windows would
    /// silently hand to `cmd.exe /c` with its own quoting rules.
    BatchScript { path: PathBuf },
    /// Windows: the program is a PowerShell script.
    PowerShellScript { path: PathBuf },
}

impl fmt::Display for RunSpawnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyArgv => write!(f, "no program given"),
            Self::EmptyProgram => write!(f, "the program name is empty"),
            Self::NulInArgument { index } => {
                write!(f, "argument {index} contains a NUL byte")
            }
            Self::BadEnvName { name } => write!(
                f,
                "invalid environment variable name {name:?}: a name must be non-empty \
                 and must not contain '=' or NUL"
            ),
            Self::NulInEnvValue { name } => {
                write!(
                    f,
                    "the value of environment variable {name} contains a NUL byte"
                )
            }
            Self::CwdNotAbsolute { cwd } => write!(
                f,
                "working directory {} is not an absolute path",
                cwd.display()
            ),
            Self::CwdMissing { cwd } => {
                write!(f, "working directory {} does not exist", cwd.display())
            }
            Self::CwdNotDirectory { cwd } => {
                write!(f, "working directory {} is not a directory", cwd.display())
            }
            Self::ProgramNotFound { program } => {
                write!(f, "program {program:?} was not found in PATH")
            }
            Self::ProgramMissing { path } => {
                write!(f, "program {} does not exist", path.display())
            }
            Self::ProgramNotFile { path } => {
                write!(f, "program {} is not a regular file", path.display())
            }
            Self::ProgramNotExecutable { path } => {
                write!(f, "program {} is not executable", path.display())
            }
            Self::BatchScript { path } => write!(
                f,
                "{} is a batch script, which cannot be started directly; \
                 run it through cmd instead: cmd /c {} ...",
                path.display(),
                file_name_for_hint(path)
            ),
            Self::PowerShellScript { path } => write!(
                f,
                "{} is a PowerShell script, which cannot be started directly; \
                 run it through PowerShell instead: pwsh -File {} ...",
                path.display(),
                file_name_for_hint(path)
            ),
        }
    }
}

impl std::error::Error for RunSpawnError {}

fn file_name_for_hint(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// Check the argument list and the extra environment: `argv` is non-empty
/// with a non-empty program name, no argument contains NUL, every variable
/// name is non-empty without `=` or NUL, and no value contains NUL.
pub fn validate_argv_env(argv: &[String], env: &[(String, String)]) -> Result<(), RunSpawnError> {
    let Some(program) = argv.first() else {
        return Err(RunSpawnError::EmptyArgv);
    };
    if program.is_empty() {
        return Err(RunSpawnError::EmptyProgram);
    }
    if let Some(index) = argv.iter().position(|arg| arg.contains('\0')) {
        return Err(RunSpawnError::NulInArgument { index });
    }
    for (name, value) in env {
        if name.is_empty() || name.contains('=') || name.contains('\0') {
            return Err(RunSpawnError::BadEnvName { name: name.clone() });
        }
        if value.contains('\0') {
            return Err(RunSpawnError::NulInEnvValue { name: name.clone() });
        }
    }
    Ok(())
}

/// Check that `cwd` is an absolute path to an existing directory. There is
/// never a fallback to another directory.
pub fn validate_cwd(cwd: &Path) -> Result<(), RunSpawnError> {
    let has_nul = cwd.as_os_str().to_string_lossy().contains('\0');
    if has_nul || !cwd.is_absolute() {
        return Err(RunSpawnError::CwdNotAbsolute {
            cwd: cwd.to_path_buf(),
        });
    }
    match std::fs::metadata(cwd) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err(RunSpawnError::CwdNotDirectory {
            cwd: cwd.to_path_buf(),
        }),
        Err(_) => Err(RunSpawnError::CwdMissing {
            cwd: cwd.to_path_buf(),
        }),
    }
}

/// The value of environment variable `name` exactly as a run pane's child
/// will receive it, given the run's extra environment `env`.
///
/// This builds the same base environment the spawn uses: on Unix that is
/// the server's own environment; on Windows `portable-pty` rebuilds it from
/// the server's environment overlaid with the registry (the system
/// `Session Manager\Environment` values, then the user's `Environment`
/// values, with `PATH` = system `Path` + `;` + user `Path`, `REG_EXPAND_SZ`
/// expanded). So on Windows the child's `PATH` is the registry `PATH`, not
/// the server's. The terminal variables and then `env` are applied on top,
/// so a `PATH` in `env` wins. Names compare case-insensitively on Windows.
pub fn child_env_var(env: &[(String, String)], name: &str) -> Option<OsString> {
    let mut cmd = portable_pty::CommandBuilder::new("loomtty-env-probe");
    crate::pty::apply_terminal_env(&mut cmd);
    for (key, value) in env {
        cmd.env(key, value);
    }
    cmd.get_env(name).map(OsStr::to_os_string)
}

/// Resolve `program` (`argv[0]`) to an absolute path, the way the run pane
/// will start it, using the `PATH` (and on Windows `PATHEXT`) the child
/// receives; see [`child_env_var`].
///
/// Unix: a name containing `/` resolves against `cwd`; any other name is
/// looked up in `PATH` (empty entries skipped, relative entries taken
/// relative to `cwd`) and must be a regular file with execute permission.
///
/// Windows: a name containing `/`, `\` or a drive prefix resolves against
/// `cwd`; any other name is looked up in `PATH`. A name with an extension
/// is tried as is; unless that extension is already one of `PATHEXT`, each
/// `PATHEXT` extension is then *appended* (`foo.1` → `foo.1.EXE`). The
/// result must be a regular file. `.cmd` / `.bat` results are rejected with
/// a hint to use `cmd /c ...`, `.ps1` with a hint to use `pwsh -File ...`.
pub fn resolve_program(
    program: &str,
    cwd: &Path,
    path: Option<&OsStr>,
    pathext: Option<&OsStr>,
) -> Result<PathBuf, RunSpawnError> {
    #[cfg(windows)]
    {
        resolve_program_windows(program, cwd, path, pathext)
    }
    #[cfg(not(windows))]
    {
        let _ = pathext;
        resolve_program_unix(program, cwd, path)
    }
}

/// Everything the server needs before it creates a run pane, in one call:
/// [`validate_argv_env`], [`validate_cwd`], then [`resolve_program`] with
/// the child's own `PATH` / `PATHEXT` from [`child_env_var`].
pub fn prepare_run_command(
    argv: &[String],
    cwd: &Path,
    env: &[(String, String)],
) -> Result<RunCommand, RunSpawnError> {
    validate_argv_env(argv, env)?;
    validate_cwd(cwd)?;
    let path = child_env_var(env, "PATH");
    let pathext = child_env_var(env, "PATHEXT");
    let program = resolve_program(&argv[0], cwd, path.as_deref(), pathext.as_deref())?;
    Ok(RunCommand {
        program,
        args: argv[1..].to_vec(),
        cwd: cwd.to_path_buf(),
        env: env.to_vec(),
    })
}

/// Start `command` without a terminal (`loomtty run --pipe`): stdin is the
/// null device, stdout and stderr are pipes (take them with
/// [`ChildTree::child_mut`]). The child gets the base environment a run
/// pane's child gets (see [`child_env_var`]) without the terminal
/// variables, then `command.env`. On Windows it is started without a
/// console window.
pub fn spawn_piped(command: &RunCommand) -> std::io::Result<ChildTree> {
    use std::process::Stdio;
    let mut cmd = std::process::Command::new(&command.program);
    cmd.args(&command.args)
        .current_dir(&command.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        // The registry-based environment of portable-pty, as in a pane.
        let base = portable_pty::CommandBuilder::new(&command.program);
        cmd.env_clear();
        for (key, value) in base.iter_full_env_as_str() {
            cmd.env(key, value);
        }
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    for (key, value) in &command.env {
        cmd.env(key, value);
    }
    ChildTree::spawn(&mut cmd)
}

/// PATH entries in order, skipping empty ones; relative entries are taken
/// relative to `cwd`.
fn path_dirs(path: Option<&OsStr>, cwd: &Path) -> Vec<PathBuf> {
    let Some(path) = path else {
        return Vec::new();
    };
    std::env::split_paths(path)
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| {
            if dir.is_absolute() {
                dir
            } else {
                cwd.join(dir)
            }
        })
        .collect()
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    unsafe { libc::access(c_path.as_ptr(), libc::X_OK) == 0 }
}

#[cfg(not(unix))]
fn is_executable(_path: &Path) -> bool {
    true
}

fn is_regular_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file())
}

/// Unix rules of [`resolve_program`]. Compiled on every platform so the
/// search logic is unit-tested everywhere; the execute-permission check is
/// a no-op off Unix.
#[cfg_attr(windows, allow(dead_code))]
pub(crate) fn resolve_program_unix(
    program: &str,
    cwd: &Path,
    path: Option<&OsStr>,
) -> Result<PathBuf, RunSpawnError> {
    if program.is_empty() {
        return Err(RunSpawnError::EmptyProgram);
    }
    if program.contains('/') {
        let candidate = cwd.join(program);
        return match std::fs::metadata(&candidate) {
            Err(_) => Err(RunSpawnError::ProgramMissing { path: candidate }),
            Ok(meta) if !meta.is_file() => Err(RunSpawnError::ProgramNotFile { path: candidate }),
            Ok(_) if !is_executable(&candidate) => {
                Err(RunSpawnError::ProgramNotExecutable { path: candidate })
            }
            Ok(_) => Ok(candidate),
        };
    }
    path_dirs(path, cwd)
        .into_iter()
        .map(|dir| dir.join(program))
        .find(|candidate| is_regular_file(candidate) && is_executable(candidate))
        .ok_or_else(|| RunSpawnError::ProgramNotFound {
            program: program.to_string(),
        })
}

const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD";

/// `PATHEXT` entries, each with a leading dot, empty entries skipped.
fn pathext_list(pathext: Option<&OsStr>) -> Vec<String> {
    let raw = pathext
        .map(|value| value.to_string_lossy().into_owned())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_PATHEXT.to_string());
    raw.split(';')
        .map(str::trim)
        .filter(|ext| !ext.is_empty() && *ext != ".")
        .map(|ext| {
            if ext.starts_with('.') {
                ext.to_string()
            } else {
                format!(".{ext}")
            }
        })
        .collect()
}

fn has_windows_separator(program: &str) -> bool {
    let bytes = program.as_bytes();
    program.contains(['/', '\\']) || (bytes.len() >= 2 && bytes[1] == b':')
}

/// Candidate files for `base` under the Windows rules: as is when it has an
/// extension, then with each `PATHEXT` extension appended unless the
/// extension already is one of them.
fn windows_candidates(base: &Path, exts: &[String]) -> Vec<PathBuf> {
    let ext = base
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()));
    let mut out = Vec::new();
    if ext.is_some() {
        out.push(base.to_path_buf());
    }
    let ext_known = ext
        .as_deref()
        .is_some_and(|ext| exts.iter().any(|e| e.eq_ignore_ascii_case(ext)));
    if !ext_known {
        for e in exts {
            let mut appended = base.as_os_str().to_os_string();
            appended.push(e);
            out.push(PathBuf::from(appended));
        }
    }
    out
}

fn reject_windows_scripts(path: PathBuf) -> Result<PathBuf, RunSpawnError> {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase());
    match ext.as_deref() {
        Some("cmd" | "bat") => Err(RunSpawnError::BatchScript { path }),
        Some("ps1") => Err(RunSpawnError::PowerShellScript { path }),
        _ => Ok(path),
    }
}

/// Windows rules of [`resolve_program`]. Pure path logic, so it is
/// compiled and unit-tested on every platform.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn resolve_program_windows(
    program: &str,
    cwd: &Path,
    path: Option<&OsStr>,
    pathext: Option<&OsStr>,
) -> Result<PathBuf, RunSpawnError> {
    if program.is_empty() {
        return Err(RunSpawnError::EmptyProgram);
    }
    let exts = pathext_list(pathext);
    if has_windows_separator(program) {
        let base = cwd.join(program);
        let candidates = windows_candidates(&base, &exts);
        if let Some(found) = candidates.iter().find(|c| is_regular_file(c)) {
            return reject_windows_scripts(found.clone());
        }
        return match candidates.iter().find(|c| c.exists()) {
            Some(dir) => Err(RunSpawnError::ProgramNotFile { path: dir.clone() }),
            None => Err(RunSpawnError::ProgramMissing { path: base }),
        };
    }
    for dir in path_dirs(path, cwd) {
        let base = dir.join(program);
        if let Some(found) = windows_candidates(&base, &exts)
            .into_iter()
            .find(|c| is_regular_file(c))
        {
            return reject_windows_scripts(found);
        }
    }
    Err(RunSpawnError::ProgramNotFound {
        program: program.to_string(),
    })
}
