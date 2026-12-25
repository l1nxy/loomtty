//! Tests for `loomtty run`. Every test uses its own temporary runs
//! directory (and the module redirects session state to a scratch
//! directory); `--tree` tests only touch throwaway repositories created in
//! a temporary directory.

use super::*;
use crate::daemon::client::ClientState;
use crate::daemon::server::session_mgmt::session_list_for;
use bytes::Bytes;
use loom_term::pane::TerminalColors;
use std::fs;
use tempfile::TempDir;
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;

const CONTROL: &str = "__control__";
const REPLY_WAIT: Duration = Duration::from_secs(30);

/// Keep sessions these tests touch out of the user's real state dir.
fn isolate_state_dir() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let dir = std::env::temp_dir().join(format!("loom-run-tests-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        // SAFETY: set once, before any server task of this module runs; it
        // only redirects session files to a scratch directory.
        unsafe { std::env::set_var("LOOM_TEST_STATE_DIR", &dir) };
    });
}

struct Harness {
    state: Arc<Mutex<Server>>,
    tick: JoinHandle<()>,
    tmp: TempDir,
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.tick.abort();
    }
}

impl Harness {
    async fn new() -> Harness {
        isolate_state_dir();
        let tmp = tempfile::tempdir().unwrap();
        let notify = Arc::new(Notify::new());
        let mut server = Server::new("", 8.0, TerminalColors::default());
        server.session_config.restore_agents = false;
        server.runs.dir = tmp.path().join("runs");
        let wake = notify.clone();
        server.pty_notify = Some(Arc::new(move || wake.notify_one()));
        let state = Arc::new(Mutex::new(server));
        state.lock().await.runs.handle = Arc::downgrade(&state);
        let tick = tokio::spawn(crate::daemon::tick::run_tick_loop(
            state.clone(),
            Arc::new(Notify::new()),
            notify,
            Duration::from_millis(16),
        ));
        Harness { state, tick, tmp }
    }

    fn runs_dir(&self) -> PathBuf {
        self.tmp.path().join("runs")
    }

    async fn connect(&self, id: u64) -> mpsc::Receiver<Bytes> {
        let (tx, rx) = mpsc::channel(256);
        self.state
            .lock()
            .await
            .clients
            .insert(id, client_state(id, tx, CONTROL));
        rx
    }

    async fn request(&self, cid: u64, msg: ClientMessage) {
        let mut s = self.state.lock().await;
        let responses = s.handle_message(msg, cid);
        s.dispatch_responses(responses);
    }

    async fn start(&self, cid: u64, spec: RunSpec, wait: bool) {
        self.request(cid, ClientMessage::RunStart { spec, wait })
            .await;
    }

    /// The pane of an active run.
    async fn pane_of(&self, id: &str) -> PaneSlot {
        let deadline = Instant::now() + REPLY_WAIT;
        loop {
            if let Some(slot) = self
                .state
                .lock()
                .await
                .runs
                .active
                .get(id)
                .and_then(|r| r.pane.clone())
            {
                return slot;
            }
            assert!(Instant::now() < deadline, "run {id} never got a pane");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn query(&self, cid: u64, rx: &mut mpsc::Receiver<Bytes>, id: &str) -> Vec<RunInfo> {
        self.request(
            cid,
            ClientMessage::RunQuery {
                id: Some(id.to_string()),
                limit: 0,
            },
        )
        .await;
        match recv(rx).await {
            ServerMessage::RunList { runs } => runs,
            other => panic!("expected RunList, got {other:?}"),
        }
    }

    /// Poll `RunQuery` until the run is finished.
    async fn wait_finished(&self, cid: u64, rx: &mut mpsc::Receiver<Bytes>, id: &str) -> RunInfo {
        let deadline = Instant::now() + REPLY_WAIT;
        loop {
            let runs = self.query(cid, rx, id).await;
            if let Some(info) = runs.into_iter().next()
                && info.state == RunState::Finished
            {
                return info;
            }
            assert!(Instant::now() < deadline, "run {id} did not finish");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn log(
        &self,
        cid: u64,
        rx: &mut mpsc::Receiver<Bytes>,
        id: &str,
        range: RunLogRange,
    ) -> ServerMessage {
        self.request(
            cid,
            ClientMessage::RunLogRead {
                id: id.to_string(),
                range,
            },
        )
        .await;
        recv(rx).await
    }

    async fn tail(&self, cid: u64, rx: &mut mpsc::Receiver<Bytes>, id: &str) -> String {
        match self
            .log(
                cid,
                rx,
                id,
                RunLogRange::Tail {
                    lines: 100_000,
                    max_bytes: 0,
                },
            )
            .await
        {
            ServerMessage::RunLogChunk { data, .. } => data,
            other => panic!("expected RunLogChunk, got {other:?}"),
        }
    }
}

impl Harness {
    /// Wait until a running run's tail (log plus screen) shows `needle`.
    async fn wait_output(&self, cid: u64, rx: &mut mpsc::Receiver<Bytes>, id: &str, needle: &str) {
        let deadline = Instant::now() + REPLY_WAIT;
        while !self.tail(cid, rx, id).await.contains(needle) {
            assert!(Instant::now() < deadline, "{needle:?} never showed up");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

fn client_state(id: u64, tx: mpsc::Sender<Bytes>, session: &str) -> ClientState {
    ClientState {
        id,
        tx,
        damage: HashMap::new(),
        last_acked_generation: 0,
        max_input_seq: HashMap::new(),
        received_input_seq: HashMap::new(),
        history_sent: HashMap::new(),
        send_failures: 0,
        cell_width: 8.0,
        cell_height: 16.0,
        viewport_width: 1024.0,
        viewport_height: 768.0,
        session_name: session.to_string(),
        last_sent_cursor: HashMap::new(),
        flow: Default::default(),
        stall: Default::default(),
        flow_acked: None,
        peer_version: loom_protocol::codec::MIN_RUN_VERSION,
    }
}

fn decode(frame: &Bytes) -> ServerMessage {
    assert_eq!(frame[0], loom_protocol::codec::TAG_SERVER_MSG);
    assert!(frame.len() - 5 <= loom_protocol::codec::MAX_CONTROL_FRAME_LEN as usize);
    rmp_serde::from_slice(&frame[5..]).expect("decodable server message")
}

async fn recv(rx: &mut mpsc::Receiver<Bytes>) -> ServerMessage {
    let frame = tokio::time::timeout(REPLY_WAIT, rx.recv())
        .await
        .expect("a reply in time")
        .expect("connection open");
    decode(&frame)
}

fn drain(rx: &mut mpsc::Receiver<Bytes>) -> Vec<ServerMessage> {
    let mut out = Vec::new();
    while let Ok(frame) = rx.try_recv() {
        out.push(decode(&frame));
    }
    out
}

async fn expect_started(rx: &mut mpsc::Receiver<Bytes>) -> String {
    match recv(rx).await {
        ServerMessage::RunStarted { id } => {
            validate_run_id(&id).unwrap();
            id
        }
        other => panic!("expected RunStarted, got {other:?}"),
    }
}

async fn expect_finished(rx: &mut mpsc::Receiver<Bytes>) -> (RunInfo, Vec<String>) {
    match recv(rx).await {
        ServerMessage::RunFinished {
            info,
            changed_files,
        } => (info, changed_files),
        other => panic!("expected RunFinished, got {other:?}"),
    }
}

fn expect_error(msg: ServerMessage) -> String {
    match msg {
        ServerMessage::Error { message } => message,
        other => panic!("expected Error, got {other:?}"),
    }
}

// ── Commands ────────────────────────────────────────────────────────

/// `script` run by the platform shell, as an argument list.
fn shell(script: &str) -> Vec<String> {
    #[cfg(windows)]
    let argv = ["cmd", "/d", "/c", script];
    #[cfg(not(windows))]
    let argv = ["/bin/sh", "-c", script];
    argv.iter().map(|s| s.to_string()).collect()
}

/// Print `hello` and exit with 3.
fn print_and_exit() -> Vec<String> {
    if cfg!(windows) {
        shell("echo hello& exit 3")
    } else {
        shell("echo hello; exit 3")
    }
}

/// Stay quiet for `secs` seconds, then exit 0.
fn quiet(secs: u32) -> Vec<String> {
    if cfg!(windows) {
        shell(&format!("ping -n {} 127.0.0.1 >nul& exit 0", secs + 1))
    } else {
        shell(&format!("sleep {secs}; exit 0"))
    }
}

/// Print `first`, then stay quiet for `secs` seconds.
fn print_then_wait(secs: u32) -> Vec<String> {
    if cfg!(windows) {
        shell(&format!("echo first& ping -n {} 127.0.0.1 >nul", secs + 1))
    } else {
        shell(&format!("echo first; sleep {secs}"))
    }
}

/// Print `line 1` .. `line n`, then exit at once.
fn many_lines(n: u32) -> Vec<String> {
    if cfg!(windows) {
        shell(&format!("for /l %i in (1,1,{n}) do @echo line %i"))
    } else {
        shell(&format!(
            "i=1; while [ $i -le {n} ]; do echo line $i; i=$((i+1)); done"
        ))
    }
}

fn spec(argv: Vec<String>) -> RunSpec {
    RunSpec {
        argv,
        cwd: Some(std::env::temp_dir().to_string_lossy().into_owned()),
        env: Vec::new(),
        session: String::new(),
        timeout_ms: None,
        tree: None,
        pipe: None,
    }
}

// ── Validation and refusals ─────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refused_requests_answer_start_failed_without_run_started() {
    let h = Harness::new().await;
    let mut rx = h.connect(1).await;
    let missing_dir = h.tmp.path().join("no-such-dir");
    let commit = "0".repeat(40);
    let cases: Vec<(RunSpec, &str)> = vec![
        (spec(Vec::new()), "program"),
        (
            RunSpec {
                cwd: Some(missing_dir.to_string_lossy().into_owned()),
                ..spec(print_and_exit())
            },
            "",
        ),
        (
            RunSpec {
                timeout_ms: Some(10),
                ..spec(print_and_exit())
            },
            "timeout",
        ),
        (
            RunSpec {
                session: "nope".into(),
                ..spec(print_and_exit())
            },
            "does not exist",
        ),
        (
            RunSpec {
                session: "bad name!".into(),
                ..spec(print_and_exit())
            },
            "session",
        ),
        (
            RunSpec {
                env: vec![("A=B".into(), "x".into())],
                ..spec(print_and_exit())
            },
            "",
        ),
        (spec(vec!["loomtty-no-such-program-xyz".into()]), ""),
        (
            RunSpec {
                tree: Some(RunTree {
                    repo: h.tmp.path().to_string_lossy().into_owned(),
                    dir: h.tmp.path().join("b").to_string_lossy().into_owned(),
                    commit: "HEAD".into(),
                }),
                cwd: None,
                ..spec(print_and_exit())
            },
            "commit",
        ),
        (
            RunSpec {
                tree: Some(RunTree {
                    repo: h.tmp.path().to_string_lossy().into_owned(),
                    dir: "relative/dir".into(),
                    commit: commit.clone(),
                }),
                cwd: None,
                ..spec(print_and_exit())
            },
            "absolute",
        ),
        (
            RunSpec {
                tree: Some(RunTree {
                    repo: h.tmp.path().to_string_lossy().into_owned(),
                    dir: h.tmp.path().join("b").to_string_lossy().into_owned(),
                    commit: commit.clone(),
                }),
                cwd: Some("../escape".into()),
                ..spec(print_and_exit())
            },
            "..",
        ),
        (
            RunSpec {
                tree: Some(RunTree {
                    repo: h.tmp.path().to_string_lossy().into_owned(),
                    dir: h.tmp.path().to_string_lossy().into_owned(),
                    commit,
                }),
                cwd: None,
                ..spec(print_and_exit())
            },
            "repository itself",
        ),
    ];
    for (spec, needle) in cases {
        h.start(1, spec.clone(), false).await;
        let msgs = drain(&mut rx);
        assert_eq!(msgs.len(), 1, "{spec:?}: {msgs:?}");
        let ServerMessage::RunFinished {
            info,
            changed_files,
        } = &msgs[0]
        else {
            panic!("{spec:?}: expected RunFinished, got {msgs:?}");
        };
        assert_eq!(info.reason, Some(RunEnd::StartFailed), "{spec:?}");
        assert_eq!(info.state, RunState::Finished);
        assert!(info.id.is_empty());
        assert_eq!(info.output_bytes, 0);
        assert!(changed_files.is_empty());
        assert!(!info.message.is_empty());
        assert!(
            info.message.contains(needle),
            "{spec:?}: {:?} lacks {needle:?}",
            info.message
        );
    }
    // Nothing was registered or written.
    let s = h.state.lock().await;
    assert!(!s.runs.has_active());
    assert!(s.sessions.is_empty(), "no session for a refused run");
    assert!(run_log::list_record_ids(&s.runs.dir).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_run_request_validates_the_id() {
    let h = Harness::new().await;
    let mut rx = h.connect(1).await;
    for bad in [
        "",
        "short",
        "../../etc/pa",
        "K3F9A2B8C1D0",
        "k3f9a2b8c1d0.json",
    ] {
        h.request(
            1,
            ClientMessage::RunQuery {
                id: Some(bad.into()),
                limit: 0,
            },
        )
        .await;
        assert!(expect_error(recv(&mut rx).await).contains("invalid run id"));
        h.request(
            1,
            ClientMessage::RunLogRead {
                id: bad.into(),
                range: RunLogRange::Tail {
                    lines: 1,
                    max_bytes: 0,
                },
            },
        )
        .await;
        assert!(expect_error(recv(&mut rx).await).contains("invalid run id"));
        h.request(1, ClientMessage::RunStop { id: bad.into() })
            .await;
        assert!(expect_error(recv(&mut rx).await).contains("invalid run id"));
    }
    // A well-formed id that does not exist.
    let unknown = "zzzzzzzzzzzz";
    assert!(h.query(1, &mut rx, unknown).await.is_empty());
    h.request(1, ClientMessage::RunStop { id: unknown.into() })
        .await;
    assert!(expect_error(recv(&mut rx).await).contains("no run"));
    h.request(
        1,
        ClientMessage::RunLogRead {
            id: unknown.into(),
            range: RunLogRange::Bytes {
                offset: 0,
                max_bytes: 10,
            },
        },
    )
    .await;
    assert!(expect_error(recv(&mut rx).await).contains("no run"));
}

// ── Life cycle ──────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn natural_exit_reports_code_and_complete_log() {
    let h = Harness::new().await;
    let mut rx = h.connect(1).await;
    h.start(1, spec(print_and_exit()), true).await;
    let id = expect_started(&mut rx).await;
    let (info, changed) = expect_finished(&mut rx).await;
    assert_eq!(info.id, id);
    assert_eq!(info.reason, Some(RunEnd::Exited));
    assert_eq!(info.exit_code, Some(3));
    assert_eq!(info.state, RunState::Finished);
    assert!(changed.is_empty());
    assert!(info.duration_ms.is_some());
    let log = fs::read_to_string(run_log::log_path(&h.runs_dir(), &id)).unwrap();
    assert!(log.contains("hello"), "{log:?}");
    assert_eq!(info.output_bytes, log.len() as u64);
    assert_eq!(info.output_lines, log.lines().count() as u64);
    // The final record says the same.
    let (record, _) = run_log::read_record(&run_log::record_path(&h.runs_dir(), &id)).unwrap();
    assert_eq!(record, info);
    // The same connection reads the log after RunFinished.
    assert!(h.tail(1, &mut rx, &id).await.contains("hello"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&h.runs_dir()), 0o700);
        assert_eq!(mode(&run_log::log_path(&h.runs_dir(), &id)), 0o600);
        assert_eq!(mode(&run_log::record_path(&h.runs_dir(), &id)), 0o600);
    }
}

/// RunFinished comes only after the whole output is in the log: a child
/// that prints and exits at once, many times over.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_finished_follows_the_complete_log() {
    let h = Harness::new().await;
    let mut rx = h.connect(1).await;
    for round in 0..8 {
        h.start(1, spec(many_lines(300)), true).await;
        let id = expect_started(&mut rx).await;
        let (info, _) = expect_finished(&mut rx).await;
        assert_eq!(info.reason, Some(RunEnd::Exited), "round {round}");
        assert_eq!(info.exit_code, Some(0));
        let log = fs::read_to_string(run_log::log_path(&h.runs_dir(), &id)).unwrap();
        for n in [1, 150, 299, 300] {
            assert!(
                log.lines().any(|l| l == format!("line {n}")),
                "round {round}: line {n} missing from {log:?}"
            );
        }
        assert_eq!(info.output_bytes, log.len() as u64);
    }
}

/// A child that exits silently is noticed by polling: nobody is waiting
/// and no output wakes the tick.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quiet_exit_is_noticed_without_a_waiter() {
    let h = Harness::new().await;
    let mut rx = h.connect(1).await;
    h.start(1, spec(quiet(1)), false).await;
    let id = expect_started(&mut rx).await;
    assert!(drain(&mut rx).is_empty());
    let info = h.wait_finished(1, &mut rx, &id).await;
    assert_eq!(info.reason, Some(RunEnd::Exited));
    assert_eq!(info.exit_code, Some(0));
    // The run session went away with its last pane.
    let deadline = Instant::now() + REPLY_WAIT;
    while h.state.lock().await.sessions.contains_key("jobs") {
        assert!(Instant::now() < deadline, "jobs session left behind");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!h.state.lock().await.runs.needs_polling());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timeout_kills_the_tree_and_reports_timed_out() {
    let h = Harness::new().await;
    let mut rx = h.connect(1).await;
    let started = Instant::now();
    h.start(
        1,
        RunSpec {
            timeout_ms: Some(1000),
            ..spec(quiet(60))
        },
        true,
    )
    .await;
    expect_started(&mut rx).await;
    let (info, _) = expect_finished(&mut rx).await;
    assert_eq!(info.reason, Some(RunEnd::TimedOut));
    assert!(started.elapsed() < Duration::from_secs(20));
    assert!(drain(&mut rx).is_empty(), "answered once");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_ends_a_run_once() {
    let h = Harness::new().await;
    let mut rx = h.connect(1).await;
    h.start(1, spec(quiet(60)), true).await;
    let id = expect_started(&mut rx).await;
    h.pane_of(&id).await;
    h.request(1, ClientMessage::RunStop { id: id.clone() })
        .await;
    match recv(&mut rx).await {
        ServerMessage::RunStopReply { id: got, stopped } => {
            assert_eq!(got, id);
            assert!(stopped);
        }
        other => panic!("expected RunStopReply, got {other:?}"),
    }
    // A second stop while it winds down changes nothing.
    h.request(1, ClientMessage::RunStop { id: id.clone() })
        .await;
    let mut finished = None;
    for _ in 0..2 {
        match recv(&mut rx).await {
            ServerMessage::RunStopReply { stopped, .. } => assert!(!stopped),
            ServerMessage::RunFinished { info, .. } => finished = Some(info),
            other => panic!("unexpected {other:?}"),
        }
    }
    let info = match finished {
        Some(info) => info,
        None => expect_finished(&mut rx).await.0,
    };
    assert_eq!(info.reason, Some(RunEnd::Stopped));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(drain(&mut rx).is_empty(), "answered once");
    // After the end, stop is a no-op.
    h.request(1, ClientMessage::RunStop { id: id.clone() })
        .await;
    assert!(matches!(
        recv(&mut rx).await,
        ServerMessage::RunStopReply { stopped: false, .. }
    ));
}

/// Stop racing a natural exit: whichever was first decides, and the run
/// is answered exactly once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_racing_exit_answers_once_with_the_first_reason() {
    let h = Harness::new().await;
    let mut rx = h.connect(1).await;
    for _ in 0..5 {
        h.start(1, spec(print_and_exit()), true).await;
        let id = expect_started(&mut rx).await;
        h.request(1, ClientMessage::RunStop { id: id.clone() })
            .await;
        let mut stopped = None;
        let mut info = None;
        while stopped.is_none() || info.is_none() {
            match recv(&mut rx).await {
                ServerMessage::RunStopReply { stopped: s, .. } => stopped = Some(s),
                ServerMessage::RunFinished { info: i, .. } => {
                    assert!(info.is_none(), "answered twice");
                    info = Some(i);
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        let info = info.unwrap();
        if stopped.unwrap() {
            assert_eq!(info.reason, Some(RunEnd::Stopped));
        } else {
            assert_eq!(info.reason, Some(RunEnd::Exited));
            assert_eq!(info.exit_code, Some(3));
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(drain(&mut rx).is_empty(), "answered once");
    }
}

/// A timeout that fires around the natural exit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timeout_racing_exit_answers_once() {
    let h = Harness::new().await;
    let mut rx = h.connect(1).await;
    h.start(
        1,
        RunSpec {
            timeout_ms: Some(1000),
            ..spec(quiet(1))
        },
        true,
    )
    .await;
    expect_started(&mut rx).await;
    let (info, _) = expect_finished(&mut rx).await;
    match info.reason {
        Some(RunEnd::Exited) => assert_eq!(info.exit_code, Some(0)),
        Some(RunEnd::TimedOut) => {}
        other => panic!("unexpected reason {other:?}"),
    }
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(drain(&mut rx).is_empty(), "answered once");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_the_pane_ends_the_run_as_pane_closed() {
    let h = Harness::new().await;
    let mut rx = h.connect(1).await;
    h.start(1, spec(print_then_wait(60)), true).await;
    let id = expect_started(&mut rx).await;
    let slot = h.pane_of(&id).await;
    h.wait_output(1, &mut rx, &id, "first").await;
    h.request(
        1,
        ClientMessage::ClosePaneById {
            session_name: slot.session.clone(),
            pane_id: slot.pane_id,
        },
    )
    .await;
    let mut finished = None;
    while finished.is_none() {
        match recv(&mut rx).await {
            ServerMessage::CommandResult { success, .. } => assert!(success),
            ServerMessage::RunFinished { info, .. } => finished = Some(info),
            other => panic!("unexpected {other:?}"),
        }
    }
    let info = finished.unwrap();
    assert_eq!(info.reason, Some(RunEnd::PaneClosed));
    // The final screen was taken before the pane went.
    assert!(h.tail(1, &mut rx, &id).await.contains("first"));
    let s = h.state.lock().await;
    assert!(s.runs.detached.is_empty());
    assert!(
        s.sessions
            .get(&slot.session)
            .is_none_or(|sess| !sess.panes.contains_key(&slot.pane_id))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn killing_the_session_ends_its_runs_as_pane_closed() {
    let h = Harness::new().await;
    let mut rx = h.connect(1).await;
    h.start(1, spec(quiet(60)), true).await;
    let a = expect_started(&mut rx).await;
    h.start(1, spec(quiet(60)), true).await;
    let b = expect_started(&mut rx).await;
    h.pane_of(&a).await;
    h.pane_of(&b).await;
    h.request(
        1,
        ClientMessage::KillSession {
            session_name: "jobs".into(),
        },
    )
    .await;
    let mut ended = HashMap::new();
    while ended.len() < 2 {
        match recv(&mut rx).await {
            ServerMessage::SessionKilled { .. } => {}
            ServerMessage::RunFinished { info, .. } => {
                assert!(ended.insert(info.id.clone(), info.reason).is_none());
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(ended[&a], Some(RunEnd::PaneClosed));
    assert_eq!(ended[&b], Some(RunEnd::PaneClosed));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waiter_leaving_does_not_stop_the_run() {
    let h = Harness::new().await;
    let mut rx1 = h.connect(1).await;
    let mut rx2 = h.connect(2).await;
    h.start(2, spec(print_then_wait(1)), true).await;
    let id = expect_started(&mut rx2).await;
    // The waiting connection goes away.
    h.state.lock().await.remove_client(2);
    assert!(
        h.state.lock().await.runs.active[&id].waiters.is_empty(),
        "its wait was dropped"
    );
    let info = h.wait_finished(1, &mut rx1, &id).await;
    assert_eq!(info.reason, Some(RunEnd::Exited));
    assert!(h.tail(1, &mut rx1, &id).await.contains("first"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_wait_answers_when_the_run_ends_or_at_once() {
    let h = Harness::new().await;
    let mut rx1 = h.connect(1).await;
    let mut rx2 = h.connect(2).await;
    h.start(1, spec(print_then_wait(2)), false).await;
    let id = expect_started(&mut rx1).await;
    // Asking twice still answers once.
    for _ in 0..2 {
        h.request(2, ClientMessage::RunWait { id: id.clone() })
            .await;
    }
    assert_eq!(h.state.lock().await.runs.active[&id].waiters, [2]);
    let (info, _) = expect_finished(&mut rx2).await;
    assert_eq!(info.id, id);
    assert_eq!(info.reason, Some(RunEnd::Exited));
    assert_eq!(info.state, RunState::Finished);
    assert!(drain(&mut rx2).is_empty(), "answered once");
    assert!(drain(&mut rx1).is_empty(), "the starter did not wait");
    // An ended run is answered at once, from its record.
    h.request(2, ClientMessage::RunWait { id: id.clone() })
        .await;
    let (again, changed) = expect_finished(&mut rx2).await;
    assert_eq!(again, info);
    assert!(changed.is_empty());
    // The same connection reads the log afterwards.
    assert!(h.tail(2, &mut rx2, &id).await.contains("first"));

    h.request(
        2,
        ClientMessage::RunWait {
            id: "zzzzzzzzzzzz".into(),
        },
    )
    .await;
    assert!(expect_error(recv(&mut rx2).await).contains("no run zzzzzzzzzzzz"));
    h.request(
        2,
        ClientMessage::RunWait {
            id: "../../etc/pa".into(),
        },
    )
    .await;
    assert!(expect_error(recv(&mut rx2).await).contains("invalid run id"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_wait_client_leaving_drops_only_its_wait() {
    let h = Harness::new().await;
    let mut rx1 = h.connect(1).await;
    let _rx2 = h.connect(2).await;
    let mut rx3 = h.connect(3).await;
    h.start(1, spec(print_then_wait(2)), false).await;
    let id = expect_started(&mut rx1).await;
    for cid in [2, 3] {
        h.request(cid, ClientMessage::RunWait { id: id.clone() })
            .await;
    }
    h.state.lock().await.remove_client(2);
    assert_eq!(h.state.lock().await.runs.active[&id].waiters, [3]);
    let (info, _) = expect_finished(&mut rx3).await;
    assert_eq!(info.reason, Some(RunEnd::Exited));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tail_while_running_includes_the_screen() {
    let h = Harness::new().await;
    let mut rx = h.connect(1).await;
    h.start(1, spec(print_then_wait(30)), false).await;
    let id = expect_started(&mut rx).await;
    let deadline = Instant::now() + REPLY_WAIT;
    loop {
        match h
            .log(
                1,
                &mut rx,
                &id,
                RunLogRange::Tail {
                    lines: 10,
                    max_bytes: 0,
                },
            )
            .await
        {
            ServerMessage::RunLogChunk {
                data,
                running,
                next_offset,
                ..
            } => {
                assert!(running);
                if data.contains("first") {
                    // Shown from the screen, not yet in the file.
                    let file = fs::read_to_string(run_log::log_path(&h.runs_dir(), &id)).unwrap();
                    assert_eq!(next_offset, file.len() as u64);
                    break;
                }
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(Instant::now() < deadline, "screen text never showed up");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    h.request(1, ClientMessage::RunStop { id }).await;
}

// ── Ephemeral session ───────────────────────────────────────────────

#[test]
fn old_clients_get_session_info_they_decode() {
    let info = |name: &str, ephemeral| SessionInfo {
        name: name.into(),
        running: true,
        pane_count: 1,
        client_count: 0,
        ephemeral: Some(ephemeral),
    };
    let list = || vec![info("work", false), info("jobs", true)];
    let old = session_list_for(loom_protocol::codec::pack_version(0, 3, 9), list());
    assert_eq!(old.len(), 1);
    assert_eq!(old[0].name, "work");
    assert_eq!(old[0].ephemeral, None, "not encoded for a 0.3 client");
    let new = session_list_for(loom_protocol::codec::MIN_RUN_VERSION, list());
    assert_eq!(new.len(), 2);
    assert!(new[1].is_ephemeral());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_session_is_ephemeral_and_never_picked() {
    let h = Harness::new().await;
    let mut rx = h.connect(1).await;
    h.start(1, spec(quiet(60)), false).await;
    let a = expect_started(&mut rx).await;
    h.start(1, spec(quiet(60)), false).await;
    let b = expect_started(&mut rx).await;
    let pa = h.pane_of(&a).await;
    let pb = h.pane_of(&b).await;
    {
        let s = h.state.lock().await;
        let jobs = &s.sessions["jobs"];
        assert!(jobs.ephemeral);
        assert!(!s.had_session, "a run session does not arm idle shutdown");
        // Parallel runs do not squeeze each other.
        assert_eq!(jobs.panes[&pa.pane_id].grid_cols(), 200);
        assert_eq!(jobs.panes[&pb.pane_id].grid_cols(), 200);
        assert_eq!(jobs.panes.len(), 2, "no default shell pane");
        // Never chosen automatically.
        assert_ne!(s.resolve_auto_session(), "jobs");
    }
    h.request(1, ClientMessage::ListSessions { all: false })
        .await;
    match recv(&mut rx).await {
        ServerMessage::SessionList { sessions } => {
            let jobs = sessions.iter().find(|s| s.name == "jobs").expect("listed");
            assert!(jobs.is_ephemeral());
            assert_eq!(jobs.pane_count, 2);
        }
        other => panic!("unexpected {other:?}"),
    }
    // A 0.3 client gets a list it decodes: no ephemeral flag (so four
    // fields per entry) and no ephemeral session.
    let (tx, mut old_rx) = mpsc::channel(16);
    h.state.lock().await.clients.insert(
        3,
        ClientState {
            peer_version: loom_protocol::codec::pack_version(0, 3, 0),
            ..client_state(3, tx, CONTROL)
        },
    );
    h.request(3, ClientMessage::ListSessions { all: false })
        .await;
    match recv(&mut old_rx).await {
        ServerMessage::SessionList { sessions } => {
            assert!(sessions.iter().all(|s| s.ephemeral.is_none()));
            assert!(!sessions.iter().any(|s| s.name == "jobs"));
        }
        other => panic!("unexpected {other:?}"),
    }
    // No idle deadline while runs are active, even with no session or
    // client of its own.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(h.state.lock().await.idle_deadline.is_none());
    for id in [a, b] {
        h.request(1, ClientMessage::RunStop { id }).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_shutdown_waits_for_active_runs() {
    let h = Harness::new().await;
    let mut rx = h.connect(1).await;
    h.start(1, spec(quiet(2)), false).await;
    let _id = expect_started(&mut rx).await;
    {
        // As if an ordinary session had come and gone; no client left.
        let mut s = h.state.lock().await;
        s.had_session = true;
        s.clients.clear();
    }
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(
        h.state.lock().await.idle_deadline.is_none(),
        "idle while a run is active"
    );
    // Once the run is over the server may idle out.
    let deadline = Instant::now() + REPLY_WAIT;
    while h.state.lock().await.idle_deadline.is_none() {
        assert!(Instant::now() < deadline, "idle deadline never armed");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!h.state.lock().await.runs.has_active());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_viewer_with_other_cells_does_not_reflow_a_run_pane() {
    let h = Harness::new().await;
    let mut rx = h.connect(1).await;
    h.start(1, spec(quiet(60)), false).await;
    let id = expect_started(&mut rx).await;
    let slot = h.pane_of(&id).await;
    {
        let mut guard = h.state.lock().await;
        let s = &mut *guard;
        let (tx, _viewer_rx) = mpsc::channel(16);
        s.clients.insert(
            2,
            ClientState {
                cell_width: 9.0,
                cell_height: 18.0,
                ..client_state(2, tx, "jobs")
            },
        );
        let jobs = s.sessions.get_mut("jobs").unwrap();
        jobs.resize_all_panes(&mut s.clients);
        assert_eq!(jobs.panes[&slot.pane_id].grid_cols(), 200);
        s.clients.remove(&2);
        let jobs = s.sessions.get_mut("jobs").unwrap();
        jobs.resize_all_panes(&mut s.clients);
        assert_eq!(jobs.panes[&slot.pane_id].grid_cols(), 200);
    }
    h.request(1, ClientMessage::RunStop { id }).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_named_session_keeps_its_layout() {
    let h = Harness::new().await;
    let mut rx = h.connect(1).await;
    {
        let mut s = h.state.lock().await;
        s.sessions.insert(
            "work".into(),
            Session::new("work", "", 8.0, TerminalColors::default()),
        );
    }
    let mut other = h.connect(2).await;
    // The command stays alive until the layout was inspected: once it ends,
    // its pane goes and the then-empty session may go with it.
    h.start(
        1,
        RunSpec {
            session: "work".into(),
            ..spec(print_then_wait(60))
        },
        true,
    )
    .await;
    let id = expect_started(&mut rx).await;
    let slot = h.pane_of(&id).await;
    h.wait_output(2, &mut other, &id, "first").await;
    {
        let s = h.state.lock().await;
        let work = &s.sessions["work"];
        assert!(!work.ephemeral);
        assert_eq!(slot.session, "work");
        assert!(work.panes.contains_key(&slot.pane_id));
    }
    h.request(2, ClientMessage::RunStop { id: id.clone() })
        .await;
    let (info, _) = expect_finished(&mut rx).await;
    assert_eq!(info.id, id);
    assert_eq!(info.session, "work");
    assert_eq!(info.reason, Some(RunEnd::Stopped));
}

// ── Log reads ───────────────────────────────────────────────────────

/// Write a finished run with the given log text into the runs dir.
fn fake_run(dir: &Path, id: &str, log: &str, started_ms: u64, message: &str) {
    run_log::create_dir_private(dir).unwrap();
    fs::write(run_log::log_path(dir, id), log).unwrap();
    let info = RunInfo {
        id: id.into(),
        state: RunState::Finished,
        reason: Some(RunEnd::Exited),
        exit_code: Some(0),
        command: "x".into(),
        cwd: "/".into(),
        session: "jobs".into(),
        started_ms,
        duration_ms: Some(1),
        output_bytes: log.len() as u64,
        output_lines: log.lines().count() as u64,
        truncated: false,
        message: message.into(),
        streams: None,
    };
    run_log::write_record(dir, &info, &[]).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn byte_reads_respect_character_boundaries() {
    let h = Harness::new().await;
    let mut rx = h.connect(1).await;
    let id = "aaaaaaaaaaa1";
    // "中" is 3 bytes.
    let text = "ab中文cd\n";
    fake_run(&h.runs_dir(), id, text, 1, "");
    let read = |offset, max_bytes| RunLogRange::Bytes { offset, max_bytes };
    let chunk = |msg: ServerMessage| match msg {
        ServerMessage::RunLogChunk {
            offset,
            next_offset,
            data,
            eof,
            running,
            ..
        } => {
            assert!(!running);
            (offset, next_offset, data, eof)
        }
        other => panic!("unexpected {other:?}"),
    };
    // Cut before a character that does not fit.
    assert_eq!(
        chunk(h.log(1, &mut rx, id, read(0, 4)).await),
        (0, 2, "ab".to_string(), false)
    );
    // An offset inside a character moves to the next one.
    assert_eq!(
        chunk(h.log(1, &mut rx, id, read(3, 100)).await),
        (5, text.len() as u64, "文cd\n".to_string(), true)
    );
    // At least one whole character, even with a tiny budget.
    assert_eq!(
        chunk(h.log(1, &mut rx, id, read(2, 1)).await),
        (2, 5, "中".to_string(), false)
    );
    // Past the end.
    assert_eq!(
        chunk(h.log(1, &mut rx, id, read(1000, 10)).await),
        (text.len() as u64, text.len() as u64, String::new(), true)
    );
    // Reading the whole log chunk by chunk gives it back exactly.
    let mut offset = 0;
    let mut whole = String::new();
    loop {
        let (start, next, data, eof) = chunk(h.log(1, &mut rx, id, read(offset, 3)).await);
        assert_eq!(start, offset);
        whole.push_str(&data);
        offset = next;
        if eof {
            break;
        }
    }
    assert_eq!(whole, text);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tail_reads_count_lines_from_the_end() {
    let h = Harness::new().await;
    let mut rx = h.connect(1).await;
    let id = "aaaaaaaaaaa2";
    let text: String = (1..=500).map(|i| format!("行 {i}\n")).collect();
    fake_run(&h.runs_dir(), id, &text, 1, "");
    let tail = |lines, max_bytes| RunLogRange::Tail { lines, max_bytes };
    match h.log(1, &mut rx, id, tail(3, 0)).await {
        ServerMessage::RunLogChunk {
            data,
            offset,
            next_offset,
            eof,
            ..
        } => {
            assert_eq!(data, "行 498\n行 499\n行 500\n");
            assert_eq!(next_offset, text.len() as u64);
            assert_eq!(offset as usize, text.len() - data.len());
            assert!(eof);
        }
        other => panic!("unexpected {other:?}"),
    }
    // 0 lines means the default (200).
    match h.log(1, &mut rx, id, tail(0, 0)).await {
        ServerMessage::RunLogChunk { data, .. } => assert_eq!(data.lines().count(), 200),
        other => panic!("unexpected {other:?}"),
    }
    // A byte cap cuts the front on a character boundary.
    match h.log(1, &mut rx, id, tail(500, 10)).await {
        ServerMessage::RunLogChunk { data, offset, .. } => {
            assert!(data.len() <= 10);
            assert!(text.ends_with(&data));
            assert!(text.is_char_boundary(offset as usize));
        }
        other => panic!("unexpected {other:?}"),
    }
    // More lines than the log has: all of it.
    match h.log(1, &mut rx, id, tail(100_000, 0)).await {
        ServerMessage::RunLogChunk { data, offset, .. } => {
            assert_eq!(data, text);
            assert_eq!(offset, 0);
        }
        other => panic!("unexpected {other:?}"),
    }
    // A log without a final newline.
    let id = "aaaaaaaaaaa3";
    fake_run(&h.runs_dir(), id, "a\nb\nc", 1, "");
    match h.log(1, &mut rx, id, tail(2, 0)).await {
        ServerMessage::RunLogChunk { data, .. } => assert_eq!(data, "b\nc"),
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn chunk_size_is_clamped_to_the_limit() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("big.txt");
    fs::write(&path, "x".repeat(2 * RUN_LOG_CHUNK_MAX as usize)).unwrap();
    let chunk = run_log::read_bytes(&path, 0, RUN_LOG_CHUNK_MAX).unwrap();
    assert_eq!(chunk.data.len(), RUN_LOG_CHUNK_MAX as usize);
    assert!(!chunk.eof);
    let tail = run_log::read_tail(&path, 1, RUN_LOG_CHUNK_MAX).unwrap();
    assert_eq!(tail.data.len(), RUN_LOG_CHUNK_MAX as usize);
}

// ── Frame budgets ───────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_list_fits_one_frame_newest_first() {
    let h = Harness::new().await;
    let mut rx = h.connect(1).await;
    let dir = h.runs_dir();
    let message = "m".repeat(4000);
    for i in 0..400u64 {
        fake_run(&dir, &format!("b{i:011}"), "", 1000 + i, &message);
    }
    h.request(
        1,
        ClientMessage::RunQuery {
            id: None,
            limit: 1000,
        },
    )
    .await;
    match recv(&mut rx).await {
        ServerMessage::RunList { runs } => {
            assert!(runs.len() < 400, "cut to the frame budget");
            assert!(runs.len() > 100);
            assert_eq!(runs[0].started_ms, 1399, "newest first");
            assert!(runs.windows(2).all(|w| w[0].started_ms > w[1].started_ms));
        }
        other => panic!("unexpected {other:?}"),
    }
    h.request(1, ClientMessage::RunQuery { id: None, limit: 5 })
        .await;
    match recv(&mut rx).await {
        ServerMessage::RunList { runs } => assert_eq!(runs.len(), 5),
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn run_finished_is_cut_to_the_frame_budget() {
    let info = refused_info(&spec(vec!["x".into()]), "jobs", "m".into());
    let changed: Vec<String> = (0..2000)
        .map(|i| format!("{i}{}", "p".repeat(1000)))
        .collect();
    let reply = finished_reply(info, changed);
    let frame = loom_protocol::codec::frame_server_msg(&reply).expect("fits one frame");
    assert!(frame.len() <= RUN_FRAME_BUDGET + 16);
}

#[tokio::test]
async fn an_oversized_reply_becomes_an_error() {
    let mut server = Server::new("", 8.0, TerminalColors::default());
    let (tx, mut rx) = mpsc::channel(8);
    server.clients.insert(1, client_state(1, tx, CONTROL));
    let mut info = refused_info(&spec(vec!["x".into()]), "jobs", String::new());
    info.message = "x".repeat(600 * 1024);
    let huge = ServerMessage::RunList {
        runs: vec![info.clone(), info],
    };
    server.send_to_client(1, &huge);
    assert_eq!(
        expect_error(decode(&rx.try_recv().unwrap())),
        super::super::REPLY_TOO_LARGE
    );
    // An oversized Error is dropped, not answered with another Error.
    server.send_to_client(
        1,
        &ServerMessage::Error {
            message: "e".repeat(2 << 20),
        },
    );
    assert!(rx.try_recv().is_err());
}

// ── Records ─────────────────────────────────────────────────────────

#[test]
fn startup_marks_unfinished_runs_and_drops_expired_ones() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("runs");
    fake_run(&dir, "cccccccccccc", "one\ntwo\n", 1, "");
    let mut unfinished = run_log::read_record(&run_log::record_path(&dir, "cccccccccccc"))
        .unwrap()
        .0;
    unfinished.state = RunState::Running;
    unfinished.reason = None;
    unfinished.output_bytes = 0;
    run_log::write_record(&dir, &unfinished, &[]).unwrap();
    fake_run(&dir, "dddddddddddd", "old\n", 1, "");
    let old = SystemTime::now() - Duration::from_secs(9 * 24 * 60 * 60);
    for path in [
        run_log::record_path(&dir, "dddddddddddd"),
        run_log::log_path(&dir, "dddddddddddd"),
    ] {
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old)
            .unwrap();
    }
    fs::write(dir.join("not-a-run.json"), "{}").unwrap();
    // An unfinished --pipe run: its stream sizes come from its files.
    fake_run(&dir, "eeeeeeeeeeee", "", 1, "");
    let mut piped = run_log::read_record(&run_log::record_path(&dir, "eeeeeeeeeeee"))
        .unwrap()
        .0;
    piped.state = RunState::Running;
    piped.reason = None;
    piped.streams = Some(RunStreams::default());
    run_log::write_record(&dir, &piped, &[]).unwrap();
    fs::write(
        run_pipe::stream_path(&dir, "eeeeeeeeeeee", RunStream::Stdout),
        "abc",
    )
    .unwrap();
    fs::write(
        run_pipe::stream_path(&dir, "eeeeeeeeeeee", RunStream::Stderr),
        "de",
    )
    .unwrap();
    // An expired --pipe run's streams go with it.
    let expired_streams = [
        run_pipe::stream_path(&dir, "ffffffffffff", RunStream::Stdout),
        run_pipe::stream_path(&dir, "ffffffffffff", RunStream::Stderr),
    ];
    for path in &expired_streams {
        fs::write(path, "x").unwrap();
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(old)
            .unwrap();
    }

    let mut runs = RunRegistry::new(dir.clone());
    runs.configure("jobs", 7);
    runs.startup_scan();
    let (info, _) = run_log::read_record(&run_log::record_path(&dir, "eeeeeeeeeeee")).unwrap();
    assert_eq!(info.reason, Some(RunEnd::ServerRestarted));
    assert_eq!(
        info.streams,
        Some(RunStreams {
            stdout_bytes: 3,
            stderr_bytes: 2,
        })
    );
    for path in &expired_streams {
        assert!(!path.exists(), "{}", path.display());
    }
    let (info, _) = run_log::read_record(&run_log::record_path(&dir, "cccccccccccc")).unwrap();
    assert_eq!(info.state, RunState::Finished);
    assert_eq!(info.reason, Some(RunEnd::ServerRestarted));
    assert_eq!(info.output_bytes, 8);
    assert_eq!(info.output_lines, 2);
    assert!(!run_log::record_path(&dir, "dddddddddddd").exists());
    assert!(!run_log::log_path(&dir, "dddddddddddd").exists());
    assert!(dir.join("not-a-run.json").exists(), "only run files go");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_finishes_active_runs() {
    let h = Harness::new().await;
    let mut rx = h.connect(1).await;
    h.start(1, spec(print_then_wait(60)), true).await;
    let id = expect_started(&mut rx).await;
    h.pane_of(&id).await;
    h.wait_output(1, &mut rx, &id, "first").await;
    h.state.lock().await.shutdown_runs();
    let (info, _) = expect_finished(&mut rx).await;
    assert_eq!(info.reason, Some(RunEnd::ServerRestarted));
    let (record, _) = run_log::read_record(&run_log::record_path(&h.runs_dir(), &id)).unwrap();
    assert_eq!(record.state, RunState::Finished);
    let log = fs::read_to_string(run_log::log_path(&h.runs_dir(), &id)).unwrap();
    assert!(log.contains("first"), "{log:?}");
    assert_eq!(record.output_bytes, log.len() as u64);
    // The pane is still in its session; dropping it ends the child.
    let mut s = h.state.lock().await;
    s.sessions.clear();
}

// ── --tree ──────────────────────────────────────────────────────────

fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=loomtty-test",
            "-c",
            "user.email=loomtty-test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.autocrlf=false",
        ])
        .args(args)
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A throwaway repository with `file.txt` committed; returns its path and
/// HEAD.
fn make_repo(root: &Path, name: &str) -> (PathBuf, String) {
    let repo = root.join(name);
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["config", "core.autocrlf", "false"]);
    fs::write(repo.join("file.txt"), "one\n").unwrap();
    git(&repo, &["add", "file.txt"]);
    git(&repo, &["commit", "-q", "-m", "one"]);
    let head = git(&repo, &["rev-parse", "HEAD"]);
    (repo, head)
}

fn commit_file(repo: &Path, content: &str) -> String {
    fs::write(repo.join("file.txt"), content).unwrap();
    git(repo, &["add", "file.txt"]);
    git(repo, &["commit", "-q", "-m", "change"]);
    git(repo, &["rev-parse", "HEAD"])
}

fn cat_file() -> Vec<String> {
    if cfg!(windows) {
        shell("type file.txt")
    } else {
        shell("cat file.txt")
    }
}

fn tree_spec(repo: &Path, dir: &Path, commit: &str, argv: Vec<String>) -> RunSpec {
    RunSpec {
        argv,
        cwd: None,
        env: Vec::new(),
        session: String::new(),
        timeout_ms: None,
        tree: Some(RunTree {
            repo: repo.to_string_lossy().into_owned(),
            dir: dir.to_string_lossy().into_owned(),
            commit: commit.to_string(),
        }),
        pipe: None,
    }
}

/// Start a tree run and wait for it: `(id, info, changed_files)`.
async fn tree_run(
    h: &Harness,
    rx: &mut mpsc::Receiver<Bytes>,
    spec: RunSpec,
) -> (String, RunInfo, Vec<String>) {
    h.start(1, spec, true).await;
    let id = expect_started(rx).await;
    let (info, changed) = expect_finished(rx).await;
    assert_eq!(info.id, id);
    (id, info, changed)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tree_runs_create_reuse_and_recover_the_build_dir() {
    let h = Harness::new().await;
    let mut rx = h.connect(1).await;
    let (repo, first) = make_repo(h.tmp.path(), "repo");
    let dir = h.tmp.path().join("builds").join("main");

    // First run: the worktree is created.
    let (id, info, _) = tree_run(&h, &mut rx, tree_spec(&repo, &dir, &first, cat_file())).await;
    assert_eq!(info.reason, Some(RunEnd::Exited), "{}", info.message);
    assert_eq!(info.exit_code, Some(0));
    assert!(dir.join(".git").is_file(), "a worktree");
    let log = h.tail(1, &mut rx, &id).await;
    assert!(log.contains("[loomtty] $ git"), "{log}");
    assert!(log.lines().any(|l| l == "one"), "{log}");

    // Second run, new commit: the same directory is reused.
    let second = commit_file(&repo, "two\n");
    let (id, info, _) = tree_run(&h, &mut rx, tree_spec(&repo, &dir, &second, cat_file())).await;
    assert_eq!(info.reason, Some(RunEnd::Exited), "{}", info.message);
    assert!(h.tail(1, &mut rx, &id).await.lines().any(|l| l == "two"));

    // Deleted by hand: prune forgets it and it is created again.
    fs::remove_dir_all(&dir).unwrap();
    let (id, info, _) = tree_run(&h, &mut rx, tree_spec(&repo, &dir, &first, cat_file())).await;
    assert_eq!(info.reason, Some(RunEnd::Exited), "{}", info.message);
    assert!(h.tail(1, &mut rx, &id).await.lines().any(|l| l == "one"));

    // The run's cwd is relative to the build dir.
    fs::create_dir_all(repo.join("sub")).unwrap();
    fs::write(repo.join("sub").join("file.txt"), "sub\n").unwrap();
    git(&repo, &["add", "sub"]);
    git(&repo, &["commit", "-q", "-m", "sub"]);
    let third = git(&repo, &["rev-parse", "HEAD"]);
    let (id, info, _) = tree_run(
        &h,
        &mut rx,
        RunSpec {
            cwd: Some("sub".into()),
            ..tree_spec(&repo, &dir, &third, cat_file())
        },
    )
    .await;
    assert_eq!(info.reason, Some(RunEnd::Exited), "{}", info.message);
    assert!(h.tail(1, &mut rx, &id).await.lines().any(|l| l == "sub"));

    // A missing cwd inside the tree is a StartFailed after the checkout,
    // and the lock is released.
    let (_, info, _) = tree_run(
        &h,
        &mut rx,
        RunSpec {
            cwd: Some("missing".into()),
            ..tree_spec(&repo, &dir, &third, cat_file())
        },
    )
    .await;
    assert_eq!(info.reason, Some(RunEnd::StartFailed));
    let s = h.state.lock().await;
    assert!(s.runs.tree_dirs.is_empty());
    let lock = run_tree::lock_path(
        &s.runs.locks_dir(),
        &run_tree::dir_key(&dir.to_string_lossy()),
    );
    drop(run_tree::acquire_lock(&lock, "eeeeeeeeeeee").expect("lock released"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_busy_build_dir_names_its_holder() {
    let h = Harness::new().await;
    let mut rx = h.connect(1).await;
    let (repo, head) = make_repo(h.tmp.path(), "repo");
    let dir = h.tmp.path().join("builds").join("busy");
    h.start(1, tree_spec(&repo, &dir, &head, quiet(60)), true)
        .await;
    let holder = expect_started(&mut rx).await;
    h.pane_of(&holder).await;

    h.start(1, tree_spec(&repo, &dir, &head, cat_file()), true)
        .await;
    let second = expect_started(&mut rx).await;
    let (info, _) = expect_finished(&mut rx).await;
    assert_eq!(info.id, second);
    assert_eq!(info.reason, Some(RunEnd::TreeFailed));
    assert!(info.message.contains(&holder), "{}", info.message);

    // The OS lock alone also names the holder (another server process).
    let lock = {
        let s = h.state.lock().await;
        run_tree::lock_path(
            &s.runs.locks_dir(),
            &run_tree::dir_key(&dir.to_string_lossy()),
        )
    };
    match run_tree::acquire_lock(&lock, "ffffffffffff") {
        Err(LockError::Busy(Some(id))) => assert_eq!(id, holder),
        other => panic!("expected busy, got {other:?}"),
    }
    h.request(1, ClientMessage::RunStop { id: holder }).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_foreign_build_dir_is_refused_untouched() {
    let h = Harness::new().await;
    let mut rx = h.connect(1).await;
    let (repo, head) = make_repo(h.tmp.path(), "repo");

    // A repository of its own.
    let (other, other_head) = make_repo(h.tmp.path(), "other");
    fs::write(other.join("file.txt"), "local edit\n").unwrap();
    let (_, info, _) = tree_run(&h, &mut rx, tree_spec(&repo, &other, &head, cat_file())).await;
    assert_eq!(info.reason, Some(RunEnd::TreeFailed));
    assert!(
        info.message.contains("repository of its own"),
        "{}",
        info.message
    );
    assert_eq!(
        fs::read_to_string(other.join("file.txt")).unwrap(),
        "local edit\n"
    );
    assert_eq!(git(&other, &["rev-parse", "HEAD"]), other_head);

    // A worktree of another repository.
    let foreign = h.tmp.path().join("foreign");
    git(
        &other,
        &[
            "worktree",
            "add",
            "--detach",
            "-q",
            &foreign.to_string_lossy(),
            &other_head,
        ],
    );
    fs::write(foreign.join("file.txt"), "foreign edit\n").unwrap();
    let (_, info, _) = tree_run(&h, &mut rx, tree_spec(&repo, &foreign, &head, cat_file())).await;
    assert_eq!(info.reason, Some(RunEnd::TreeFailed));
    assert!(
        info.message.contains("another repository"),
        "{}",
        info.message
    );
    assert_eq!(
        fs::read_to_string(foreign.join("file.txt")).unwrap(),
        "foreign edit\n"
    );

    // A worktree of the same repository that loomtty did not create.
    let own = h.tmp.path().join("own");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "mine",
            &own.to_string_lossy(),
            &head,
        ],
    );
    fs::write(own.join("file.txt"), "own edit\n").unwrap();
    let (_, info, _) = tree_run(&h, &mut rx, tree_spec(&repo, &own, &head, cat_file())).await;
    assert_eq!(info.reason, Some(RunEnd::TreeFailed));
    assert!(info.message.contains("did not create"), "{}", info.message);
    assert_eq!(
        fs::read_to_string(own.join("file.txt")).unwrap(),
        "own edit\n"
    );
    assert_eq!(git(&own, &["symbolic-ref", "--short", "HEAD"]), "mine");

    // A plain directory.
    let plain = h.tmp.path().join("plain");
    fs::create_dir_all(&plain).unwrap();
    fs::write(plain.join("keep.txt"), "keep\n").unwrap();
    let (_, info, _) = tree_run(&h, &mut rx, tree_spec(&repo, &plain, &head, cat_file())).await;
    assert_eq!(info.reason, Some(RunEnd::TreeFailed));
    assert!(plain.join("keep.txt").exists());
    assert!(!plain.join(".git").exists());
    assert!(h.state.lock().await.runs.tree_dirs.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn changed_files_lists_only_what_the_command_changed() {
    let h = Harness::new().await;
    let mut rx = h.connect(1).await;
    let (repo, _) = make_repo(h.tmp.path(), "repo");
    fs::write(repo.join("a.txt"), "a\n").unwrap();
    git(&repo, &["add", "a.txt"]);
    git(&repo, &["commit", "-q", "-m", "a"]);
    let head = git(&repo, &["rev-parse", "HEAD"]);
    let dir = h.tmp.path().join("builds").join("changes");
    let (_, info, changed) = tree_run(&h, &mut rx, tree_spec(&repo, &dir, &head, cat_file())).await;
    assert_eq!(info.reason, Some(RunEnd::Exited), "{}", info.message);
    assert!(changed.is_empty(), "{changed:?}");

    // An untracked file from before the run is not reported.
    fs::write(dir.join("old.txt"), "old\n").unwrap();
    let touch = if cfg!(windows) {
        shell("echo x> new.txt& echo y>> a.txt")
    } else {
        shell("echo x > new.txt; echo y >> a.txt")
    };
    let (_, info, changed) = tree_run(&h, &mut rx, tree_spec(&repo, &dir, &head, touch)).await;
    assert_eq!(info.reason, Some(RunEnd::Exited), "{}", info.message);
    assert_eq!(changed, ["a.txt", "new.txt"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_during_preparation_releases_the_lock() {
    let h = Harness::new().await;
    let mut rx = h.connect(1).await;
    let (repo, head) = make_repo(h.tmp.path(), "repo");
    // A slow checkout: the post-checkout hook (a process git starts) sleeps,
    // then leaves a file behind unless it is ended together with git.
    let late = h.tmp.path().join("late.txt");
    write_hook(
        &repo,
        "post-checkout",
        &format!("sleep 3\necho late > '{}'\n", sh_path(&late)),
    );
    let dir = h.tmp.path().join("builds").join("slow");
    let started = Instant::now();
    h.start(1, tree_spec(&repo, &dir, &head, cat_file()), true)
        .await;
    let id = expect_started(&mut rx).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        h.state.lock().await.runs.active[&id].info.state,
        RunState::Preparing
    );
    h.request(1, ClientMessage::RunStop { id: id.clone() })
        .await;
    let mut stopped = None;
    let mut info = None;
    while stopped.is_none() || info.is_none() {
        match recv(&mut rx).await {
            ServerMessage::RunStopReply { stopped: s, .. } => stopped = Some(s),
            ServerMessage::RunFinished { info: i, .. } => info = Some(i),
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(stopped, Some(true));
    let info = info.unwrap();
    assert_eq!(info.reason, Some(RunEnd::Stopped));
    assert!(started.elapsed() < Duration::from_secs(4), "git was killed");
    let s = h.state.lock().await;
    assert!(s.runs.tree_dirs.is_empty());
    assert!(!s.sessions.contains_key("jobs"), "no pane was opened");
    let lock = run_tree::lock_path(
        &s.runs.locks_dir(),
        &run_tree::dir_key(&dir.to_string_lossy()),
    );
    drop(run_tree::acquire_lock(&lock, "eeeeeeeeeeee").expect("lock released"));
    drop(s);
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(!late.exists(), "the hook outlived the stopped run");
}

/// A path as a POSIX shell (also git's `sh` on Windows) takes it.
fn sh_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn write_hook(repo: &Path, name: &str, body: &str) {
    let hook = repo.join(".git").join("hooks").join(name);
    fs::write(&hook, format!("#!/bin/sh\n{body}")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hook_left_running_does_not_hold_up_the_run() {
    let h = Harness::new().await;
    let mut rx = h.connect(1).await;
    let (repo, head) = make_repo(h.tmp.path(), "repo");
    // The background job inherits git's output pipes and keeps them open.
    write_hook(&repo, "post-checkout", "(sleep 45) &\n");
    let dir = h.tmp.path().join("builds").join("hook");
    let started = Instant::now();
    let (_, info, _) = tree_run(&h, &mut rx, tree_spec(&repo, &dir, &head, cat_file())).await;
    assert_eq!(info.reason, Some(RunEnd::Exited), "{}", info.message);
    assert!(started.elapsed() < Duration::from_secs(20));
}

// ── --pipe runs ─────────────────────────────────────────────────────

impl Harness {
    /// A control client of 0.5.0, which gets `RunInfo::streams`.
    async fn connect_current(&self, id: u64) -> mpsc::Receiver<Bytes> {
        let (tx, rx) = mpsc::channel(256);
        self.state.lock().await.clients.insert(
            id,
            ClientState {
                peer_version: loom_protocol::codec::VERSION_0_5_0,
                ..client_state(id, tx, CONTROL)
            },
        );
        rx
    }

    /// The whole of one stream of a pipe run, in `max`-byte reads.
    async fn pipe_bytes(
        &self,
        cid: u64,
        rx: &mut mpsc::Receiver<Bytes>,
        id: &str,
        stream: RunStream,
        max: u32,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            self.request(
                cid,
                ClientMessage::RunPipeRead {
                    id: id.to_string(),
                    stream,
                    offset: out.len() as u64,
                    max_bytes: max,
                },
            )
            .await;
            match recv(rx).await {
                ServerMessage::RunPipeChunk {
                    offset, data, eof, ..
                } => {
                    assert_eq!(offset, out.len() as u64);
                    out.extend(data);
                    if eof {
                        return out;
                    }
                }
                other => panic!("expected RunPipeChunk, got {other:?}"),
            }
        }
    }
}

fn piped(argv: Vec<String>) -> RunSpec {
    RunSpec {
        pipe: Some(true),
        ..spec(argv)
    }
}

/// Write `out` to stdout and `err` to stderr from files in `dir` (so any
/// byte values get through the shell), then exit with 5.
fn cat_both(dir: &Path, out: &[u8], err: &[u8]) -> RunSpec {
    fs::write(dir.join("out.bin"), out).unwrap();
    fs::write(dir.join("err.bin"), err).unwrap();
    let script = if cfg!(windows) {
        "type out.bin& type err.bin 1>&2& exit 5"
    } else {
        "cat out.bin; cat err.bin >&2; exit 5"
    };
    RunSpec {
        cwd: Some(dir.to_string_lossy().into_owned()),
        ..piped(shell(script))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pipe_run_keeps_stdout_and_stderr_apart_byte_for_byte() {
    let h = Harness::new().await;
    let mut rx = h.connect_current(1).await;
    // Not UTF-8, no final newline.
    let out: Vec<u8> = vec![b'a', 0xff, 0xfe, 0x80, b'\r', b'\n', b'z'];
    let err: Vec<u8> = vec![0xc3, b'x', 0x00, b'e'];
    h.start(1, cat_both(h.tmp.path(), &out, &err), true).await;
    let id = expect_started(&mut rx).await;
    let (info, _) = expect_finished(&mut rx).await;
    assert_eq!(info.reason, Some(RunEnd::Exited), "{}", info.message);
    assert_eq!(info.exit_code, Some(5));
    assert_eq!(info.session, "", "no pane, no session");
    assert_eq!(
        info.streams,
        Some(RunStreams {
            stdout_bytes: out.len() as u64,
            stderr_bytes: err.len() as u64,
        })
    );
    assert!(info.message.is_empty(), "{}", info.message);
    for max in [0, 2] {
        assert_eq!(
            h.pipe_bytes(1, &mut rx, &id, RunStream::Stdout, max).await,
            out
        );
        assert_eq!(
            h.pipe_bytes(1, &mut rx, &id, RunStream::Stderr, max).await,
            err
        );
    }
    // No pane was opened anywhere.
    assert!(!h.state.lock().await.sessions.contains_key("jobs"));

    // The text log is not this run's output.
    let refused = expect_error(
        h.log(
            1,
            &mut rx,
            &id,
            RunLogRange::Tail {
                lines: 10,
                max_bytes: 0,
            },
        )
        .await,
    );
    assert!(refused.contains("--pipe"), "{refused}");
    // A pane run has no streams to read.
    h.start(1, spec(print_and_exit()), true).await;
    let pane_run = expect_started(&mut rx).await;
    let (pane_info, _) = expect_finished(&mut rx).await;
    assert_eq!(pane_info.streams, None);
    h.request(
        1,
        ClientMessage::RunPipeRead {
            id: pane_run,
            stream: RunStream::Stdout,
            offset: 0,
            max_bytes: 0,
        },
    )
    .await;
    let refused = expect_error(recv(&mut rx).await);
    assert!(refused.contains("did not run with --pipe"), "{refused}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_old_client_sees_a_pipe_run_without_streams() {
    let h = Harness::new().await;
    let mut rx = h.connect_current(1).await;
    h.start(1, cat_both(h.tmp.path(), b"o", b"e"), true).await;
    let id = expect_started(&mut rx).await;
    let (info, _) = expect_finished(&mut rx).await;
    assert!(info.streams.is_some());

    // `connect` makes a 0.4.0 client.
    let mut old = h.connect(2).await;
    h.request(
        2,
        ClientMessage::RunQuery {
            id: Some(id.clone()),
            limit: 0,
        },
    )
    .await;
    let frame = tokio::time::timeout(REPLY_WAIT, old.recv())
        .await
        .unwrap()
        .unwrap();
    // The 0.4 shape of a `RunList`: `{"RunList": [runs]}` with thirteen
    // fields per run (a longer array would not decode).
    type RunInfoV04 = (
        String,
        RunState,
        Option<RunEnd>,
        Option<i32>,
        String,
        String,
        String,
        u64,
        Option<u64>,
        u64,
        u64,
        bool,
        String,
    );
    let old_reply: HashMap<String, (Vec<RunInfoV04>,)> =
        rmp_serde::from_slice(&frame[5..]).expect("0.4 decodes it");
    let (runs,) = &old_reply["RunList"];
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].0, id);
    let message = expect_error(
        h.log(
            2,
            &mut old,
            &id,
            RunLogRange::Bytes {
                offset: 0,
                max_bytes: 0,
            },
        )
        .await,
    );
    assert!(message.contains("0.5.0"), "{message}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pipe_run_times_out_and_stops_like_a_pane_run() {
    let h = Harness::new().await;
    let mut rx = h.connect_current(1).await;
    let started = Instant::now();
    h.start(
        1,
        RunSpec {
            timeout_ms: Some(1000),
            ..piped(print_then_wait(60))
        },
        true,
    )
    .await;
    let id = expect_started(&mut rx).await;
    let (info, _) = expect_finished(&mut rx).await;
    assert_eq!(info.reason, Some(RunEnd::TimedOut), "{}", info.message);
    assert!(started.elapsed() < Duration::from_secs(15));
    let out = h.pipe_bytes(1, &mut rx, &id, RunStream::Stdout, 0).await;
    assert!(out.starts_with(b"first"), "{out:?}");

    h.start(1, piped(quiet(60)), true).await;
    let id = expect_started(&mut rx).await;
    // Seen as running, with its streams.
    let runs = h.query(1, &mut rx, &id).await;
    assert_eq!(runs[0].state, RunState::Running);
    assert!(runs[0].streams.is_some());
    h.request(1, ClientMessage::RunStop { id: id.clone() })
        .await;
    let mut finished = None;
    let mut stopped = None;
    while finished.is_none() || stopped.is_none() {
        match recv(&mut rx).await {
            ServerMessage::RunStopReply { stopped: s, .. } => stopped = Some(s),
            ServerMessage::RunFinished { info, .. } => finished = Some(info),
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(stopped, Some(true));
    assert_eq!(finished.unwrap().reason, Some(RunEnd::Stopped));
    assert!(started.elapsed() < Duration::from_secs(30));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_finishes_active_pipe_runs() {
    let h = Harness::new().await;
    let mut rx = h.connect_current(1).await;
    h.start(1, piped(print_then_wait(60)), true).await;
    let id = expect_started(&mut rx).await;
    let deadline = Instant::now() + REPLY_WAIT;
    while h.query(1, &mut rx, &id).await[0]
        .streams
        .is_none_or(|s| s.stdout_bytes == 0)
    {
        assert!(Instant::now() < deadline, "no output");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let started = Instant::now();
    h.state.lock().await.shutdown_runs();
    // The tree is killed, not waited for.
    assert!(started.elapsed() < Duration::from_secs(10));
    let (info, _) = expect_finished(&mut rx).await;
    assert_eq!(info.reason, Some(RunEnd::ServerRestarted));
    let out = fs::metadata(run_pipe::stream_path(&h.runs_dir(), &id, RunStream::Stdout))
        .unwrap()
        .len();
    assert!(out > 0);
    let streams = info.streams.unwrap();
    assert_eq!(streams.stdout_bytes, out);
    let (record, _) = run_log::read_record(&run_log::record_path(&h.runs_dir(), &id)).unwrap();
    assert_eq!(record.state, RunState::Finished);
    assert_eq!(record.streams, Some(streams));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pipe_run_works_with_a_tree() {
    let h = Harness::new().await;
    let mut rx = h.connect_current(1).await;
    let (repo, head) = make_repo(h.tmp.path(), "repo");
    let dir = h.tmp.path().join("builds").join("piped");
    let (id, info, _) = tree_run(
        &h,
        &mut rx,
        RunSpec {
            pipe: Some(true),
            ..tree_spec(&repo, &dir, &head, cat_file())
        },
    )
    .await;
    assert_eq!(info.reason, Some(RunEnd::Exited), "{}", info.message);
    let out = h.pipe_bytes(1, &mut rx, &id, RunStream::Stdout, 0).await;
    assert_eq!(out, b"one\n");
    assert!(
        h.pipe_bytes(1, &mut rx, &id, RunStream::Stderr, 0)
            .await
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pipe_run_that_cannot_start_is_refused() {
    let h = Harness::new().await;
    let mut rx = h.connect_current(1).await;
    h.start(1, piped(vec!["loomtty-no-such-program-xyz".into()]), true)
        .await;
    let (info, _) = expect_finished(&mut rx).await;
    assert_eq!(info.reason, Some(RunEnd::StartFailed));
    assert!(info.id.is_empty());
    assert!(info.streams.is_some());
}
