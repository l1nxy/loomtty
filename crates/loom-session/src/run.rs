//! Shared rules for `loomtty run`: run ids, `--tree` names and paths, and
//! the size limits of the run messages. Both the CLI and the server
//! validate with these, so a value the CLI accepts is never rejected by
//! the server for a different reason.

use crate::peer::random_base36;

/// Length of a run id (`[0-9a-z]`).
pub const RUN_ID_LEN: usize = 12;

/// Session a run's pane opens in when neither the request nor the
/// server's `[run] session` names one.
pub const DEFAULT_RUN_SESSION: &str = "jobs";

/// Days a finished run's log and record are kept by default.
pub const DEFAULT_RUN_KEEP_DAYS: u32 = 7;

/// Cap on one run's output log; the log is marked truncated past it.
pub const RUN_LOG_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// Most bytes of log text one `RunLogChunk` carries. The server clamps a
/// larger `max_bytes` to this.
pub const RUN_LOG_CHUNK_MAX: u32 = 512 * 1024;

/// Whole-frame budget for `RunList` and `RunFinished` replies, kept well
/// under the 1 MiB control-frame limit.
pub const RUN_FRAME_BUDGET: usize = 900 * 1024;

/// Most entries in `RunFinished.changed_files`.
pub const RUN_CHANGED_FILES_MAX: usize = 200;

/// Most bytes (sum of entry lengths) in `RunFinished.changed_files`.
pub const RUN_CHANGED_FILES_MAX_BYTES: usize = 64 * 1024;

/// Most bytes of `RunInfo.command`.
pub const RUN_COMMAND_PREVIEW_MAX: usize = 256;

/// Lines shown by default after a run, and by `loomtty runs log`.
pub const RUN_DEFAULT_TAIL_LINES: u32 = 200;

/// Shortest accepted `--timeout`.
pub const RUN_TIMEOUT_MIN_MS: u64 = 1000;

/// Longest accepted `--timeout` (one week).
pub const RUN_TIMEOUT_MAX_MS: u64 = 7 * 24 * 60 * 60 * 1000;

/// Longest accepted `--tree` name.
pub const RUN_TREE_NAME_MAX: usize = 64;

// Every size limit fits the 1 MiB control-frame limit
// (`loom_protocol::codec::MAX_CONTROL_FRAME_LEN`).
const _: () = {
    assert!(RUN_FRAME_BUDGET < 1024 * 1024);
    assert!((RUN_LOG_CHUNK_MAX as usize) < RUN_FRAME_BUDGET);
    assert!(RUN_CHANGED_FILES_MAX_BYTES < RUN_FRAME_BUDGET);
};

/// A fresh run id: [`RUN_ID_LEN`] random characters of `[0-9a-z]`.
pub fn new_run_id() -> String {
    random_base36(RUN_ID_LEN)
}

/// Validate a run id: exactly [`RUN_ID_LEN`] characters of `[0-9a-z]`.
pub fn validate_run_id(id: &str) -> Result<(), String> {
    if id.len() == RUN_ID_LEN
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase())
    {
        Ok(())
    } else {
        Err(format!(
            "invalid run id {:?}: expected {RUN_ID_LEN} characters [0-9a-z]",
            preview(id)
        ))
    }
}

/// Validate a `--tree` name (the build directory and the pushed ref are
/// named after it): `[a-zA-Z0-9][a-zA-Z0-9._-]{0,63}`, no `..`, not
/// ending in `.` or `.lock` (git refuses such ref names), and not a
/// Windows reserved device name in any case or with any extension
/// (`con`, `NUL.txt`, `com1`, ...).
pub fn validate_tree_name(name: &str) -> Result<(), String> {
    let shown = preview(name);
    if name.is_empty() {
        return Err("tree name cannot be empty".to_string());
    }
    if name.len() > RUN_TREE_NAME_MAX {
        return Err(format!(
            "tree name {shown:?} too long (max {RUN_TREE_NAME_MAX} chars)"
        ));
    }
    if !name.as_bytes()[0].is_ascii_alphanumeric() {
        return Err(format!(
            "tree name {shown:?} must start with a letter or digit"
        ));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(format!(
            "tree name {shown:?} can only contain letters, digits, '.', '_' and '-'"
        ));
    }
    if name.contains("..") {
        return Err(format!("tree name {shown:?} cannot contain \"..\""));
    }
    if name.ends_with('.') || name.ends_with(".lock") {
        return Err(format!(
            "tree name {shown:?} cannot end with \".\" or \".lock\""
        ));
    }
    let stem = name.split('.').next().unwrap_or(name).to_ascii_lowercase();
    if crate::names::is_windows_reserved(&stem) {
        return Err(format!("tree name {shown:?} is reserved on Windows"));
    }
    Ok(())
}

/// Validate a full commit id: exactly 40 (SHA-1) or 64 (SHA-256)
/// lowercase hex digits.
pub fn validate_commit_hex(commit: &str) -> Result<(), String> {
    if matches!(commit.len(), 40 | 64)
        && commit
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        Ok(())
    } else {
        Err(format!(
            "invalid commit {:?}: expected 40 or 64 lowercase hex digits",
            preview(commit)
        ))
    }
}

/// Validate the working directory of a `--tree` run: a relative path
/// inside the build directory. `/` and `\` both count as separators on
/// every platform (the server may run on another OS than the caller).
/// Rejects absolute paths, drive or UNC prefixes, any `:` (drive letters,
/// NTFS streams), `..` components and NUL. Empty and `.` mean the build
/// directory itself.
pub fn validate_tree_cwd(cwd: &str) -> Result<(), String> {
    let shown = preview(cwd);
    if cwd.contains('\0') {
        return Err(format!("working directory {shown:?} contains NUL"));
    }
    if cwd.starts_with('/') || cwd.starts_with('\\') {
        return Err(format!(
            "working directory {shown:?} must be relative to the build directory"
        ));
    }
    if cwd.contains(':') {
        return Err(format!(
            "working directory {shown:?} must be relative to the build directory (no drive or ':')"
        ));
    }
    // Windows drops trailing dots and spaces from a path component, so
    // `...` or `.. ` would act like `..` there.
    let parent_like = |part: &str| part.len() >= 2 && part.chars().all(|c| c == '.' || c == ' ');
    if cwd.split(['/', '\\']).any(parent_like) {
        return Err(format!("working directory {shown:?} cannot contain \"..\""));
    }
    Ok(())
}

/// Validate a run timeout: [`RUN_TIMEOUT_MIN_MS`] to [`RUN_TIMEOUT_MAX_MS`].
pub fn validate_timeout_ms(ms: u64) -> Result<(), String> {
    if (RUN_TIMEOUT_MIN_MS..=RUN_TIMEOUT_MAX_MS).contains(&ms) {
        Ok(())
    } else {
        Err(format!("timeout {ms} ms out of range (1 second to 1 week)"))
    }
}

/// `argv` joined with spaces for display (`RunInfo.command`); arguments
/// that are empty or contain whitespace or quotes are shown in double
/// quotes. Cut to [`RUN_COMMAND_PREVIEW_MAX`] bytes on a character
/// boundary. For display only: not a command line to execute.
pub fn command_preview(argv: &[String]) -> String {
    let mut out = String::new();
    for (i, arg) in argv.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        if arg.is_empty()
            || arg
                .chars()
                .any(|c| c.is_whitespace() || c == '"' || c == '\'')
        {
            out.push('"');
            out.push_str(&arg.replace('"', "\\\""));
            out.push('"');
        } else {
            out.push_str(arg);
        }
        if out.len() > RUN_COMMAND_PREVIEW_MAX {
            break;
        }
    }
    truncate_on_char_boundary(&mut out, RUN_COMMAND_PREVIEW_MAX);
    out
}

/// Shorten `s` to at most `max` bytes without splitting a character.
pub fn truncate_on_char_boundary(s: &mut String, max: usize) {
    if s.len() > max {
        let mut end = max;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
    }
}

/// A bounded, printable copy of untrusted input for error messages.
fn preview(s: &str) -> String {
    let mut out: String = s.chars().take(80).collect();
    if out.len() < s.len() {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_run_id_is_valid_and_varies() {
        let a = new_run_id();
        let b = new_run_id();
        assert_eq!(a.len(), RUN_ID_LEN);
        validate_run_id(&a).unwrap();
        validate_run_id(&b).unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn run_id_rejects_hostile_input() {
        validate_run_id("k3f9a2b8c1d0").unwrap();
        validate_run_id("000000000000").unwrap();
        for bad in [
            "",
            "k3f9a2b8c1d",
            "k3f9a2b8c1d0a",
            "K3F9A2B8C1D0",
            "k3f9a2-8c1d0",
            "../../etc/pa",
            "k3f9a2b8c1d\0",
            "k3f9a2b8c1d\n",
            "k3f9a2b8c1dé",
            "k3f9a2b8c1d0.json",
        ] {
            assert!(validate_run_id(bad).is_err(), "{bad:?} accepted");
        }
    }

    #[test]
    fn tree_name_accepts_branch_like_names() {
        for good in [
            "main",
            "feat-run-tree",
            "Feature_1.2",
            "v0.4.0",
            "a",
            "9",
            &"a".repeat(64),
            "lock",
            "x.locked",
            "console",
            "com10",
            "lpt",
        ] {
            validate_tree_name(good).unwrap_or_else(|e| panic!("{good:?}: {e}"));
        }
    }

    #[test]
    fn tree_name_rejects_hostile_input() {
        for bad in [
            "",
            &"a".repeat(65),
            "-rf",
            ".hidden",
            "_x",
            "a..b",
            "..",
            "a/b",
            "a\\b",
            "feat/x",
            "x.lock",
            "x.",
            "a b",
            "a\0b",
            "a\nb",
            "a:b",
            "日本",
            "x@{1}",
            "x~1",
            "x^",
        ] {
            assert!(validate_tree_name(bad).is_err(), "{bad:?} accepted");
        }
    }

    #[test]
    fn tree_name_rejects_windows_device_names_any_case_and_extension() {
        for bad in [
            "con",
            "CON",
            "Con",
            "prn",
            "aux",
            "NUL",
            "nul.txt",
            "Com1",
            "COM9",
            "lpt0",
            "LPT5.tar.gz",
        ] {
            let err = validate_tree_name(bad).unwrap_err();
            assert!(err.contains("reserved"), "{bad}: {err}");
        }
    }

    #[test]
    fn commit_hex_requires_full_lowercase_ids() {
        validate_commit_hex(&"0123456789abcdef".repeat(4)[..40]).unwrap();
        validate_commit_hex(&"0123456789abcdef".repeat(4)).unwrap();
        for bad in [
            String::new(),
            "abc123".to_string(),
            "0".repeat(39),
            "0".repeat(41),
            "0".repeat(63),
            "0".repeat(65),
            "A".repeat(40),
            "g".repeat(40),
            format!("{}\n", "0".repeat(39)),
            format!("-{}", "0".repeat(39)),
            "HEAD".to_string(),
            "refs/heads/main".to_string(),
        ] {
            assert!(validate_commit_hex(&bad).is_err(), "{bad:?} accepted");
        }
    }

    #[test]
    fn tree_cwd_accepts_relative_paths() {
        for good in [
            "",
            ".",
            "crates/loom-term",
            r"crates\loom-term",
            "./web",
            "a/./b",
            "dir with space",
            "中文",
            "a..b",
            ".git-ish",
        ] {
            validate_tree_cwd(good).unwrap_or_else(|e| panic!("{good:?}: {e}"));
        }
    }

    #[test]
    fn tree_cwd_rejects_escapes() {
        for bad in [
            "/etc",
            "/",
            r"\windows",
            r"\\server\share",
            "//server/share",
            "C:",
            "C:/Windows",
            r"c:\Windows",
            "C:relative",
            "a/../../b",
            "..",
            "../x",
            r"a\..\b",
            "x/..",
            "...",
            "a/.. /b",
            "a/. ./b",
            "a\0b",
            "file:stream",
        ] {
            assert!(validate_tree_cwd(bad).is_err(), "{bad:?} accepted");
        }
    }

    #[test]
    fn timeout_range_is_one_second_to_one_week() {
        validate_timeout_ms(1000).unwrap();
        validate_timeout_ms(604_800_000).unwrap();
        assert!(validate_timeout_ms(0).is_err());
        assert!(validate_timeout_ms(999).is_err());
        assert!(validate_timeout_ms(604_800_001).is_err());
        assert!(validate_timeout_ms(u64::MAX).is_err());
    }

    #[test]
    fn command_preview_quotes_and_cuts_on_char_boundary() {
        let argv: Vec<String> = ["cargo", "test", "a b", "", "say \"hi\"", "&"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            command_preview(&argv),
            r#"cargo test "a b" "" "say \"hi\"" &"#
        );

        let long = vec!["echo".to_string(), "中".repeat(200)];
        let shown = command_preview(&long);
        assert!(shown.len() <= RUN_COMMAND_PREVIEW_MAX);
        assert!(shown.len() > RUN_COMMAND_PREVIEW_MAX - 4);
        assert!(shown.starts_with("echo 中"));

        let many: Vec<String> = (0..10_000).map(|i| i.to_string()).collect();
        assert!(command_preview(&many).len() <= RUN_COMMAND_PREVIEW_MAX);
        assert_eq!(command_preview(&[]), "");
    }

    #[test]
    fn limits_match_the_design() {
        assert_eq!(RUN_LOG_MAX_BYTES, 64 << 20);
        assert_eq!(RUN_LOG_CHUNK_MAX, 512 << 10);
        assert_eq!(RUN_FRAME_BUDGET, 900 << 10);
        assert_eq!(RUN_CHANGED_FILES_MAX, 200);
        assert_eq!(RUN_CHANGED_FILES_MAX_BYTES, 64 << 10);
        assert_eq!(RUN_COMMAND_PREVIEW_MAX, 256);
        assert_eq!(RUN_DEFAULT_TAIL_LINES, 200);
        assert_eq!(RUN_TIMEOUT_MAX_MS, 604_800_000);
    }
}
