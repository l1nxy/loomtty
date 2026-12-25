//! Text and JSON output of `loomtty run` / `loomtty runs`, and the exit
//! codes.

use loom_protocol::message::{RunEnd, RunInfo, RunState};
use std::io::{self, Write};

/// The command could not be run because time ran out.
pub(crate) const EXIT_TIMED_OUT: i32 = 124;
/// loomtty itself failed: no connection, server too old, tree not
/// delivered or not checked out, stopped, pane closed, server restarted,
/// caller interrupted.
pub(crate) const EXIT_LOOMTTY: i32 = 125;
/// The program could not be started.
pub(crate) const EXIT_START_FAILED: i32 = 126;

/// `runs`: success.
pub(crate) const EXIT_OK: i32 = 0;
/// `runs`: any error.
pub(crate) const EXIT_ERROR: i32 = 1;
/// `runs stop`: the run had already ended.
pub(crate) const EXIT_NOT_RUNNING: i32 = 3;

/// What one host's `loomtty run` came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HostOutcome {
    /// `--no-wait`: the run started.
    Started { id: String },
    /// The server finished the run (or refused it: `StartFailed`).
    Finished(Box<Finished>),
    /// loomtty could not get a result. `id` is set when the run had
    /// started, so it can still be looked at with `loomtty runs`.
    Failed { id: Option<String>, message: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Finished {
    pub info: RunInfo,
    pub changed_files: Vec<String>,
    /// The output read after the run, if it was read.
    pub output: Option<Output>,
    /// Why the output could not be read, when that failed.
    pub output_error: Option<String>,
    /// A `--pipe` run's streams, if they were read.
    pub pipe: Option<PipeOutput>,
}

/// The output of a `--pipe` run, as the program wrote it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PipeOutput {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Output {
    pub text: String,
    /// True when `text` starts at the beginning of the log.
    pub from_start: bool,
}

impl Output {
    pub(crate) fn lines(&self) -> u64 {
        self.text.lines().count() as u64
    }
}

/// A run's address for `loomtty runs`: `ID` on this machine, `HOST:ID`
/// elsewhere.
pub(crate) fn address(host: Option<&str>, id: &str) -> String {
    match host {
        None => id.to_string(),
        Some(h) => format!("{h}:{id}"),
    }
}

/// Exit code for a finished run, from its reason (not from the command's
/// own code: a command that exits 125 itself still reads `exited`).
pub(crate) fn finished_exit_code(info: &RunInfo) -> i32 {
    match info.reason {
        Some(RunEnd::Exited) => info.exit_code.map_or(EXIT_LOOMTTY, process_exit_code),
        Some(RunEnd::TimedOut) => EXIT_TIMED_OUT,
        Some(RunEnd::StartFailed) => EXIT_START_FAILED,
        Some(
            RunEnd::Stopped | RunEnd::PaneClosed | RunEnd::TreeFailed | RunEnd::ServerRestarted,
        )
        | None => EXIT_LOOMTTY,
    }
}

/// A command's exit code as this process's exit code. On Unix only the
/// low 8 bits survive, so a non-zero code whose low byte is 0 (256, or a
/// Windows status from another host) becomes 1 instead of success.
pub(crate) fn process_exit_code(code: i32) -> i32 {
    if cfg!(unix) && code != 0 && code & 0xff == 0 {
        1
    } else {
        code
    }
}

pub(crate) fn outcome_exit_code(outcome: &HostOutcome) -> i32 {
    match outcome {
        HostOutcome::Started { .. } => 0,
        HostOutcome::Finished(f) => finished_exit_code(&f.info),
        HostOutcome::Failed { .. } => EXIT_LOOMTTY,
    }
}

/// Several hosts: 0 if all are 0, else the first non-zero in `--on` order.
pub(crate) fn combined_exit_code(codes: impl IntoIterator<Item = i32>) -> i32 {
    codes.into_iter().find(|&c| c != 0).unwrap_or(0)
}

pub(crate) fn state_label(state: RunState) -> &'static str {
    match state {
        RunState::Preparing => "preparing",
        RunState::Running => "running",
        RunState::Draining => "draining",
        RunState::Finishing => "finishing",
        RunState::Finished => "finished",
    }
}

pub(crate) fn reason_label(reason: RunEnd) -> &'static str {
    match reason {
        RunEnd::Exited => "exited",
        RunEnd::TimedOut => "timed_out",
        RunEnd::Stopped => "stopped",
        RunEnd::PaneClosed => "pane_closed",
        RunEnd::StartFailed => "start_failed",
        RunEnd::TreeFailed => "tree_failed",
        RunEnd::ServerRestarted => "server_restarted",
    }
}

/// How a result reads in a header or a listing: `exit 0`, `timed out`, ...
pub(crate) fn result_text(info: &RunInfo) -> String {
    match info.reason {
        Some(RunEnd::Exited) => match info.exit_code {
            Some(code) => format!("exit {code}"),
            None => "exited".to_string(),
        },
        Some(RunEnd::TimedOut) => "timed out".to_string(),
        Some(RunEnd::Stopped) => "stopped".to_string(),
        Some(RunEnd::PaneClosed) => "pane closed".to_string(),
        Some(RunEnd::StartFailed) => "failed to start".to_string(),
        Some(RunEnd::TreeFailed) => "tree checkout failed".to_string(),
        Some(RunEnd::ServerRestarted) => "lost in a server restart".to_string(),
        None => state_label(info.state).to_string(),
    }
}

/// `42.1s`, `3m02s`, `1h02m05s`.
pub(crate) fn format_duration(ms: u64) -> String {
    let secs = ms / 1000;
    if secs < 60 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else if secs < 3600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h{:02}m{:02}s", secs / 3600, (secs / 60) % 60, secs % 60)
    }
}

fn plural_lines(n: u64) -> String {
    if n == 1 {
        "1 line".to_string()
    } else {
        format!("{n} lines")
    }
}

/// Split a message into its first line (for a header) and the rest.
fn split_message(message: &str) -> (&str, &str) {
    let message = message.trim_end();
    match message.split_once('\n') {
        Some((first, rest)) => (first.trim_end_matches('\r'), rest),
        None => (message, ""),
    }
}

fn write_text(out: &mut dyn Write, text: &str) -> io::Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    out.write_all(text.as_bytes())?;
    if !text.ends_with('\n') {
        out.write_all(b"\n")?;
    }
    Ok(())
}

/// One host's block of `loomtty run` output:
///
/// ```text
/// === [build] k3f9a2b8c1d0 exit 0, 42.1s, 1234 lines (last 200 shown; all: loomtty runs log build:k3f9a2b8c1d0 --all)
/// ...output...
/// === [build] end
/// ```
///
/// `host` is the `--on` name (`None` = this machine).
pub(crate) fn write_block(
    out: &mut dyn Write,
    host: Option<&str>,
    outcome: &HostOutcome,
) -> io::Result<()> {
    let label = host.unwrap_or("local");
    match outcome {
        HostOutcome::Started { id } => {
            writeln!(out, "=== [{label}] {id} started")?;
        }
        HostOutcome::Failed { id, message } => {
            let (first, rest) = split_message(message);
            match id {
                Some(id) => writeln!(out, "=== [{label}] {id} error: {first}")?,
                None => writeln!(out, "=== [{label}] error: {first}")?,
            }
            write_text(out, rest)?;
        }
        HostOutcome::Finished(f) => {
            let info = &f.info;
            let (first, rest) = split_message(&info.message);
            let failure = !matches!(info.reason, Some(RunEnd::Exited));
            if info.id.is_empty() {
                // Refused before the server registered it.
                writeln!(out, "=== [{label}] {}: {first}", result_text(info))?;
                write_text(out, rest)?;
            } else {
                let mut header = format!("=== [{label}] {} {}", info.id, result_text(info));
                if let Some(ms) = info.duration_ms {
                    header.push_str(&format!(", {}", format_duration(ms)));
                }
                header.push_str(&format!(", {}", plural_lines(info.output_lines)));
                if info.truncated {
                    header.push_str(", log truncated");
                }
                let all_cmd = format!("loomtty runs log {} --all", address(host, &info.id));
                match (&f.output, &f.output_error) {
                    (Some(o), _) if !o.from_start => {
                        header.push_str(&format!(" (last {} shown; all: {all_cmd})", o.lines()))
                    }
                    (None, Some(_)) => header.push_str(&format!(" (output not read; {all_cmd})")),
                    _ => {}
                }
                if failure && !first.is_empty() {
                    header.push_str(&format!(": {first}"));
                }
                writeln!(out, "{header}")?;
                if failure {
                    write_text(out, rest)?;
                } else {
                    write_text(out, info.message.trim_end())?;
                }
                if let Some(o) = &f.output {
                    write_text(out, &o.text)?;
                }
                if !f.changed_files.is_empty() {
                    writeln!(
                        out,
                        "=== [{label}] the run changed {} file(s) in the build directory:",
                        f.changed_files.len()
                    )?;
                    for path in &f.changed_files {
                        writeln!(out, "  {path}")?;
                    }
                }
            }
        }
    }
    writeln!(out, "=== [{label}] end")
}

/// What `run --pipe` (and `runs wait` of a `--pipe` run) says on stderr
/// besides the program's own stderr: why the run did not simply exit, a
/// message from the server, or why the output could not be read. Every
/// line starts with `loomtty: `.
pub(crate) fn pipe_notes(host: Option<&str>, outcome: &HostOutcome) -> Vec<String> {
    let label = host.unwrap_or("local");
    let mut notes = Vec::new();
    match outcome {
        HostOutcome::Started { .. } => {}
        HostOutcome::Failed { id, message } => {
            let what = match id {
                Some(id) => format!("[{label}] {id} error"),
                None => format!("[{label}] error"),
            };
            notes.push(format!("{what}: {}", message.trim_end()));
        }
        HostOutcome::Finished(f) => {
            let info = &f.info;
            let exited = matches!(info.reason, Some(RunEnd::Exited)) && info.exit_code.is_some();
            let message = info.message.trim_end();
            if !exited || !message.is_empty() {
                let mut line = if info.id.is_empty() {
                    format!("[{label}] {}", result_text(info))
                } else {
                    format!("[{label}] {} {}", info.id, result_text(info))
                };
                if !message.is_empty() {
                    line.push_str(&format!(": {message}"));
                }
                notes.push(line);
            }
            if info.truncated {
                notes.push(format!(
                    "[{label}] {} output over 64 MiB per stream was dropped",
                    info.id
                ));
            }
            if let Some(e) = &f.output_error {
                notes.push(format!(
                    "[{label}] {} the output could not be read ({e}); to read it: \
                     loomtty runs log {}",
                    info.id,
                    address(host, &info.id)
                ));
            }
        }
    }
    notes
        .into_iter()
        .flat_map(|n| {
            n.lines()
                .map(|l| format!("loomtty: {l}"))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// `run --json`: one object per host.
pub(crate) fn host_json(host: Option<&str>, outcome: &HostOutcome) -> serde_json::Value {
    let host = host.unwrap_or("local");
    match outcome {
        HostOutcome::Started { id } => serde_json::json!({
            "host": host,
            "id": id,
            "state": null,
            "reason": null,
            "exit_code": null,
            "duration_ms": null,
            "output_lines": null,
            "output_bytes": null,
            "truncated": false,
            "message": "",
            "changed_files": [],
            "output": null,
        }),
        HostOutcome::Failed { id, message } => serde_json::json!({
            "host": host,
            "id": id,
            "state": null,
            "reason": null,
            "exit_code": null,
            "duration_ms": null,
            "output_lines": null,
            "output_bytes": null,
            "truncated": false,
            "message": message,
            "changed_files": [],
            "output": null,
        }),
        HostOutcome::Finished(f) => {
            let info = &f.info;
            let mut message = info.message.clone();
            if let Some(e) = &f.output_error {
                if !message.is_empty() {
                    message.push('\n');
                }
                message.push_str(&format!("cannot read the output: {e}"));
            }
            serde_json::json!({
                "host": host,
                "id": if info.id.is_empty() { None } else { Some(&info.id) },
                "state": state_label(info.state),
                "reason": info.reason.map(reason_label),
                "exit_code": info.exit_code,
                "duration_ms": info.duration_ms,
                "output_lines": info.output_lines,
                "output_bytes": info.output_bytes,
                "truncated": info.truncated,
                "message": message,
                "changed_files": f.changed_files,
                "output": f.output.as_ref().map(|o| o.text.as_str()),
            })
        }
    }
}

/// `runs ls --json`: a run record.
pub(crate) fn info_json(info: &RunInfo) -> serde_json::Value {
    serde_json::json!({
        "id": info.id,
        "state": state_label(info.state),
        "reason": info.reason.map(reason_label),
        "exit_code": info.exit_code,
        "command": info.command,
        "cwd": info.cwd,
        "session": info.session,
        "started_ms": info.started_ms,
        "duration_ms": info.duration_ms,
        "output_bytes": info.output_bytes,
        "output_lines": info.output_lines,
        "truncated": info.truncated,
        "message": info.message,
        "pipe": info.streams.map(|s| serde_json::json!({
            "stdout_bytes": s.stdout_bytes,
            "stderr_bytes": s.stderr_bytes,
        })),
    })
}

/// `runs ls`: a table, newest first as the server sent it.
pub(crate) fn write_list(
    out: &mut dyn Write,
    runs: &[RunInfo],
    fmt_time: &dyn Fn(u64) -> String,
) -> io::Result<()> {
    if runs.is_empty() {
        return writeln!(out, "no runs");
    }
    let rows: Vec<[String; 6]> = runs
        .iter()
        .map(|r| {
            [
                r.id.clone(),
                result_text(r),
                fmt_time(r.started_ms),
                r.duration_ms
                    .map_or_else(|| "-".to_string(), format_duration),
                // A `--pipe` run has no lines of text.
                match r.streams {
                    Some(_) => "pipe".to_string(),
                    None => r.output_lines.to_string(),
                },
                r.command.clone(),
            ]
        })
        .collect();
    let headers = ["ID", "RESULT", "STARTED", "TIME", "LINES", "COMMAND"];
    let widths: Vec<usize> = (0..5)
        .map(|i| {
            rows.iter()
                .map(|r| r[i].chars().count())
                .chain([headers[i].len()])
                .max()
                .unwrap_or(0)
        })
        .collect();
    let line = |cells: [&str; 6]| {
        let mut s = String::new();
        for i in 0..5 {
            s.push_str(&format!("{:<w$}  ", cells[i], w = widths[i]));
        }
        s.push_str(cells[5]);
        s
    };
    writeln!(out, "{}", line(headers))?;
    for r in &rows {
        writeln!(out, "{}", line([&r[0], &r[1], &r[2], &r[3], &r[4], &r[5]]))?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn info(id: &str, reason: Option<RunEnd>, exit_code: Option<i32>) -> RunInfo {
        RunInfo {
            id: id.into(),
            state: if reason.is_some() {
                RunState::Finished
            } else {
                RunState::Running
            },
            reason,
            exit_code,
            command: "cargo test".into(),
            cwd: "/b/main".into(),
            session: "jobs".into(),
            started_ms: 1_000,
            duration_ms: reason.map(|_| 42_100),
            output_bytes: 2_000,
            output_lines: 1234,
            truncated: false,
            message: String::new(),
            streams: None,
        }
    }

    fn finished(info: RunInfo, output: Option<Output>) -> HostOutcome {
        HostOutcome::Finished(Box::new(Finished {
            info,
            changed_files: vec![],
            output,
            output_error: None,
            pipe: None,
        }))
    }

    fn render(host: Option<&str>, outcome: &HostOutcome) -> String {
        let mut out = Vec::new();
        write_block(&mut out, host, outcome).unwrap();
        String::from_utf8(out).unwrap()
    }

    const ID: &str = "k3f9a2b8c1d0";

    #[test]
    fn exit_codes_follow_the_reason() {
        let code = |reason, exit| finished_exit_code(&info(ID, reason, exit));
        assert_eq!(code(Some(RunEnd::Exited), Some(0)), 0);
        assert_eq!(code(Some(RunEnd::Exited), Some(3)), 3);
        // The command's own 125/126 stays the command's code.
        assert_eq!(code(Some(RunEnd::Exited), Some(125)), 125);
        assert_eq!(code(Some(RunEnd::Exited), None), EXIT_LOOMTTY);
        assert_eq!(code(Some(RunEnd::TimedOut), Some(1)), EXIT_TIMED_OUT);
        assert_eq!(code(Some(RunEnd::StartFailed), None), EXIT_START_FAILED);
        for reason in [
            RunEnd::Stopped,
            RunEnd::PaneClosed,
            RunEnd::TreeFailed,
            RunEnd::ServerRestarted,
        ] {
            assert_eq!(code(Some(reason), Some(0)), EXIT_LOOMTTY, "{reason:?}");
        }
        assert_eq!(code(None, None), EXIT_LOOMTTY);
        assert_eq!(
            outcome_exit_code(&HostOutcome::Started { id: ID.into() }),
            0
        );
        assert_eq!(
            outcome_exit_code(&HostOutcome::Failed {
                id: None,
                message: "x".into()
            }),
            EXIT_LOOMTTY
        );
    }

    #[test]
    fn several_hosts_take_the_first_non_zero_code() {
        assert_eq!(combined_exit_code([0, 0, 0]), 0);
        assert_eq!(combined_exit_code([0, 3, 1]), 3);
        assert_eq!(combined_exit_code([125, 3]), 125);
        assert_eq!(combined_exit_code([]), 0);
    }

    #[test]
    fn exit_codes_never_wrap_to_success() {
        assert_eq!(process_exit_code(0), 0);
        assert_eq!(process_exit_code(2), 2);
        if cfg!(unix) {
            assert_eq!(process_exit_code(256), 1);
        } else {
            assert_eq!(process_exit_code(256), 256);
        }
    }

    #[test]
    fn labels_are_lowercase_snake_case() {
        let reasons = [
            RunEnd::Exited,
            RunEnd::TimedOut,
            RunEnd::Stopped,
            RunEnd::PaneClosed,
            RunEnd::StartFailed,
            RunEnd::TreeFailed,
            RunEnd::ServerRestarted,
        ]
        .map(reason_label);
        assert_eq!(
            reasons,
            [
                "exited",
                "timed_out",
                "stopped",
                "pane_closed",
                "start_failed",
                "tree_failed",
                "server_restarted"
            ]
        );
        let states = [
            RunState::Preparing,
            RunState::Running,
            RunState::Draining,
            RunState::Finishing,
            RunState::Finished,
        ]
        .map(state_label);
        assert_eq!(
            states,
            ["preparing", "running", "draining", "finishing", "finished"]
        );
    }

    #[test]
    fn durations() {
        assert_eq!(format_duration(42_100), "42.1s");
        assert_eq!(format_duration(0), "0.0s");
        assert_eq!(format_duration(182_000), "3m02s");
        assert_eq!(format_duration(3_725_000), "1h02m05s");
    }

    #[test]
    fn a_successful_run_shows_its_tail_and_how_to_get_the_rest() {
        let text = (1..=200).map(|i| format!("line {i}\n")).collect::<String>();
        let outcome = finished(
            info(ID, Some(RunEnd::Exited), Some(0)),
            Some(Output {
                text,
                from_start: false,
            }),
        );
        let shown = render(Some("build"), &outcome);
        let mut lines = shown.lines();
        assert_eq!(
            lines.next().unwrap(),
            "=== [build] k3f9a2b8c1d0 exit 0, 42.1s, 1234 lines (last 200 shown; all: \
             loomtty runs log build:k3f9a2b8c1d0 --all)"
        );
        assert_eq!(lines.next().unwrap(), "line 1");
        assert_eq!(shown.lines().last().unwrap(), "=== [build] end");
        assert_eq!(shown.lines().count(), 202);
    }

    #[test]
    fn the_whole_output_needs_no_hint_and_local_runs_have_bare_ids() {
        let mut i = info(ID, Some(RunEnd::Exited), Some(2));
        i.output_lines = 1;
        let outcome = finished(
            i,
            Some(Output {
                text: "only line".into(),
                from_start: true,
            }),
        );
        assert_eq!(
            render(None, &outcome),
            "=== [local] k3f9a2b8c1d0 exit 2, 42.1s, 1 line\nonly line\n=== [local] end\n"
        );
    }

    #[test]
    fn failures_carry_the_reason_and_message_in_the_header() {
        let mut i = info(ID, Some(RunEnd::TreeFailed), None);
        i.duration_ms = Some(1_500);
        i.output_lines = 3;
        i.message = "checkout failed\nfatal: details".into();
        let outcome = finished(i, None);
        assert_eq!(
            render(Some("mac"), &outcome),
            "=== [mac] k3f9a2b8c1d0 tree checkout failed, 1.5s, 3 lines: checkout failed\n\
             fatal: details\n=== [mac] end\n"
        );

        let mut i = info(ID, Some(RunEnd::TimedOut), None);
        i.message = "timed out after 10 s".into();
        i.truncated = true;
        let text = render(Some("mac"), &finished(i, None));
        assert!(
            text.starts_with(
                "=== [mac] k3f9a2b8c1d0 timed out, 42.1s, 1234 lines, log truncated: \
                 timed out after 10 s\n"
            ),
            "{text}"
        );
    }

    #[test]
    fn a_refused_start_has_no_id() {
        let mut i = info("", Some(RunEnd::StartFailed), None);
        i.output_bytes = 0;
        i.message = "program not found: carg".into();
        assert_eq!(
            render(Some("build"), &finished(i, None)),
            "=== [build] failed to start: program not found: carg\n=== [build] end\n"
        );
    }

    #[test]
    fn loomtty_failures_and_lost_output() {
        let text = render(
            Some("build"),
            &HostOutcome::Failed {
                id: None,
                message: "tree delivery failed: git push failed:\nfatal: no such repo".into(),
            },
        );
        assert_eq!(
            text,
            "=== [build] error: tree delivery failed: git push failed:\nfatal: no such repo\n\
             === [build] end\n"
        );
        let text = render(
            Some("build"),
            &HostOutcome::Failed {
                id: Some(ID.into()),
                message: "connection closed".into(),
            },
        );
        assert!(text.starts_with("=== [build] k3f9a2b8c1d0 error: connection closed\n"));

        let outcome = HostOutcome::Finished(Box::new(Finished {
            info: info(ID, Some(RunEnd::Exited), Some(0)),
            changed_files: vec!["Cargo.lock".into()],
            output: None,
            output_error: Some("closed".into()),
            pipe: None,
        }));
        let text = render(Some("build"), &outcome);
        assert!(
            text.starts_with(
                "=== [build] k3f9a2b8c1d0 exit 0, 42.1s, 1234 lines (output not read; \
                 loomtty runs log build:k3f9a2b8c1d0 --all)\n"
            ),
            "{text}"
        );
        assert!(text.contains("changed 1 file(s)"), "{text}");
        assert!(text.contains("\n  Cargo.lock\n"), "{text}");
    }

    #[test]
    fn json_objects_have_one_shape() {
        let keys = |v: &serde_json::Value| {
            let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
            k.sort();
            k
        };
        let expected = {
            let mut k: Vec<String> = [
                "host",
                "id",
                "state",
                "reason",
                "exit_code",
                "duration_ms",
                "output_lines",
                "output_bytes",
                "truncated",
                "message",
                "changed_files",
                "output",
            ]
            .map(String::from)
            .to_vec();
            k.sort();
            k
        };
        let done = HostOutcome::Finished(Box::new(Finished {
            info: info(ID, Some(RunEnd::Exited), Some(0)),
            changed_files: vec!["a".into()],
            output: Some(Output {
                text: "hi\n".into(),
                from_start: true,
            }),
            output_error: None,
            pipe: None,
        }));
        let v = host_json(Some("build"), &done);
        assert_eq!(keys(&v), expected);
        assert_eq!(
            v,
            serde_json::json!({
                "host": "build",
                "id": ID,
                "state": "finished",
                "reason": "exited",
                "exit_code": 0,
                "duration_ms": 42100,
                "output_lines": 1234,
                "output_bytes": 2000,
                "truncated": false,
                "message": "",
                "changed_files": ["a"],
                "output": "hi\n",
            })
        );
        let failed = HostOutcome::Failed {
            id: Some(ID.into()),
            message: "lost".into(),
        };
        let v = host_json(None, &failed);
        assert_eq!(keys(&v), expected);
        assert_eq!(v["host"], "local");
        assert_eq!(v["reason"], serde_json::Value::Null);
        assert_eq!(v["message"], "lost");
        let v = host_json(None, &HostOutcome::Started { id: ID.into() });
        assert_eq!(keys(&v), expected);
        assert_eq!(v["id"], ID);

        let mut refused = info("", Some(RunEnd::StartFailed), None);
        refused.message = "bad".into();
        let v = host_json(Some("b"), &finished(refused, None));
        assert_eq!(v["id"], serde_json::Value::Null);
        assert_eq!(v["reason"], "start_failed");
        assert_eq!(v["output"], serde_json::Value::Null);
    }

    #[test]
    fn list_is_a_table() {
        let mut out = Vec::new();
        let runs = vec![
            info(ID, Some(RunEnd::Exited), Some(0)),
            info("aaaaaaaaaaaa", None, None),
        ];
        write_list(&mut out, &runs, &|ms| format!("t{ms}")).unwrap();
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(
            lines[0].starts_with("ID            RESULT   STARTED"),
            "{text}"
        );
        assert!(
            lines[1].starts_with("k3f9a2b8c1d0  exit 0   t1000"),
            "{text}"
        );
        assert!(lines[1].ends_with("cargo test"), "{text}");
        assert!(
            lines[2].starts_with("aaaaaaaaaaaa  running  t1000    -"),
            "{text}"
        );
        let mut out = Vec::new();
        write_list(&mut out, &[], &|_| String::new()).unwrap();
        assert_eq!(out, b"no runs\n");
    }

    #[test]
    fn pipe_notes_say_only_what_the_exit_code_does_not() {
        use loom_protocol::message::RunStreams;
        let piped = |reason, exit| {
            let mut i = info(ID, reason, exit);
            i.streams = Some(RunStreams::default());
            i
        };
        // Exited with a code: nothing to add.
        for code in [0, 3] {
            let outcome = finished(piped(Some(RunEnd::Exited), Some(code)), None);
            assert!(pipe_notes(Some("mac"), &outcome).is_empty());
        }
        let mut i = piped(Some(RunEnd::TimedOut), None);
        i.message = "timed out after 10 s".into();
        assert_eq!(
            pipe_notes(Some("mac"), &finished(i, None)),
            ["loomtty: [mac] k3f9a2b8c1d0 timed out: timed out after 10 s"]
        );
        let mut i = piped(Some(RunEnd::Exited), Some(0));
        i.message = "the output was still open\nsecond line".into();
        i.truncated = true;
        assert_eq!(
            pipe_notes(None, &finished(i, None)),
            [
                "loomtty: [local] k3f9a2b8c1d0 exit 0: the output was still open",
                "loomtty: second line",
                "loomtty: [local] k3f9a2b8c1d0 output over 64 MiB per stream was dropped",
            ]
        );
        let mut refused = piped(Some(RunEnd::StartFailed), None);
        refused.id = String::new();
        refused.message = "program \"x\" was not found in PATH".into();
        assert_eq!(
            pipe_notes(Some("mac"), &finished(refused, None)),
            ["loomtty: [mac] failed to start: program \"x\" was not found in PATH"]
        );
        let lost = HostOutcome::Finished(Box::new(Finished {
            info: piped(Some(RunEnd::Exited), Some(0)),
            changed_files: vec![],
            output: None,
            output_error: Some("closed".into()),
            pipe: None,
        }));
        assert_eq!(
            pipe_notes(Some("mac"), &lost),
            [
                "loomtty: [mac] k3f9a2b8c1d0 the output could not be read (closed); to read it: \
                 loomtty runs log mac:k3f9a2b8c1d0"
            ]
        );
        let failed = HostOutcome::Failed {
            id: None,
            message: "the server at mac is loomtty 0.4.0; --pipe needs 0.5.0 or newer".into(),
        };
        assert_eq!(
            pipe_notes(Some("mac"), &failed),
            [
                "loomtty: [mac] error: the server at mac is loomtty 0.4.0; --pipe needs 0.5.0 or newer"
            ]
        );
    }

    #[test]
    fn a_pipe_run_lists_as_pipe() {
        let mut i = info(ID, Some(RunEnd::Exited), Some(0));
        i.streams = Some(loom_protocol::message::RunStreams {
            stdout_bytes: 41,
            stderr_bytes: 0,
        });
        let mut out = Vec::new();
        write_list(&mut out, std::slice::from_ref(&i), &|ms| format!("t{ms}")).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.lines().nth(1).unwrap().contains(" pipe "), "{text}");
        assert_eq!(
            info_json(&i)["pipe"],
            serde_json::json!({"stdout_bytes": 41, "stderr_bytes": 0})
        );
        assert_eq!(
            info_json(&info(ID, None, None))["pipe"],
            serde_json::Value::Null
        );
    }
}
