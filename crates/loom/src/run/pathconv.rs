//! Git Bash (MSYS) turns an argument like `/Users/me/repo` into
//! `C:/Program Files/Git/Users/me/repo` before loomtty starts. For a run on
//! another machine that is rarely meant, so `run` says so on stderr. It
//! only notes it: on a Windows host the rewritten path may be the right
//! one.
//!
//! Three rewrites can be told apart from a path typed as it is: paths
//! under the Git install root, `/tmp/...` (the Windows temp directory) and
//! a bare drive like the `/c` of `cmd /c` (`C:/`). `/c/x` becomes `C:/x`,
//! which looks like any Windows path, so it gets no note.

/// The Git install root a rewritten path starts with, from `EXEPATH`:
/// its parent when it is a `bin` directory (bash started through
/// `bin\bash.exe`: `C:\Program Files\Git\bin`), else `EXEPATH` itself
/// (`git-bash.exe`: `C:\Program Files\Git`).
fn git_root(exepath: &str) -> Option<String> {
    let path = trimmed(exepath)?;
    if let Some((parent, last)) = path.rsplit_once('/')
        && last.eq_ignore_ascii_case("bin")
        && parent.contains('/')
    {
        return Some(parent.to_string());
    }
    Some(path)
}

/// `/` separators, no trailing `/`; `None` when empty.
fn trimmed(path: &str) -> Option<String> {
    let path = path.replace('\\', "/");
    let path = path.trim_end_matches('/');
    (!path.is_empty()).then(|| path.to_string())
}

/// The part of `value` below `root` (with its leading `/`), if any.
fn below<'a>(value: &'a str, root: &str) -> Option<&'a str> {
    let head = value.get(..root.len())?;
    let rest = &value[root.len()..];
    (head.eq_ignore_ascii_case(root) && rest.len() > 1 && rest.starts_with('/')).then_some(rest)
}

/// What `value` was before Git Bash rewrote it, if it looks rewritten.
/// `temp` is the Windows temp directory Git Bash mounts as `/tmp`.
fn original(value: &str, git: &str, temp: Option<&str>) -> Option<String> {
    if let Some(rest) = below(value, git) {
        return Some(rest.to_string());
    }
    if let Some(temp) = temp {
        if value.eq_ignore_ascii_case(temp) {
            return Some("/tmp".to_string());
        }
        if let Some(rest) = below(value, temp) {
            return Some(format!("/tmp{rest}"));
        }
    }
    // `/c` -> `C:/`.
    let b = value.as_bytes();
    if b.len() == 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'/' {
        return Some(format!("/{}", (b[0] as char).to_ascii_lowercase()));
    }
    None
}

/// One note per argument Git Bash rewrote. `msystem`, `exepath` and
/// `temp` are `MSYSTEM`, `EXEPATH` and `TEMP`; `no_pathconv` is whether
/// `MSYS_NO_PATHCONV` is set (then nothing was rewritten).
pub(crate) fn notes<'a>(
    msystem: Option<&str>,
    exepath: Option<&str>,
    temp: Option<&str>,
    no_pathconv: bool,
    values: impl IntoIterator<Item = &'a str>,
) -> Vec<String> {
    if no_pathconv || msystem.is_none_or(str::is_empty) {
        return Vec::new();
    }
    let Some(git) = git_root(exepath.unwrap_or_default()) else {
        return Vec::new();
    };
    let temp = temp.and_then(trimmed);
    values
        .into_iter()
        .filter_map(|value| {
            original(value, &git, temp.as_deref()).map(|orig| {
                format!(
                    "loomtty: note: Git Bash rewrote {orig:?} to {value:?}\n\
                     before loomtty saw it. If you meant the former, rerun with \
                     MSYS_NO_PATHCONV=1 set\n(or from PowerShell)."
                )
            })
        })
        .collect()
}

/// [`notes`] from this process's environment (Windows builds only).
pub(crate) fn notes_from_env<'a>(values: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    if !cfg!(windows) {
        return Vec::new();
    }
    let var = |name: &str| std::env::var(name).ok();
    notes(
        var("MSYSTEM").as_deref(),
        var("EXEPATH").as_deref(),
        var("TEMP").as_deref(),
        std::env::var_os("MSYS_NO_PATHCONV").is_some(),
        values,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXE: &str = "C:\\Program Files\\Git\\bin";
    const TEMP: &str = "C:\\Users\\me\\AppData\\Local\\Temp";

    #[test]
    fn the_root_comes_from_exepath() {
        assert_eq!(git_root(EXE).as_deref(), Some("C:/Program Files/Git"));
        // git-bash.exe sets EXEPATH to the Git root itself.
        assert_eq!(
            git_root("C:\\Program Files\\Git").as_deref(),
            Some("C:/Program Files/Git")
        );
        assert_eq!(git_root("C:\\Git\\").as_deref(), Some("C:/Git"));
        assert_eq!(git_root("C:\\bin").as_deref(), Some("C:/bin"));
        assert_eq!(git_root(""), None);
    }

    #[test]
    fn rewritten_arguments_get_a_note() {
        let notes = notes(
            Some("UCRT64"),
            Some(EXE),
            None,
            false,
            [
                "C:/Program Files/Git/Users/linxy/repo",
                "c:/program files/git/tmp/x",
                "D:/work/x",
                "cargo",
                "C:/Program Files/Git",
                "C:/Program Files/Github/x",
            ],
        );
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert_eq!(
            notes[0],
            "loomtty: note: Git Bash rewrote \"/Users/linxy/repo\" to \
             \"C:/Program Files/Git/Users/linxy/repo\"\n\
             before loomtty saw it. If you meant the former, rerun with MSYS_NO_PATHCONV=1 set\n\
             (or from PowerShell)."
        );
        assert!(notes[1].contains("rewrote \"/tmp/x\""), "{}", notes[1]);
    }

    #[test]
    fn exepath_at_the_git_root_names_the_right_original() {
        let notes = notes(
            Some("MINGW64"),
            Some("C:\\Program Files\\Git"),
            None,
            false,
            [
                "C:/Program Files/Git/Users/linxy/repo",
                "C:/Program Files/nodejs/node.exe",
            ],
        );
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(
            notes[0].contains("rewrote \"/Users/linxy/repo\""),
            "{}",
            notes[0]
        );
    }

    #[test]
    fn tmp_and_bare_drives_get_a_note() {
        let notes = notes(
            Some("MINGW64"),
            Some(EXE),
            Some(TEMP),
            false,
            [
                "C:/Users/me/AppData/Local/Temp",
                "c:/users/me/appdata/local/temp/a/b",
                "C:/",
                "C:/x",
                "C:/Users/me/AppData/Local/Temporary",
                "C:",
            ],
        );
        assert_eq!(notes.len(), 3, "{notes:?}");
        assert!(notes[0].contains("rewrote \"/tmp\" to"), "{}", notes[0]);
        assert!(notes[1].contains("rewrote \"/tmp/a/b\" to"), "{}", notes[1]);
        assert!(
            notes[2].contains("rewrote \"/c\" to \"C:/\""),
            "{}",
            notes[2]
        );
    }

    #[test]
    fn no_note_outside_git_bash() {
        let arg = ["C:/Program Files/Git/Users/x"];
        assert!(notes(None, Some(EXE), None, false, arg).is_empty());
        assert!(notes(Some(""), Some(EXE), None, false, arg).is_empty());
        assert!(notes(Some("MINGW64"), None, None, false, arg).is_empty());
        assert!(notes(Some("MINGW64"), Some(EXE), None, true, arg).is_empty());
        assert_eq!(notes(Some("MINGW64"), Some(EXE), None, false, arg).len(), 1);
    }
}
