use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Scratch directory under the system temp dir, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "loom-term-run-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        TempDir(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    /// Create a file (and its parent directories); executable on Unix.
    fn file(&self, rel: &str) -> PathBuf {
        let path = self.0.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    }

    fn dir(&self, rel: &str) -> PathBuf {
        let path = self.0.join(rel);
        std::fs::create_dir_all(&path).unwrap();
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn joined(dirs: &[&Path]) -> OsString {
    std::env::join_paths(dirs).unwrap()
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

// ── argv / env / cwd ────────────────────────────────────────────────

#[test]
fn argv_must_name_a_program() {
    assert_eq!(validate_argv_env(&[], &[]), Err(RunSpawnError::EmptyArgv));
    assert_eq!(
        validate_argv_env(&s(&["", "x"]), &[]),
        Err(RunSpawnError::EmptyProgram)
    );
    assert_eq!(validate_argv_env(&s(&["prog", ""]), &[]), Ok(()));
}

#[test]
fn nul_in_arguments_is_rejected_with_its_index() {
    assert_eq!(
        validate_argv_env(&s(&["prog", "ok", "bad\0arg"]), &[]),
        Err(RunSpawnError::NulInArgument { index: 2 })
    );
}

#[test]
fn env_names_must_be_non_empty_without_equals_or_nul() {
    for name in ["", "A=B", "=C", "N\0UL"] {
        let env = vec![(name.to_string(), "v".to_string())];
        assert_eq!(
            validate_argv_env(&s(&["prog"]), &env),
            Err(RunSpawnError::BadEnvName {
                name: name.to_string()
            }),
            "{name:?}"
        );
    }
    let env = vec![("OK".to_string(), "a\0b".to_string())];
    assert_eq!(
        validate_argv_env(&s(&["prog"]), &env),
        Err(RunSpawnError::NulInEnvValue {
            name: "OK".to_string()
        })
    );
    let env = vec![("OK".to_string(), "a=b c".to_string())];
    assert_eq!(validate_argv_env(&s(&["prog"]), &env), Ok(()));
}

#[test]
fn cwd_must_be_an_existing_absolute_directory() {
    let tmp = TempDir::new("cwd");
    assert_eq!(validate_cwd(tmp.path()), Ok(()));
    assert!(matches!(
        validate_cwd(Path::new("relative/dir")),
        Err(RunSpawnError::CwdNotAbsolute { .. })
    ));
    assert!(matches!(
        validate_cwd(&tmp.path().join("missing")),
        Err(RunSpawnError::CwdMissing { .. })
    ));
    let file = tmp.file("plain");
    assert!(matches!(
        validate_cwd(&file),
        Err(RunSpawnError::CwdNotDirectory { .. })
    ));
}

#[test]
fn error_messages_are_plain_sentences_with_hints() {
    let batch = RunSpawnError::BatchScript {
        path: PathBuf::from("build.cmd"),
    }
    .to_string();
    assert!(batch.contains("cmd /c build.cmd"), "{batch}");
    let ps = RunSpawnError::PowerShellScript {
        path: PathBuf::from("x.ps1"),
    }
    .to_string();
    assert!(ps.contains("pwsh -File x.ps1"), "{ps}");
    let missing = RunSpawnError::ProgramNotFound {
        program: "cargo".into(),
    }
    .to_string();
    assert_eq!(missing, "program \"cargo\" was not found in PATH");
}

// ── Unix resolution rules (logic checked on every platform) ─────────

#[test]
fn unix_name_with_slash_resolves_against_cwd() {
    let tmp = TempDir::new("unix-slash");
    let tool = tmp.file("sub/tool");
    assert_eq!(
        resolve_program_unix("sub/tool", tmp.path(), None),
        Ok(tool.clone())
    );
    assert_eq!(
        resolve_program_unix(tool.to_str().unwrap(), Path::new("/nonexistent"), None),
        Ok(tool)
    );
    assert!(matches!(
        resolve_program_unix("sub/missing", tmp.path(), None),
        Err(RunSpawnError::ProgramMissing { .. })
    ));
    tmp.dir("sub/adir");
    assert!(matches!(
        resolve_program_unix("sub/adir", tmp.path(), None),
        Err(RunSpawnError::ProgramNotFile { .. })
    ));
}

#[test]
fn unix_bare_name_searches_path_only() {
    let tmp = TempDir::new("unix-path");
    let a = tmp.dir("a");
    let b = tmp.dir("b");
    let found = tmp.file("b/tool");
    // A file of the same name in cwd is not used for a bare name.
    tmp.file("tool");
    // An empty entry (which POSIX would read as ".") is skipped.
    let path = OsString::from(format!(
        "{}{sep}{sep}{}",
        a.display(),
        b.display(),
        sep = if cfg!(windows) { ';' } else { ':' }
    ));
    assert_eq!(
        resolve_program_unix("tool", tmp.path(), Some(&path)),
        Ok(found)
    );
    let only_a = joined(&[&a]);
    assert_eq!(
        resolve_program_unix("tool", tmp.path(), Some(&only_a)),
        Err(RunSpawnError::ProgramNotFound {
            program: "tool".into()
        })
    );
    // A directory with the name is not a program.
    tmp.dir("a/thing");
    assert!(resolve_program_unix("thing", tmp.path(), Some(&only_a)).is_err());
}

#[cfg(unix)]
#[test]
fn unix_requires_execute_permission() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new("unix-exec");
    let a = tmp.dir("a");
    let b = tmp.dir("b");
    let plain = tmp.file("a/tool");
    std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o644)).unwrap();
    let exec = tmp.file("b/tool");
    // The non-executable match in the first entry is skipped.
    assert_eq!(
        resolve_program_unix("tool", tmp.path(), Some(&joined(&[&a, &b]))),
        Ok(exec)
    );
    assert_eq!(
        resolve_program_unix("a/tool", tmp.path(), None),
        Err(RunSpawnError::ProgramNotExecutable { path: plain })
    );
}

// ── Windows resolution rules (logic checked on every platform) ──────

const PATHEXT: &str = ".COM;.EXE;.BAT;.CMD";

#[test]
fn windows_appends_pathext_to_bare_names() {
    let tmp = TempDir::new("win-ext");
    let bin = tmp.dir("bin");
    let exe = tmp.file("bin/tool.EXE");
    let path = joined(&[&bin]);
    let pathext = OsString::from(PATHEXT);
    assert_eq!(
        resolve_program_windows("tool", tmp.path(), Some(&path), Some(&pathext)),
        Ok(exe.clone())
    );
    // A name that already has a PATHEXT extension is used as is.
    assert_eq!(
        resolve_program_windows("tool.EXE", tmp.path(), Some(&path), Some(&pathext)),
        Ok(exe)
    );
}

#[test]
fn windows_appends_extensions_instead_of_replacing_them() {
    let tmp = TempDir::new("win-append");
    let bin = tmp.dir("bin");
    // `python3.11` must become `python3.11.EXE`, never `python3.EXE`.
    tmp.file("bin/python3.EXE");
    let appended = tmp.file("bin/python3.11.EXE");
    let path = joined(&[&bin]);
    let pathext = OsString::from(PATHEXT);
    assert_eq!(
        resolve_program_windows("python3.11", tmp.path(), Some(&path), Some(&pathext)),
        Ok(appended)
    );
}

#[test]
fn windows_skips_empty_pathext_entries_and_adds_missing_dots() {
    let tmp = TempDir::new("win-empty-ext");
    let bin = tmp.dir("bin");
    let exe = tmp.file("bin/tool.exe");
    let path = joined(&[&bin]);
    let pathext = OsString::from(";;exe; ;");
    assert_eq!(
        resolve_program_windows("tool", tmp.path(), Some(&path), Some(&pathext)),
        Ok(exe)
    );
    // Without PATHEXT the default list applies. Its entries are upper case,
    // so the file uses that case: Linux filesystems are case-sensitive.
    let other = tmp.file("bin/other.EXE");
    assert_eq!(
        resolve_program_windows("other", tmp.path(), Some(&path), None),
        Ok(other)
    );
}

#[test]
fn windows_requires_a_regular_file() {
    let tmp = TempDir::new("win-file");
    let bin = tmp.dir("bin");
    tmp.dir("bin/tool.EXE");
    let path = joined(&[&bin]);
    let pathext = OsString::from(PATHEXT);
    assert_eq!(
        resolve_program_windows("tool", tmp.path(), Some(&path), Some(&pathext)),
        Err(RunSpawnError::ProgramNotFound {
            program: "tool".into()
        })
    );
    assert!(matches!(
        resolve_program_windows("bin/tool.EXE", tmp.path(), None, Some(&pathext)),
        Err(RunSpawnError::ProgramNotFile { .. })
    ));
}

#[test]
fn windows_rejects_batch_and_powershell_scripts_case_insensitively() {
    let tmp = TempDir::new("win-scripts");
    let bin = tmp.dir("bin");
    tmp.file("bin/build.CMD");
    tmp.file("bin/setup.Bat");
    tmp.file("bin/deploy.PS1");
    let path = joined(&[&bin]);
    let pathext = OsString::from(format!("{PATHEXT};.PS1"));
    assert!(matches!(
        resolve_program_windows("build", tmp.path(), Some(&path), Some(&pathext)),
        Err(RunSpawnError::BatchScript { .. })
    ));
    assert!(matches!(
        resolve_program_windows("setup.Bat", tmp.path(), Some(&path), Some(&pathext)),
        Err(RunSpawnError::BatchScript { .. })
    ));
    assert!(matches!(
        resolve_program_windows("deploy", tmp.path(), Some(&path), Some(&pathext)),
        Err(RunSpawnError::PowerShellScript { .. })
    ));
    assert!(matches!(
        resolve_program_windows("bin/deploy.PS1", tmp.path(), None, Some(&pathext)),
        Err(RunSpawnError::PowerShellScript { .. })
    ));
}

#[test]
fn windows_path_with_separator_resolves_against_cwd_only() {
    let tmp = TempDir::new("win-sep");
    let exe = tmp.file("tools/gen.EXE");
    let pathext = OsString::from(PATHEXT);
    assert_eq!(
        resolve_program_windows("tools/gen", tmp.path(), None, Some(&pathext)),
        Ok(exe)
    );
    assert!(matches!(
        resolve_program_windows("tools/none", tmp.path(), None, Some(&pathext)),
        Err(RunSpawnError::ProgramMissing { .. })
    ));
    // A bare name is not looked up in cwd.
    tmp.file("local.exe");
    assert!(matches!(
        resolve_program_windows("local", tmp.path(), None, Some(&pathext)),
        Err(RunSpawnError::ProgramNotFound { .. })
    ));
}

#[cfg(windows)]
#[test]
fn windows_backslash_and_drive_paths_count_as_paths() {
    let tmp = TempDir::new("win-backslash");
    let exe = tmp.file("tools/gen.EXE");
    let pathext = OsString::from(PATHEXT);
    assert_eq!(
        resolve_program_windows("tools\\gen", tmp.path(), None, Some(&pathext)),
        Ok(exe.clone())
    );
    assert_eq!(
        resolve_program_windows(exe.to_str().unwrap(), Path::new("C:\\"), None, None),
        Ok(exe)
    );
}

// ── Child environment and the combined entry point ──────────────────

#[test]
fn extra_env_overrides_the_childs_path() {
    let env = vec![("PATH".to_string(), "only-this".to_string())];
    assert_eq!(
        child_env_var(&env, "PATH"),
        Some(OsString::from("only-this"))
    );
    // Terminal variables are part of the child's environment too.
    assert_eq!(
        child_env_var(&[], "TERM"),
        Some(OsString::from("xterm-256color"))
    );
    let env = vec![("TERM".to_string(), "dumb".to_string())];
    assert_eq!(child_env_var(&env, "TERM"), Some(OsString::from("dumb")));
}

#[cfg(windows)]
#[test]
fn windows_env_names_compare_case_insensitively() {
    let env = vec![("Path".to_string(), "mixed-case".to_string())];
    assert_eq!(
        child_env_var(&env, "PATH"),
        Some(OsString::from("mixed-case"))
    );
}

#[cfg(unix)]
#[test]
fn unix_child_path_is_the_servers_path() {
    assert_eq!(child_env_var(&[], "PATH"), std::env::var_os("PATH"));
}

#[test]
fn prepare_run_command_resolves_an_absolute_program() {
    let tmp = TempDir::new("prepare");
    let exe = std::env::current_exe().unwrap();
    let argv = vec![exe.to_string_lossy().into_owned(), "a b".to_string()];
    let env = vec![("K".to_string(), "V".to_string())];
    let cmd = prepare_run_command(&argv, tmp.path(), &env).expect("prepare");
    assert_eq!(cmd.program, exe);
    assert_eq!(cmd.args, vec!["a b".to_string()]);
    assert_eq!(cmd.cwd, tmp.path());
    assert_eq!(cmd.env, env);

    assert!(matches!(
        prepare_run_command(&argv, &tmp.path().join("gone"), &[]),
        Err(RunSpawnError::CwdMissing { .. })
    ));
    let argv = vec!["loomtty-no-such-program-xyz".to_string()];
    assert!(matches!(
        prepare_run_command(&argv, tmp.path(), &[]),
        Err(RunSpawnError::ProgramNotFound { .. })
    ));
}

#[test]
fn a_piped_child_writes_stdout_and_stderr_apart() {
    use std::io::Read;
    let dir = TempDir::new("pipe");
    #[cfg(windows)]
    let argv: Vec<String> = [
        "cmd",
        "/d",
        "/c",
        "echo out& echo err 1>&2& echo %LOOM_PIPE_T%& exit 4",
    ]
    .map(String::from)
    .to_vec();
    #[cfg(not(windows))]
    let argv: Vec<String> = [
        "/bin/sh",
        "-c",
        "echo out; echo err >&2; echo $LOOM_PIPE_T; exit 4",
    ]
    .map(String::from)
    .to_vec();
    let env = vec![("LOOM_PIPE_T".to_string(), "v1".to_string())];
    let command = prepare_run_command(&argv, dir.path(), &env).unwrap();
    let mut tree = spawn_piped(&command).unwrap();
    let mut out = tree.child_mut().stdout.take().unwrap();
    let mut err = tree.child_mut().stderr.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut s = Vec::new();
        err.read_to_end(&mut s).unwrap();
        s
    });
    let mut stdout = Vec::new();
    out.read_to_end(&mut stdout).unwrap();
    let stderr = reader.join().unwrap();
    let status = tree.child_mut().wait().unwrap();
    assert_eq!(status.code(), Some(4));
    let stdout = String::from_utf8(stdout).unwrap().replace("\r\n", "\n");
    let stderr = String::from_utf8(stderr).unwrap().replace("\r\n", "\n");
    assert_eq!(stdout, "out\nv1\n");
    assert_eq!(stderr.trim_end(), "err");
}
