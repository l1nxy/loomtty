//! Remote-stream bootstrap and end-to-end KCP tests against a real
//! `Server` (handshake, upgrade, punching, Select, `handle_client` over the
//! KCP pipe). A `tokio::io::duplex` pair stands in for the `ssh -W` stream;
//! only `ssh` itself is absent.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use loom_kcp::bootstrap::{self, SELECT_KCP, SELECT_STREAM};
use loom_kcp::{ClientEndpoint, HubConfig, Status, UdpHub, UpgradeReply, UpgradeRequest};
use loom_protocol::codec::{self, Frame};
use loom_protocol::message::{ClientMessage, ServerMessage};
use loom_term::pane::TerminalColors;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, BufWriter, DuplexStream};
use tokio::sync::{Mutex, Notify};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::client::DATA_HIGH_WATER;
use super::connection::handle_remote_stream;
use super::server::Server;

/// Keep sessions these tests create out of the user's real state dir.
fn isolate_state_dir() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let dir = std::env::temp_dir().join(format!("loom-kcp-tests-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        // SAFETY: set once, before this test spawns its server tasks; the
        // value only redirects session autosaves to a scratch directory.
        unsafe { std::env::set_var("LOOM_TEST_STATE_DIR", &dir) };
    });
}

struct TestServer {
    state: Arc<Mutex<Server>>,
    input_notify: Arc<Notify>,
    shutdown: Arc<Notify>,
    tick: Option<JoinHandle<()>>,
}

impl TestServer {
    fn new(with_tick: bool) -> TestServer {
        isolate_state_dir();
        let input_notify = Arc::new(Notify::new());
        let mut server = Server::new("", 8.0, TerminalColors::default());
        server.session_config.restore_agents = false;
        let wake = input_notify.clone();
        server.pty_notify = Some(Arc::new(move || wake.notify_one()));
        let state = Arc::new(Mutex::new(server));
        let shutdown = Arc::new(Notify::new());
        let tick = with_tick.then(|| {
            tokio::spawn(super::tick::run_tick_loop(
                state.clone(),
                shutdown.clone(),
                input_notify.clone(),
                Duration::from_millis(16),
            ))
        });
        TestServer {
            state,
            input_notify,
            shutdown,
            tick,
        }
    }

    /// Serve one remote (ssh-tunnel) connection; returns the client ends.
    fn connect(&self, hub: Option<Arc<UdpHub>>) -> (DuplexStream, DuplexStream, JoinHandle<()>) {
        let (client_r, server_w) = tokio::io::duplex(64 * 1024);
        let (server_r, client_w) = tokio::io::duplex(64 * 1024);
        let handle = tokio::spawn(handle_remote_stream(
            server_r,
            server_w,
            hub,
            self.state.clone(),
            self.shutdown.clone(),
            self.input_notify.clone(),
        ));
        (client_r, client_w, handle)
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        if let Some(t) = self.tick.take() {
            t.abort();
        }
    }
}

fn loopback_hub(dup_delay_ms: u16) -> Arc<UdpHub> {
    UdpHub::bind(HubConfig {
        bind: Ipv4Addr::LOCALHOST,
        dup_delay_ms,
        ..HubConfig::default()
    })
    .unwrap()
}

fn hello(session: &str) -> codec::ClientHello {
    codec::ClientHello {
        session_name: session.to_string(),
        width: 1024,
        height: 768,
        cell_width: 8.0,
        cell_height: 16.0,
    }
}

/// ClientHello -> ServerHello, then read frames until the initial sync has
/// delivered a FullPaneSync for every pane. Returns the pane ids.
async fn handshake<R, W>(r: &mut BufReader<R>, w: &mut BufWriter<W>, session: &str) -> Vec<u64>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    codec::write_client_hello(w, &hello(session)).await.unwrap();
    w.flush().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), codec::read_server_hello(r))
        .await
        .expect("server hello in time")
        .unwrap();
    let mut pane_ids = Vec::new();
    let mut synced = std::collections::HashSet::new();
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(10), codec::read_frame(r))
            .await
            .expect("initial sync in time")
            .unwrap();
        match frame {
            Frame::ServerMsg(ServerMessage::StateSync { pane_ids: ids, .. }) => pane_ids = ids,
            Frame::FullPaneSync(sync) => {
                synced.insert(sync.meta.pane_id);
            }
            _ => {}
        }
        if !pane_ids.is_empty() && pane_ids.iter().all(|p| synced.contains(p)) {
            return pane_ids;
        }
    }
}

async fn list_sessions<R, W>(r: &mut BufReader<R>, w: &mut BufWriter<W>) -> Vec<String>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    codec::encode_client_msg(w, &ClientMessage::ListSessions { all: false })
        .await
        .unwrap();
    w.flush().await.unwrap();
    loop {
        match tokio::time::timeout(Duration::from_secs(10), codec::read_frame(r))
            .await
            .expect("session list in time")
            .unwrap()
        {
            Frame::ServerMsg(ServerMessage::SessionList { sessions }) => {
                return sessions.into_iter().map(|s| s.name).collect();
            }
            _ => continue,
        }
    }
}

fn request_for(candidate: std::net::SocketAddrV4) -> UpgradeRequest {
    UpgradeRequest {
        candidates: vec![candidate],
    }
}

#[tokio::test]
async fn loom_prefix_reaches_handle_client_unchanged() {
    let srv = TestServer::new(false);
    let (cr, cw, handle) = srv.connect(None);
    let (mut r, mut w) = (BufReader::new(cr), BufWriter::new(cw));
    let panes = handshake(&mut r, &mut w, "kcp-plain").await;
    assert_eq!(panes.len(), 1);
    assert!(
        list_sessions(&mut r, &mut w)
            .await
            .contains(&"kcp-plain".to_string())
    );
    handle.abort();
}

#[tokio::test]
async fn upgrade_with_kcp_disabled_replies_disabled_then_hello_works() {
    let srv = TestServer::new(false);
    let (cr, cw, handle) = srv.connect(None);
    let (mut r, mut w) = (BufReader::new(cr), BufWriter::new(cw));
    bootstrap::write_request(&mut w, &request_for("127.0.0.1:9".parse().unwrap()))
        .await
        .unwrap();
    match bootstrap::read_reply(&mut r).await.unwrap() {
        UpgradeReply::Refused(Status::Disabled) => {}
        other => panic!("expected DISABLED, got {other:?}"),
    }
    // Same stream continues with the normal handshake.
    handshake(&mut r, &mut w, "kcp-disabled").await;
    handle.abort();
}

#[tokio::test]
async fn upgrade_is_busy_when_pending_cap_reached() {
    let srv = TestServer::new(false);
    let hub = loopback_hub(15);
    let cand = ["127.0.0.1:9".parse().unwrap()];
    let held: Vec<_> = (0..loom_kcp::hub::MAX_PENDING)
        .map(|_| hub.create_session(&cand).unwrap())
        .collect();
    let (cr, cw, handle) = srv.connect(Some(hub.clone()));
    let (mut r, mut w) = (BufReader::new(cr), BufWriter::new(cw));
    bootstrap::write_request(&mut w, &request_for(cand[0]))
        .await
        .unwrap();
    match bootstrap::read_reply(&mut r).await.unwrap() {
        UpgradeReply::Refused(Status::Busy) => {}
        other => panic!("expected BUSY, got {other:?}"),
    }
    handshake(&mut r, &mut w, "kcp-busy").await;
    drop(held);
    handle.abort();
}

#[tokio::test]
async fn select_stream_discards_session_and_continues_on_stream() {
    let srv = TestServer::new(false);
    let hub = loopback_hub(15);
    let (cr, cw, handle) = srv.connect(Some(hub.clone()));
    let (mut r, mut w) = (BufReader::new(cr), BufWriter::new(cw));
    bootstrap::write_request(&mut w, &request_for("127.0.0.1:9".parse().unwrap()))
        .await
        .unwrap();
    assert!(matches!(
        bootstrap::read_reply(&mut r).await.unwrap(),
        UpgradeReply::Ok(_)
    ));
    assert_eq!(hub.pending_count(), 1);
    w.write_all(&[SELECT_STREAM]).await.unwrap();
    handshake(&mut r, &mut w, "kcp-select-s").await;
    assert_eq!(hub.session_count(), 0, "pending session not discarded");
    handle.abort();
}

#[tokio::test(start_paused = true)]
async fn missing_select_times_out_and_discards_session() {
    let srv = TestServer::new(false);
    let hub = loopback_hub(15);
    let (cr, cw, handle) = srv.connect(Some(hub.clone()));
    let (mut r, mut w) = (BufReader::new(cr), BufWriter::new(cw));
    bootstrap::write_request(&mut w, &request_for("127.0.0.1:9".parse().unwrap()))
        .await
        .unwrap();
    assert!(matches!(
        bootstrap::read_reply(&mut r).await.unwrap(),
        UpgradeReply::Ok(_)
    ));
    tokio::time::sleep(loom_kcp::HANDSHAKE_GRACE + Duration::from_secs(1)).await;
    tokio::time::timeout(Duration::from_secs(1), handle)
        .await
        .expect("remote stream handler ended")
        .unwrap();
    assert_eq!(hub.session_count(), 0);
}

/// Client side of a full upgrade: request, reply, punch, Select('K').
async fn upgrade_to_kcp(
    r: &mut BufReader<DuplexStream>,
    w: &mut BufWriter<DuplexStream>,
    candidate: std::net::SocketAddrV4,
    endpoint: ClientEndpoint,
    server_addr: impl Fn(u16) -> SocketAddr,
) -> loom_kcp::KcpStream {
    bootstrap::write_request(w, &request_for(candidate))
        .await
        .unwrap();
    let UpgradeReply::Ok(params) = bootstrap::read_reply(r).await.unwrap() else {
        panic!("expected OK reply");
    };
    let stream = endpoint
        .establish(
            &params,
            &[server_addr(params.udp_port)],
            Duration::from_secs(5),
        )
        .await
        .expect("UDP path established");
    w.write_all(&[SELECT_KCP]).await.unwrap();
    w.flush().await.unwrap();
    stream
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn kcp_select_serves_the_protocol_over_udp() {
    let srv = TestServer::new(false);
    let hub = loopback_hub(15);
    let (cr, cw, _handle) = srv.connect(Some(hub.clone()));
    let (mut r, mut w) = (BufReader::new(cr), BufWriter::new(cw));
    let endpoint = ClientEndpoint::bind_on("127.0.0.1:0".parse().unwrap()).unwrap();
    let cand = endpoint.advertise_for(Ipv4Addr::LOCALHOST).unwrap();
    let stream = upgrade_to_kcp(&mut r, &mut w, cand, endpoint, |port| {
        SocketAddr::from((Ipv4Addr::LOCALHOST, port))
    })
    .await;
    // The ssh stand-in is closed by the client after Select('K').
    drop((r, w));
    let (kr, kw) = tokio::io::split(stream.io);
    let (mut kr, mut kw) = (BufReader::new(kr), BufWriter::new(kw));
    let panes = handshake(&mut kr, &mut kw, "kcp-udp").await;
    assert_eq!(panes.len(), 1);
    assert!(
        list_sessions(&mut kr, &mut kw)
            .await
            .contains(&"kcp-udp".to_string())
    );
    assert_eq!(hub.session_count(), 1);
    assert_eq!(hub.pending_count(), 0);
    // Detaching ends the session on both sides.
    codec::encode_client_msg(&mut kw, &ClientMessage::Detach)
        .await
        .unwrap();
    kw.flush().await.unwrap();
    let reason = tokio::time::timeout(Duration::from_secs(5), stream.done)
        .await
        .expect("client session ended")
        .unwrap();
    assert_eq!(reason, loom_kcp::CloseReason::PeerClosed);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(hub.session_count(), 0);
}

const KEYS: u64 = 300;
const KEY_INTERVAL: Duration = Duration::from_millis(20);

#[cfg(windows)]
// `while($true){ Write-Output ('x'*1400); Start-Sleep -Milliseconds 33 }`, encoded
// so no quoting survives cmd.exe /C.
const BACKGROUND: &str = "powershell -NoProfile -EncodedCommand dwBoAGkAbABlACgAJAB0AHIAdQBlACkAewAgAFcAcgBpAHQAZQAtAE8AdQB0AHAAdQB0ACAAKAAnAHgAJwAqADEANAAwADAAKQA7ACAAUwB0AGEAcgB0AC0AUwBsAGUAZQBwACAALQBNAGkAbABsAGkAcwBlAGMAbwBuAGQAcwAgADMAMwAgAH0A";
// Use a single producer on macOS. Forking tr and sleep on every frame can
// starve the relay of test traffic on busy runners.
#[cfg(target_os = "macos")]
const BACKGROUND: &str = r#"exec /usr/bin/python3 -u -c 'import time
line = "x" * 1400
while True:
    print(line)
    time.sleep(0.033)'"#;
#[cfg(not(any(windows, target_os = "macos")))]
const BACKGROUND: &str = "while :; do printf '%1400s\\n' '' | tr ' ' x; sleep 0.033; done";

#[cfg(windows)]
const BACKSPACE: &[u8] = b"\x08";
#[cfg(not(windows))]
const BACKSPACE: &[u8] = b"\x7f";

/// Server-level key echo through a lossy relay (5 % loss with bursts,
/// 90 +/- 10 ms each way) with a pane producing ~45 KB/s of output: every
/// key is acknowledged in a frame within bounded time, the server's queue
/// for the client stays bounded, and the client is never disconnected.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn key_echo_over_lossy_relay_with_background_output() {
    let srv = TestServer::new(true);
    let hub = loopback_hub(loom_kcp::DEFAULT_DUP_DELAY_MS);
    let relay = loom_kcp::testing::relay(
        hub.local_addr(),
        loom_kcp::testing::Impair {
            loss: 0.05,
            burst: 0.1,
            delay: Duration::from_millis(90),
            jitter_ms: 10,
        },
        0x5eed,
    )
    .await;
    let (cr, cw, _handle) = srv.connect(Some(hub.clone()));
    let (mut r, mut w) = (BufReader::new(cr), BufWriter::new(cw));
    let endpoint = ClientEndpoint::bind_on("127.0.0.1:0".parse().unwrap()).unwrap();
    let client_facing = relay.client_facing;
    let stream = upgrade_to_kcp(&mut r, &mut w, relay.hub_facing, endpoint, move |_| {
        client_facing
    })
    .await;
    drop((r, w));
    let stats = stream.stats.clone();
    let done = stream.done;
    let (kr, kw) = tokio::io::split(stream.io);
    let (mut kr, mut kw) = (BufReader::new(kr), BufWriter::new(kw));
    let session = "kcp-relay-echo";
    let panes = handshake(&mut kr, &mut kw, session).await;
    let key_pane = panes[0];

    // A second pane streams output for the whole run.
    codec::encode_client_msg(
        &mut kw,
        &ClientMessage::RunCommand {
            session_name: session.into(),
            command: BACKGROUND.into(),
            cwd: None,
            wait: false,
        },
    )
    .await
    .unwrap();
    kw.flush().await.unwrap();

    // Reader: record when each key's input_seq is first covered by a
    // frame's received_ack for the key pane.
    let sent_at: Arc<Vec<AtomicU64>> = Arc::new((0..=KEYS).map(|_| AtomicU64::new(0)).collect());
    let acked_at: Arc<Vec<AtomicU64>> = Arc::new((0..=KEYS).map(|_| AtomicU64::new(0)).collect());
    let t0 = Instant::now();
    let bg_frames = Arc::new(AtomicU64::new(0));
    let reader = {
        let acked_at = acked_at.clone();
        let bg_frames = bg_frames.clone();
        tokio::spawn(async move {
            let mut best = 0u64;
            loop {
                let Ok(frame) = codec::read_frame(&mut kr).await else {
                    break;
                };
                match &frame {
                    Frame::CellDelta(d) if d.meta.pane_id != key_pane => {
                        bg_frames.fetch_add(1, Ordering::Relaxed);
                    }
                    Frame::FullPaneSync(s) if s.meta.pane_id != key_pane => {
                        bg_frames.fetch_add(1, Ordering::Relaxed);
                    }
                    _ => {}
                }
                let ack = match &frame {
                    Frame::CellDelta(d) if d.meta.pane_id == key_pane => d.meta.received_ack,
                    Frame::FullPaneSync(s) if s.meta.pane_id == key_pane => s.meta.received_ack,
                    _ => 0,
                };
                if ack > best {
                    let now = t0.elapsed().as_micros() as u64;
                    for seq in best + 1..=ack.min(KEYS) {
                        acked_at[seq as usize].store(now, Ordering::Relaxed);
                    }
                    best = ack;
                }
            }
        })
    };

    // Give the background pane a moment to start streaming.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let mut max_queued = 0usize;
    let mut tick = tokio::time::interval(KEY_INTERVAL);
    for seq in 1..=KEYS {
        tick.tick().await;
        let data = if seq % 2 == 1 {
            b"a".as_slice()
        } else {
            BACKSPACE
        };
        sent_at[seq as usize].store(t0.elapsed().as_micros() as u64, Ordering::Relaxed);
        codec::encode_client_msg(
            &mut kw,
            &ClientMessage::Input {
                pane_id: key_pane,
                data: data.to_vec(),
                input_seq: seq,
            },
        )
        .await
        .unwrap();
        kw.flush().await.unwrap();
        if seq % 5 == 0 {
            let s = srv.state.lock().await;
            for c in s.clients.values() {
                max_queued = max_queued.max(c.flow.queued.load(Ordering::Acquire));
            }
        }
    }
    // Wait for the stragglers.
    let deadline = Instant::now() + Duration::from_secs(10);
    while acked_at[KEYS as usize].load(Ordering::Relaxed) == 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let mut latencies: Vec<u64> = (1..=KEYS as usize)
        .map(|i| {
            let a = acked_at[i].load(Ordering::Relaxed);
            assert!(a > 0, "key {i} never acknowledged");
            (a.saturating_sub(sent_at[i].load(Ordering::Relaxed))) / 1000
        })
        .collect();
    latencies.sort_unstable();
    let p = |q| loom_kcp::testing::percentile(&latencies, q);
    let over = latencies.iter().filter(|&&v| v > 250).count();
    eprintln!(
        "server key echo over lossy relay: n={} p50={} p90={} p99={} max={} >250ms={} max_queued={}B background_frames={}",
        latencies.len(),
        p(0.5),
        p(0.9),
        p(0.99),
        latencies[latencies.len() - 1],
        over,
        max_queued,
        bg_frames.load(Ordering::Relaxed),
    );
    assert!(
        bg_frames.load(Ordering::Relaxed) >= 50,
        "background pane produced too little output for a meaningful run"
    );
    assert!(p(0.99) < 1000, "p99 {} ms", p(0.99));
    assert!(latencies[latencies.len() - 1] < 2000);
    assert!(
        max_queued <= DATA_HIGH_WATER + 64 * 1024,
        "server queue grew to {max_queued} bytes"
    );
    // Small datagrams (keys, acks) were duplicated in both directions and
    // the copies arrived.
    assert!(
        stats.duplicates_sent.load(Ordering::Relaxed) > 0,
        "client sent no duplicates"
    );
    assert!(
        stats.replayed.load(Ordering::Relaxed) > 0,
        "no server duplicate reached the client"
    );
    assert!(!done.is_finished(), "KCP session ended during the run");
    assert_eq!(
        srv.state.lock().await.clients.len(),
        1,
        "client was disconnected"
    );

    // Clean up the session (and its saved file) so nothing lingers.
    codec::encode_client_msg(
        &mut kw,
        &ClientMessage::KillSession {
            session_name: session.into(),
        },
    )
    .await
    .unwrap();
    kw.flush().await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    reader.abort();
}

/// Counts bytes read through it, like the real client's `CountingReader`
/// (whose total minus the ServerHello is what `FlowAck` reports).
struct Counting<R> {
    inner: R,
    n: Arc<AtomicU64>,
}

impl<R: AsyncRead + Unpin> AsyncRead for Counting<R> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let r = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
        let read = (buf.filled().len() - before) as u64;
        self.n.fetch_add(read, Ordering::Relaxed);
        r
    }
}

#[cfg(windows)]
const BURST: &str = "for /L %i in (1,1,150000) do @echo %i abcdefghijklmnopqrstuvwxyz0123456789";
#[cfg(not(windows))]
const BURST: &str = "seq 1 150000 | sed 's/$/ abcdefghijklmnopqrstuvwxyz0123456789/'";

/// End-to-end FlowAck: a client that acks the way the real one does
/// (cumulative bytes after the ServerHello, every 50 ms) and then stops
/// reading. The pipe is far larger than the window, so only the window can
/// hold the server back: unacked bytes stop at FLOW_WINDOW plus one tick's
/// frames, writing resumes once the client reads again, and when the burst
/// is over both sides agree on the byte count.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn flow_ack_window_bounds_unacked_bytes_and_resumes() {
    use super::client::FLOW_WINDOW;
    const SLACK: u64 = 256 * 1024;
    let hello_len = codec::SERVER_HELLO_LEN as u64;

    let srv = TestServer::new(true);
    // 8 MiB stands in for ssh + kernel buffers: the writer never blocks.
    let (client_r, server_w) = tokio::io::duplex(8 << 20);
    let (server_r, client_w) = tokio::io::duplex(64 * 1024);
    let _handle = tokio::spawn(handle_remote_stream(
        server_r,
        server_w,
        None,
        srv.state.clone(),
        srv.shutdown.clone(),
        srv.input_notify.clone(),
    ));
    let received = Arc::new(AtomicU64::new(0));
    let mut r = BufReader::new(Counting {
        inner: client_r,
        n: received.clone(),
    });
    let mut w = BufWriter::new(client_w);
    let session = "kcp-flow-window";
    handshake(&mut r, &mut w, session).await;
    let w = Arc::new(Mutex::new(w));

    // Server-side view of the (only) client: (written, flow_acked).
    let sample = {
        let state = srv.state.clone();
        move || {
            let state = state.clone();
            async move {
                let s = state.lock().await;
                let c = s.clients.values().next().expect("client attached");
                (
                    c.flow.written.load(Ordering::SeqCst),
                    c.flow_acked.unwrap_or(0),
                )
            }
        }
    };

    let (pause_tx, mut pause_rx) = tokio::sync::watch::channel(false);
    let reader = tokio::spawn(async move {
        loop {
            if pause_rx.wait_for(|p| !*p).await.is_err() {
                break;
            }
            if codec::read_frame(&mut r).await.is_err() {
                break;
            }
        }
    });
    let over_ack = Arc::new(AtomicU64::new(0));
    let acker = {
        let (w, received, over_ack, sample) = (
            w.clone(),
            received.clone(),
            over_ack.clone(),
            sample.clone(),
        );
        tokio::spawn(async move {
            let mut acked = 0u64;
            let mut tick = tokio::time::interval(Duration::from_millis(50));
            loop {
                tick.tick().await;
                let rcv = received.load(Ordering::Relaxed).saturating_sub(hello_len);
                if rcv <= acked {
                    continue;
                }
                let (written, _) = sample().await;
                if rcv > written {
                    over_ack.fetch_add(1, Ordering::Relaxed);
                }
                let mut w = w.lock().await;
                if codec::encode_client_msg(&mut *w, &ClientMessage::FlowAck { received: rcv })
                    .await
                    .is_err()
                    || w.flush().await.is_err()
                {
                    break;
                }
                acked = rcv;
            }
        })
    };

    // Pause before starting the burst. A fast PTY can otherwise finish the
    // entire command during the initial 300 ms, leaving nothing to throttle.
    pause_tx.send(true).unwrap();
    {
        let mut w = w.lock().await;
        codec::encode_client_msg(
            &mut *w,
            &ClientMessage::RunCommand {
                session_name: session.into(),
                command: BURST.into(),
                cwd: None,
                wait: false,
            },
        )
        .await
        .unwrap();
        w.flush().await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let (w1, a1) = sample().await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (w2, a2) = sample().await;
    eprintln!(
        "flow window: paused written={w1}->{w2} acked={a1}->{a2} unacked={}",
        w2.saturating_sub(a2)
    );
    assert!(
        w1.saturating_sub(a1) > FLOW_WINDOW,
        "the window was never reached (burst too small?): unacked {}",
        w1.saturating_sub(a1)
    );
    assert!(
        w2.saturating_sub(a2) <= FLOW_WINDOW + SLACK,
        "unacked {} beyond the window",
        w2.saturating_sub(a2)
    );
    assert!(
        w2 - w1 <= 4096,
        "server kept writing into a full window: +{} bytes",
        w2 - w1
    );

    // Resume: the session makes progress and, once the burst is over, the
    // client's count matches the server's exactly.
    pause_tx.send(false).unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut prev = (0, 0, 0);
    loop {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let (written, acked) = sample().await;
        let rcv = received.load(Ordering::Relaxed) - hello_len;
        let now = (written, acked, rcv);
        if written == rcv && acked == rcv && now == prev {
            break;
        }
        assert!(Instant::now() < deadline, "no quiescence: {now:?}");
        prev = now;
    }
    eprintln!("flow window: settled at {} bytes", prev.0);
    assert!(prev.0 > w2, "no progress after the client resumed");
    assert_eq!(over_ack.load(Ordering::Relaxed), 0, "FlowAck above written");
    assert_eq!(
        srv.state.lock().await.clients.len(),
        1,
        "slow client was disconnected"
    );

    {
        let mut w = w.lock().await;
        codec::encode_client_msg(
            &mut *w,
            &ClientMessage::KillSession {
                session_name: session.into(),
            },
        )
        .await
        .unwrap();
        w.flush().await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    acker.abort();
    reader.abort();
}
