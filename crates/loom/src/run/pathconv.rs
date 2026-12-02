//! Git Bash (MSYS) turns an argument like `/Users/me/repo` into
//! `C:/Program Files/Git/Users/me/repo` before loomtty starts. For a run on
//! another machine that is rarely meant, so `run` says so on stderr. It
//! only notes it: on a Windows host the rewritten path may be the right
//! one.

/// Git install roots a rewritten path starts with: `EXEPATH` and its
/// parent (`C:\Program Files\Git\bin` -> `C:/Program Files/Git/bin`,
/// `C:/Program Files/Git`), parent first.
fn git_roots(exepath: &str) -> Vec<String> {
    let path = exepath.replace('\\', "/");
    let path = path.trim_end_matches('/');
    if path.is_empty() {
        return Vec::new();
    }
    let mut roots = Vec::new();
    if let Some((parent, _)) = path.rsplit_once('/')
        && parent.contains('/')
    {
        roots.push(parent.to_string());
    }
    roots.push(path.to_string());
    roots
}

/// The original of `value` if it looks rewritten under one of `roots`.
fn original<'a>(value: &'a str, roots: &[String]) -> Option<&'a str> {
    roots.iter().find_map(|root| {
        let head = value.get(..root.len())?;
        let rest = &value[root.len()..];
        (head.eq_ignore_ascii_case(root) && rest.len() > 1 && rest.starts_with('/')).then_some(rest)
    })
}

/// One note per argument Git Bash rewrote. `msystem`, `exepath` and
/// `no_pathconv` are `MSYSTEM`, `EXEPATH` and whether `MSYS_NO_PATHCONV`
/// is set (then nothing was rewritten).
pub(crate) fn notes<'a>(
    msystem: Option<&str>,
    exepath: Option<&str>,
    no_pathconv: bool,
    values: impl IntoIterator<Item = &'a str>,
) -> Vec<String> {
    if no_pathconv || msystem.is_none_or(str::is_empty) {
        return Vec::new();
    }
    let roots = git_roots(exepath.unwrap_or_default());
    if roots.is_empty() {
        return Vec::new();
    }
    values
        .into_iter()
        .filter_map(|value| {
            original(value, &roots).map(|orig| {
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
        std::env::var_os("MSYS_NO_PATHCONV").is_some(),
        values,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXE: &str = "C:\\Program Files\\Git\\bin";

    #[test]
    fn roots_come_from_exepath() {
        assert_eq!(
            git_roots(EXE),
            ["C:/Program Files/Git", "C:/Program Files/Git/bin"]
        );
        assert_eq!(git_roots("C:\\Git\\"), ["C:/Git"]);
        assert!(git_roots("").is_empty());
    }

    #[test]
    fn rewritten_arguments_get_a_note() {
        let notes = notes(
            Some("UCRT64"),
            Some(EXE),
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
    fn no_note_outside_git_bash() {
        let arg = ["C:/Program Files/Git/Users/x"];
        assert!(notes(None, Some(EXE), false, arg).is_empty());
        assert!(notes(Some(""), Some(EXE), false, arg).is_empty());
        assert!(notes(Some("MINGW64"), None, false, arg).is_empty());
        assert!(notes(Some("MINGW64"), Some(EXE), true, arg).is_empty());
        assert_eq!(notes(Some("MINGW64"), Some(EXE), false, arg).len(), 1);
    }
}
