//! Run-pane tests. Real-PTY tests start this test binary itself as the
//! child: with `LOOM_RUN_TEST_HELPER` set, [`run_test_helper`] acts as a
//! small portable program (print its argv, print and exit, sleep, start a
//! grandchild, ...), so the same tests run on Unix and on Windows ConPTY.

use super::*;
use crate::pty::TreeKillStatus;
use crate::run::{RunCommand, prepare_run_command};
use std::io::Write as _;
use std::time::{Duration, Instant};

const HELPER_ENV: &str = "LOOM_RUN_TEST_HELPER";
const HELPER_TEST: &str = "pane::run_tests::run_test_helper";

/// Entry point of the helper child. A no-op in a normal test run.
#[test]
fn run_test_helper() {
    let Ok(mode) = std::env::var(HELPER_ENV) else {
        return;
    };
    let n: usize = std::env::var("LOOM_RUN_TEST_N")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3);
    let code: i32 = std::env::var("LOOM_RUN_TEST_CODE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    // libtest already printed "test <name> ... " on the current line.
    writeln!(out).unwrap();
    match mode.as_str() {
        "argv" => {
            let args: Vec<String> = std::env::args().collect();
            let start = args
                .iter()
                .position(|a| a == "--")
                .map_or(args.len(), |i| i + 1);
            for arg in &args[start..] {
                writeln!(out, "ARG:{}", hex(arg.as_bytes())).unwrap();
            }
            writeln!(out, "ARGS-END").unwrap();
        }
        "env-path" => {
            let path = std::env::var("PATH").unwrap_or_default();
            writeln!(out, "PATH {}", hex(path.as_bytes())).unwrap();
        }
        "print-exit" => {
            for i in 0..n {
                writeln!(out, "line-{i}").unwrap();
            }
        }
        "quiet-exit" => {
            writeln!(out, "before-sleep").unwrap();
            out.flush().unwrap();
            std::thread::sleep(Duration::from_millis(1500));
        }
        "sleep" => {
            out.flush().unwrap();
            std::thread::sleep(Duration::from_secs(60));
        }
        #[cfg(unix)]
        "sleep-ignore-term" => {
            unsafe { libc::signal(libc::SIGTERM, libc::SIG_IGN) };
            out.flush().unwrap();
            std::thread::sleep(Duration::from_secs(60));
        }
        "tree" | "tree-stubborn" => {
            let grandchild_mode = if mode == "tree" {
                "sleep"
            } else {
                "sleep-ignore-term"
            };
            // The grandchild must outlive this process; it is never waited on.
            #[allow(clippy::zombie_processes)]
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(helper_args(&[]))
                .env(HELPER_ENV, grandchild_mode)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn grandchild");
            writeln!(out, "GRANDCHILD {}", child.id()).unwrap();
            out.flush().unwrap();
            std::thread::sleep(Duration::from_secs(60));
        }
        other => panic!("unknown helper mode {other}"),
    }
    out.flush().unwrap();
    drop(out);
    std::process::exit(code);
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// libtest arguments that run only [`run_test_helper`]; `extra` follows
/// `--`, where libtest takes it as (non-matching) filters.
fn helper_args(extra: &[&str]) -> Vec<String> {
    let mut args = vec![
        "--exact".to_string(),
        "--nocapture".to_string(),
        "--test-threads=1".to_string(),
        HELPER_TEST.to_string(),
        "--".to_string(),
    ];
    args.extend(extra.iter().map(|s| s.to_string()));
    args
}

fn helper_command(mode: &str, extra: &[&str], env: &[(&str, &str)]) -> RunCommand {
    let exe = std::env::current_exe().unwrap();
    let mut argv = vec![exe.to_string_lossy().into_owned()];
    argv.extend(helper_args(extra));
    let mut run_env = vec![(HELPER_ENV.to_string(), mode.to_string())];
    run_env.extend(env.iter().map(|(k, v)| (k.to_string(), v.to_string())));
    let cwd = std::env::temp_dir();
    prepare_run_command(&argv, &cwd, &run_env).expect("prepare helper command")
}

fn helper_pane(mode: &str, extra: &[&str], env: &[(&str, &str)], cols: u16, rows: u16) -> Pane {
    let command = helper_command(mode, extra, env);
    // macOS `openpty` is not thread-safe (it goes through `ptsname`'s
    // static buffer) and fails now and then when tests open PTYs in
    // parallel. The server opens PTYs on one thread; tests retry.
    let mut attempt = 0;
    loop {
        match Pane::new_run(1, cols, rows, &command, None) {
            Ok(pane) => return pane,
            Err(e) if attempt < 5 => {
                attempt += 1;
                eprintln!("create run pane failed ({e:#}), retrying");
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("create run pane: {e:#}"),
        }
    }
}

/// Pane fed only with synthetic bytes through `process_chunks`; its child
/// sleeps and its real output is never read.
fn idle_run_pane(cols: u16, rows: u16) -> Pane {
    helper_pane("sleep", &[], &[], cols, rows)
}

fn feed(pane: &mut Pane, bytes: &[u8]) {
    pane.process_chunks(&[bytes.to_vec()]);
}

fn lines(range: std::ops::Range<usize>, prefix: &str) -> String {
    range.map(|i| format!("{prefix}{i}\r\n")).collect()
}

fn expected(range: std::ops::Range<usize>, prefix: &str) -> String {
    range.map(|i| format!("{prefix}{i}\n")).collect()
}

/// Drive a real run pane until it is done; returns all harvested text
/// (including the final flush) and the exit code.
fn run_to_end(pane: &mut Pane, timeout: Duration) -> (String, i32) {
    let deadline = Instant::now() + timeout;
    let mut text = String::new();
    loop {
        pane.process_pty_output();
        text.push_str(&pane.take_run_output().text);
        if let Some(RunPaneStatus::Done { exit_code }) = pane.run_status() {
            text.push_str(&pane.finish_run_output().text);
            return (text, exit_code);
        }
        assert!(
            Instant::now() < deadline,
            "run pane not done after {timeout:?}; status {:?}; text so far:\n{text}",
            pane.run_status()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

// ── Harvesting (synthetic bytes) ────────────────────────────────────

#[test]
fn harvest_joins_soft_wrapped_lines() {
    let mut pane = idle_run_pane(10, 3);
    let long = "a".repeat(25);
    feed(
        &mut pane,
        format!("{long}\r\n{}", lines(0..5, "x")).as_bytes(),
    );
    let out = pane.finish_run_output();
    assert_eq!(out.text, format!("{long}\n{}", expected(0..5, "x")));
    assert_eq!(out.lost_lines, 0);
}

#[test]
fn harvest_keeps_a_wrap_pending_across_takes() {
    let mut pane = idle_run_pane(10, 2);
    feed(&mut pane, "a".repeat(15).as_bytes());
    feed(&mut pane, b"\r\n");
    let first = pane.take_run_output().text;
    assert_eq!(
        first,
        "a".repeat(10),
        "first half waits for its continuation"
    );
    feed(&mut pane, b"\r\n");
    let second = pane.take_run_output().text;
    assert_eq!(format!("{first}{second}"), format!("{}\n", "a".repeat(15)));
}

#[test]
fn harvest_closes_a_pending_wrap_when_history_is_cleared() {
    let mut pane = idle_run_pane(10, 2);
    feed(&mut pane, format!("{}\r\n", "a".repeat(15)).as_bytes());
    feed(&mut pane, b"\x1b[3J");
    feed(&mut pane, b"zz\r\n");
    let out = pane.finish_run_output();
    assert_eq!(
        out.text,
        format!("{}\n{}\nzz\n", "a".repeat(10), "a".repeat(5))
    );
}

#[test]
fn harvest_keeps_tabs_and_trims_trailing_spaces() {
    let mut pane = idle_run_pane(40, 4);
    feed(&mut pane, b"a\tb\r\n\tindented   \r\nc\t\r\n");
    let out = pane.finish_run_output();
    assert_eq!(out.text, "a\tb\n\tindented\nc\t\n");
}

#[test]
fn harvest_emits_wide_characters_once() {
    let mut pane = idle_run_pane(20, 3);
    feed(&mut pane, "中文 ok\r\n".as_bytes());
    assert_eq!(pane.finish_run_output().text, "中文 ok\n");
}

#[test]
fn harvest_logs_the_final_state_of_a_progress_bar() {
    let mut pane = idle_run_pane(40, 4);
    feed(
        &mut pane,
        b"progress  10%\rprogress  50%\rprogress 100%\r\ndone\r\n",
    );
    assert_eq!(pane.finish_run_output().text, "progress 100%\ndone\n");
}

#[test]
fn harvest_collects_more_output_than_fits_on_screen() {
    let mut pane = idle_run_pane(20, 5);
    for i in 0..50 {
        feed(&mut pane, format!("row{i}\r\n").as_bytes());
    }
    let mut text = pane.take_run_output().text;
    text.push_str(&pane.finish_run_output().text);
    assert_eq!(text, expected(0..50, "row"));
}

#[test]
fn harvest_loses_nothing_from_a_100k_line_burst() {
    let mut pane = idle_run_pane(80, 24);
    // One 600 KiB chunk: far more rows than the 10 000-row history, fed in
    // 4 KiB pieces.
    feed(&mut pane, lines(0..100_000, "n").as_bytes());
    let out = pane.finish_run_output();
    assert_eq!(out.lost_lines, 0);
    assert!(
        out.text == expected(0..100_000, "n"),
        "lines missing or reordered"
    );
}

#[test]
fn harvest_resyncs_after_csi_3j_in_the_same_chunk() {
    let mut pane = idle_run_pane(20, 5);
    let mut bytes = lines(0..20, "l");
    // `clear` on Unix: home, erase screen in place, erase history.
    bytes.push_str("\x1b[H\x1b[2J\x1b[3J");
    bytes.push_str(&lines(0..20, "m"));
    feed(&mut pane, bytes.as_bytes());
    let out = pane.finish_run_output();
    // l0..l15 were in history and are read before CSI 3 J; l16..l19 were
    // on screen and erased in place by CSI 2 J (not pushed to history).
    assert_eq!(
        out.text,
        format!("{}{}", expected(0..16, "l"), expected(0..20, "m"))
    );
}

#[test]
fn harvest_resyncs_after_reset() {
    let mut pane = idle_run_pane(20, 5);
    let mut bytes = lines(0..10, "a");
    bytes.push_str("\x1bc");
    bytes.push_str(&lines(0..10, "b"));
    feed(&mut pane, bytes.as_bytes());
    let text = pane.finish_run_output().text;
    assert!(text.starts_with(&expected(0..6, "a")), "{text}");
    assert!(text.ends_with(&expected(0..10, "b")), "{text}");
}

#[test]
fn harvest_survives_resizes_mid_stream() {
    let mut pane = idle_run_pane(30, 10);
    feed(&mut pane, lines(0..30, "r").as_bytes());
    pane.resize(30, 5);
    feed(&mut pane, lines(30..60, "r").as_bytes());
    pane.resize(30, 8);
    feed(&mut pane, lines(60..90, "r").as_bytes());
    pane.resize(25, 8);
    feed(&mut pane, lines(90..120, "r").as_bytes());
    let mut text = pane.take_run_output().text;
    text.push_str(&pane.finish_run_output().text);
    // Every line appears, in order; a grow may repeat the rows it pulled
    // back from history (documented), nothing may be missing.
    let mut next = 0;
    for line in text.lines() {
        let n: usize = line.trim_start_matches('r').parse().expect(line);
        assert!(n <= next, "line r{next} missing before {line}:\n{text}");
        if n == next {
            next += 1;
        }
    }
    assert_eq!(next, 120, "lines missing:\n{text}");
}

#[test]
fn harvest_skips_the_alternate_screen() {
    let mut pane = idle_run_pane(20, 5);
    let mut bytes = String::from("before\r\n\x1b[?1049h");
    bytes.push_str(&lines(0..50, "tui"));
    bytes.push_str("\x1b[?1049lafter\r\n");
    feed(&mut pane, bytes.as_bytes());
    assert_eq!(pane.finish_run_output().text, "before\nafter\n");
}

#[test]
fn harvest_reads_history_written_right_before_the_alternate_screen() {
    let mut pane = idle_run_pane(20, 5);
    let mut bytes = lines(0..20, "p");
    bytes.push_str("\x1b[?1049hframe");
    feed(&mut pane, bytes.as_bytes());
    // Still in the alternate screen at the end: its last frame closes the
    // log. The frame starts at the primary cursor row (4), and the primary
    // screen rows p16..p19 are not reachable from there.
    let text = pane.finish_run_output().text;
    assert_eq!(text, format!("{}\n\n\n\nframe\n", expected(0..16, "p")));
}

#[test]
fn harvest_marks_lines_lost_beyond_the_history() {
    let mut pane = idle_run_pane(20, 5);
    pane.term.grid_mut().update_history(10);
    feed(&mut pane, lines(0..2000, "z").as_bytes());
    let out = pane.finish_run_output();
    assert!(out.lost_lines > 0);
    let markers: u64 = out
        .text
        .lines()
        .filter_map(|l| l.strip_prefix("--- loomtty: "))
        .map(|l| {
            l.trim_end_matches(" lines lost ---")
                .parse::<u64>()
                .unwrap()
        })
        .sum();
    assert_eq!(markers, out.lost_lines);
    // Lost + kept rows account for every line.
    let kept = out.text.lines().filter(|l| l.starts_with('z')).count() as u64;
    assert_eq!(kept + out.lost_lines, 2000);
    assert!(out.text.ends_with("z1999\n"));
}

#[test]
fn screen_text_is_a_non_consuming_snapshot() {
    let mut pane = idle_run_pane(10, 6);
    feed(
        &mut pane,
        format!("one\r\n{}\r\n\r\n", "w".repeat(14)).as_bytes(),
    );
    let screen = pane.run_screen_text();
    assert_eq!(screen, format!("one\n{}\n", "w".repeat(14)));
    assert_eq!(pane.run_screen_text(), screen);
    assert_eq!(pane.take_run_output().text, "");
    assert_eq!(pane.finish_run_output().text, screen);
    // Harvesting is over after the final flush.
    feed(&mut pane, lines(0..20, "late").as_bytes());
    assert_eq!(pane.finish_run_output().text, "");
}

#[test]
fn stopped_harvest_collects_nothing_more() {
    let mut pane = idle_run_pane(20, 3);
    feed(&mut pane, lines(0..5, "k").as_bytes());
    pane.stop_run_harvest();
    feed(&mut pane, lines(5..10, "k").as_bytes());
    let mut text = pane.take_run_output().text;
    text.push_str(&pane.finish_run_output().text);
    assert_eq!(text, expected(0..3, "k"));
}

#[test]
fn feed_pieces_cut_at_size_and_around_barriers() {
    let data = vec![b'x'; RUN_FEED_SLICE * 2 + 10];
    let sizes: Vec<usize> = run::feed_pieces(&data).map(<[u8]>::len).collect();
    assert_eq!(sizes, vec![RUN_FEED_SLICE, RUN_FEED_SLICE, 10]);
    let pieces: Vec<&[u8]> = run::feed_pieces(b"ab\x1b[3Jcd\x1b[1mef").collect();
    assert_eq!(pieces, vec![&b"ab"[..], b"\x1b[3J", b"cd\x1b[1mef"]);
}

#[test]
fn ordinary_panes_have_no_run_state() {
    let shell = if cfg!(windows) { "cmd.exe" } else { "/bin/sh" };
    let mut pane = Pane::new(3, 20, 5, shell).expect("pane");
    assert!(!pane.is_run_pane());
    assert_eq!(pane.run_status(), None);
    assert_eq!(pane.take_run_output(), RunOutput::default());
    assert_eq!(pane.finish_run_output(), RunOutput::default());
    assert_eq!(pane.poll_kill_tree(), TreeKillStatus::Idle);
}

// ── Real child processes ────────────────────────────────────────────

#[test]
fn argv_reaches_the_child_verbatim() {
    let args = [
        "two words",
        "quote\"inside",
        "it's",
        "中文参数",
        "&",
        "",
        "back\\slash\\",
        "a&b|c>d",
        "%PATH%",
        "$HOME",
        "trailing space ",
    ];
    let mut pane = helper_pane("argv", &args, &[], 200, 24);
    let (text, code) = run_to_end(&mut pane, Duration::from_secs(30));
    assert_eq!(code, 0, "{text}");
    let got: Vec<String> = text
        .lines()
        .filter_map(|l| l.strip_prefix("ARG:"))
        .map(str::to_string)
        .collect();
    let want: Vec<String> = args.iter().map(|a| hex(a.as_bytes())).collect();
    assert_eq!(got, want, "{text}");
    assert!(text.contains("ARGS-END"), "{text}");
}

#[test]
fn child_receives_the_path_child_env_var_reports() {
    let mut pane = helper_pane("env-path", &[], &[], 250, 24);
    let (text, _) = run_to_end(&mut pane, Duration::from_secs(30));
    let got = text
        .lines()
        .find_map(|l| l.strip_prefix("PATH "))
        .unwrap_or_else(|| panic!("no PATH line in:\n{text}"));
    let want = crate::run::child_env_var(&[], "PATH")
        .map(|p| hex(p.to_string_lossy().as_bytes()))
        .unwrap_or_default();
    assert_eq!(got, want);
}

#[test]
fn quick_exit_loses_no_output() {
    for round in 0..15 {
        let mut pane = helper_pane(
            "print-exit",
            &[],
            &[("LOOM_RUN_TEST_N", "40"), ("LOOM_RUN_TEST_CODE", "7")],
            120,
            10,
        );
        let (text, code) = run_to_end(&mut pane, Duration::from_secs(30));
        assert_eq!(code, 7, "round {round}:\n{text}");
        let got: Vec<&str> = text.lines().filter(|l| l.starts_with("line-")).collect();
        let want: Vec<String> = (0..40).map(|i| format!("line-{i}")).collect();
        assert_eq!(got, want, "round {round}:\n{text}");
    }
}

#[test]
fn silent_exit_is_detected_by_polling() {
    let mut pane = helper_pane("quiet-exit", &[], &[("LOOM_RUN_TEST_CODE", "3")], 80, 10);
    let started = Instant::now();
    let (text, code) = run_to_end(&mut pane, Duration::from_secs(20));
    assert_eq!(code, 3);
    assert!(started.elapsed() >= Duration::from_millis(1400));
    assert!(text.contains("before-sleep"), "{text}");
    assert!(pane.is_exited());
}

#[test]
fn large_output_through_a_real_pty_is_complete() {
    let mut pane = helper_pane("print-exit", &[], &[("LOOM_RUN_TEST_N", "100000")], 80, 24);
    let (text, code) = run_to_end(&mut pane, Duration::from_secs(240));
    assert_eq!(code, 0);
    let got: Vec<&str> = text.lines().filter(|l| l.starts_with("line-")).collect();
    assert_eq!(got.len(), 100_000, "first missing near {:?}", {
        got.iter()
            .enumerate()
            .find(|(i, l)| **l != format!("line-{i}"))
            .map(|(i, l)| (i, l.to_string()))
    });
    assert!(
        got.iter()
            .enumerate()
            .all(|(i, l)| *l == format!("line-{i}"))
    );
}

fn grandchild_pid(pane: &mut Pane, text: &mut String) -> u32 {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        pane.process_pty_output();
        text.push_str(&pane.take_run_output().text);
        let all = format!("{text}{}", pane.run_screen_text());
        if let Some(pid) = all
            .lines()
            .find_map(|l| l.strip_prefix("GRANDCHILD "))
            .and_then(|p| p.trim().parse().ok())
        {
            return pid;
        }
        assert!(Instant::now() < deadline, "no GRANDCHILD line:\n{all}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

#[cfg(windows)]
fn process_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return false;
    }
    let mut code = 0u32;
    let ok = unsafe { GetExitCodeProcess(handle, &mut code) };
    unsafe { CloseHandle(handle) };
    ok != 0 && code == STILL_ACTIVE as u32
}

fn wait_dead(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while process_alive(pid) {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

fn kill_tree_to_end(pane: &mut Pane) -> Duration {
    let started = Instant::now();
    pane.begin_kill_tree();
    loop {
        pane.process_pty_output();
        let _ = pane.take_run_output();
        if pane.poll_kill_tree() == TreeKillStatus::Done {
            return started.elapsed();
        }
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "kill never finished"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn kill_tree_kills_a_grandchild() {
    let mut pane = helper_pane("tree", &[], &[], 80, 10);
    let mut text = String::new();
    let pid = grandchild_pid(&mut pane, &mut text);
    assert!(process_alive(pid));
    let took = kill_tree_to_end(&mut pane);
    assert!(
        wait_dead(pid, Duration::from_secs(2)),
        "grandchild {pid} survived"
    );
    let (_, _code) = run_to_end(&mut pane, Duration::from_secs(10));
    // A tree that dies on SIGTERM / TerminateJobObject does not wait out
    // the grace period, except on Linux, where the unreaped leader keeps
    // the group "non-empty" (see `Pty::poll_kill_tree`).
    if !cfg!(target_os = "linux") {
        assert!(took < Duration::from_millis(2500), "kill took {took:?}");
    }
}

#[cfg(unix)]
#[test]
fn kill_tree_escalates_to_sigkill_after_the_grace_period() {
    let mut pane = helper_pane("tree-stubborn", &[], &[], 80, 10);
    let mut text = String::new();
    let pid = grandchild_pid(&mut pane, &mut text);
    // Give the grandchild time to install its SIGTERM handler.
    std::thread::sleep(Duration::from_millis(300));
    let took = kill_tree_to_end(&mut pane);
    assert!(took >= crate::pty::TREE_KILL_GRACE, "kill took {took:?}");
    assert!(
        wait_dead(pid, Duration::from_secs(2)),
        "grandchild {pid} survived"
    );
    let _ = run_to_end(&mut pane, Duration::from_secs(10));
}

#[test]
fn kill_after_a_natural_exit_signals_nothing() {
    let mut pane = helper_pane("print-exit", &[], &[], 80, 10);
    let _ = run_to_end(&mut pane, Duration::from_secs(30));
    pane.begin_kill_tree();
    assert_eq!(pane.poll_kill_tree(), TreeKillStatus::Done);
}
