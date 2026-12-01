use crossbeam_channel::{Receiver, Sender};
use loom_protocol::codec;
use loom_protocol::message::*;
use loom_protocol::transport;
use std::io;
use std::sync::{Arc, Mutex};
use winit::event_loop::EventLoopProxy;

pub use loom_app::app::{DisconnectReason, RemoteProbeResult, RemoteQueryResult, ServerEvent};

/// Max bytes of ssh stderr to retain for error classification. 8 KiB comfortably
/// covers the multi-line error messages openssh emits and caps memory if the
/// far end decides to spew.
const STDERR_TAIL_CAP: usize = 8 * 1024;

/// Grace window for receiving the first protocol byte. If the server hello
/// hasn't arrived within this window, the handshake is treated as timed out
/// so we can surface a crisp reason instead of hanging indefinitely.
const HANDSHAKE_GRACE: std::time::Duration = std::time::Duration::from_secs(30);

/// Pick the best `DisconnectReason` for a just-ended ssh tunnel, in the
/// order: trust ssh's own stderr classification first, fall back to whatever
/// the protocol loop reported, and only invent a generic `Other` when ssh
/// exited non-zero without a recognizable message.
fn classify_disconnect(
    proto_result: Result<(), DisconnectReason>,
    stderr_trimmed: &str,
    exit_status: Option<std::process::ExitStatus>,
    elapsed: std::time::Duration,
) -> DisconnectReason {
    if !stderr_trimmed.is_empty()
        && let Some(classified) = classify_ssh_stderr(stderr_trimmed)
    {
        return classified;
    }
    let exit_nonzero = matches!(&exit_status, Some(s) if !s.success());
    let before_handshake = elapsed < HANDSHAKE_GRACE
        || matches!(
            proto_result,
            Err(DisconnectReason::HandshakeFailed(_)) | Err(DisconnectReason::Timeout)
        );
    match proto_result {
        Err(r) => r,
        Ok(()) if exit_nonzero && before_handshake => {
            if stderr_trimmed.is_empty() {
                DisconnectReason::Other("ssh exited".into())
            } else {
                DisconnectReason::Other(format!(
                    "ssh exited: {}",
                    stderr_trimmed.lines().last().unwrap_or(stderr_trimmed)
                ))
            }
        }
        Ok(()) => DisconnectReason::RemoteEof,
    }
}

/// Classify an ssh stderr tail into a `DisconnectReason`. Anchored to the
/// canonical OpenSSH error strings so we don't chase locale-translated text —
/// those are stable across versions.
pub(crate) fn classify_ssh_stderr(tail: &str) -> Option<DisconnectReason> {
    let lower = tail.to_ascii_lowercase();
    // Keep a short human summary rather than the whole ring buffer.
    let summary = tail
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or(tail)
        .trim()
        .to_string();
    if lower.contains("could not resolve hostname") || lower.contains("name or service not known") {
        return Some(DisconnectReason::DnsFailure(summary));
    }
    if lower.contains("permission denied") {
        return Some(DisconnectReason::PermissionDenied(summary));
    }
    if lower.contains("host key verification failed")
        || lower.contains("remote host identification has changed")
    {
        return Some(DisconnectReason::HostKeyChanged(summary));
    }
    if lower.contains("connection refused") {
        return Some(DisconnectReason::ConnectionRefused(summary));
    }
    if lower.contains("connection timed out") || lower.contains("operation timed out") {
        return Some(DisconnectReason::Timeout);
    }
    None
}

/// Shared handle to a bounded ring buffer of the most recent ssh stderr bytes.
#[derive(Clone, Default)]
struct StderrTail(Arc<Mutex<Vec<u8>>>);

impl StderrTail {
    fn snapshot(&self) -> String {
        let guard = self.0.lock().unwrap();
        String::from_utf8_lossy(&guard).into_owned()
    }
}

/// Drain an `AsyncRead` into the shared tail buffer, keeping only the last
/// `STDERR_TAIL_CAP` bytes. Completes when the stream closes.
async fn drain_stderr<R>(mut reader: R, tail: StderrTail)
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;
    let mut buf = [0u8; 4096];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                let mut guard = tail.0.lock().unwrap();
                guard.extend_from_slice(&buf[..n]);
                if guard.len() > STDERR_TAIL_CAP {
                    let drop = guard.len() - STDERR_TAIL_CAP;
                    guard.drain(..drop);
                }
            }
            Err(_) => break,
        }
    }
}

/// A spawned ssh stdio-tunnel with its stderr drain task already running.
/// Centralizes the "pipe + drain + kill + wait" dance so `connect_remote`
/// and `probe_remote` can't drift on the details (stderr must be read or
/// ssh blocks; kill must precede wait; the drain task must be awaited
/// before snapshotting the tail).
pub(crate) struct SshTunnel {
    child: tokio::process::Child,
    stdin: Option<tokio::process::ChildStdin>,
    stdout: Option<tokio::process::ChildStdout>,
    stderr_task: tokio::task::JoinHandle<()>,
    tail: StderrTail,
}

impl SshTunnel {
    /// Spawn `ssh -p PORT -W 127.0.0.1:REMOTE [extra_opts…] -- HOST` with
    /// all three std streams piped. `extra_opts` is forwarded verbatim
    /// between the base forwarding flags and the `--` separator.
    pub(crate) async fn spawn(
        host: &str,
        remote_port: u16,
        ssh_port: u16,
        extra_opts: &[&str],
    ) -> io::Result<Self> {
        let mut cmd = tokio::process::Command::new("ssh");
        cmd.args(["-p", &ssh_port.to_string()])
            // The remote listener binds 127.0.0.1 only. `localhost` may resolve
            // to ::1 first on the remote, and some sshd builds (Win32-OpenSSH)
            // then fail the forward without trying 127.0.0.1.
            .args(["-W", &format!("127.0.0.1:{remote_port}")])
            .args(extra_opts)
            .arg("--")
            .arg(host)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            // Harden against future early-returns / panics between spawn and
            // shutdown: without this the ssh child would linger until the
            // tokio runtime tears down.
            .kill_on_drop(true);
        // ssh.exe is a console program: launched from the GUI-subsystem
        // loomtty-gui.exe (no console to inherit) Windows would pop a new
        // console window for every tunnel and probe. Its stdio is piped, so
        // it never needs one.
        #[cfg(windows)]
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
        let mut child = cmd.spawn()?;
        let stdin = child.stdin.take().expect("stdin piped");
        let stdout = child.stdout.take().expect("stdout piped");
        let stderr = child.stderr.take().expect("stderr piped");
        let tail = StderrTail::default();
        let stderr_task = tokio::spawn(drain_stderr(stderr, tail.clone()));
        Ok(SshTunnel {
            child,
            stdin: Some(stdin),
            stdout: Some(stdout),
            stderr_task,
            tail,
        })
    }

    /// Consume the stdio pair so the caller can hand them to a protocol
    /// helper. Callable once.
    pub(crate) fn take_stdio(
        &mut self,
    ) -> (tokio::process::ChildStdin, tokio::process::ChildStdout) {
        (
            self.stdin.take().expect("stdio already taken"),
            self.stdout.take().expect("stdio already taken"),
        )
    }

    /// What ssh has written to stderr so far, while it may still run.
    pub(crate) fn stderr_so_far(&self) -> String {
        self.tail.snapshot()
    }

    /// Kill ssh, wait for it to exit, await the stderr drain, and return the
    /// exit status alongside the trimmed tail. Invariant: after this returns,
    /// no background resources from this tunnel are still running.
    pub(crate) async fn shutdown(mut self) -> (Option<std::process::ExitStatus>, String) {
        self.shutdown_inner().await
    }

    /// Close our end of the tunnel and give ssh `grace` to deliver what we
    /// already wrote and exit on its own (the server closes the forwarded
    /// connection after reading it), then shut down as usual. Used after
    /// Select('K'): killing ssh right after writing could lose that byte.
    async fn close_gracefully(
        mut self,
        grace: std::time::Duration,
    ) -> (Option<std::process::ExitStatus>, String) {
        drop(self.stdin.take());
        let _ = tokio::time::timeout(grace, self.child.wait()).await;
        self.shutdown_inner().await
    }

    async fn shutdown_inner(&mut self) -> (Option<std::process::ExitStatus>, String) {
        let _ = self.child.kill().await;
        let exit_status = self.child.wait().await.ok();
        let _ = (&mut self.stderr_task).await;
        let snapshot = self.tail.snapshot();
        (exit_status, snapshot.trim().to_string())
    }
}

/// Run the protocol IO loop over any AsyncRead + AsyncWrite pair.
/// Performs handshake, spawns writer task, runs reader loop.
///
/// Returns `Ok(())` for clean mid-session drops (EOF) and
/// `Err(DisconnectReason)` for handshake / IO failures — the caller combines
/// this with spawn-time signals (stderr tail, exit status) to produce the
/// final reason sent on the event channel.
async fn run_protocol_io<R, W>(
    reader: R,
    writer: W,
    viewport: &codec::ClientHello,
    msg_rx: crossbeam_channel::Receiver<ClientMessage>,
    event_tx: crossbeam_channel::Sender<ServerEvent>,
    wake_proxy: Option<EventLoopProxy<()>>,
    flow_tx: Option<crossbeam_channel::Sender<ClientMessage>>,
) -> Result<(), DisconnectReason>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    // Count every byte received so remote connections can report progress
    // (`FlowAck`): the server then keeps at most a bounded window of data
    // in flight instead of filling ssh / kernel buffers.
    let (reader, received) = crate::remote_kcp::CountingReader::new(reader);
    let mut reader = tokio::io::BufReader::new(reader);
    let mut writer = tokio::io::BufWriter::new(writer);

    // Send ClientHello (version + viewport), read ServerHello
    if let Err(e) = codec::write_client_hello(&mut writer, viewport).await {
        return Err(DisconnectReason::HandshakeFailed(format!(
            "hello write failed: {e}"
        )));
    }
    // Bound the hello read so DNS-failed ssh tunnels don't wedge the thread
    // for a minute before the stderr reaper concludes.
    let hello =
        match tokio::time::timeout(HANDSHAKE_GRACE, codec::read_server_hello(&mut reader)).await {
            Err(_) => return Err(DisconnectReason::Timeout),
            Ok(Err(e)) => {
                return Err(DisconnectReason::HandshakeFailed(format!(
                    "server rejected connection: {e}"
                )));
            }
            Ok(Ok(v)) => v,
        };
    match hello {
        codec::VersionCompat::Exact(v) => log::info!("server handshake ok (v{v})"),
        codec::VersionCompat::PatchMismatch { peer, local } => {
            log::warn!("server version {peer} differs from client {local} (patch mismatch)");
        }
        codec::VersionCompat::MinorMismatch { peer, local } => {
            log::warn!(
                "server version {peer} differs from client {local} (minor mismatch, may be unstable)"
            );
        }
    }

    // Spawn writer task
    let writer_msg_rx = msg_rx;
    let write_handle = tokio::spawn(async move {
        while let Ok(msg) = tokio::task::block_in_place(|| writer_msg_rx.recv()) {
            // Use blocking recv in a spawned blocking task to avoid busy-waiting
            if let Err(e) = codec::encode_client_msg(&mut writer, &msg).await {
                log::warn!("write error: {e}");
                break;
            }
            use tokio::io::AsyncWriteExt;
            if writer.flush().await.is_err() {
                break;
            }
        }
    });

    // FlowAck: cumulative frame bytes after the ServerHello, sent every
    // 16 KiB from the reader loop and at most 50 ms after unacknowledged
    // data by a small ticker. Sent from this IO thread, never the UI.
    let acked = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let frame_bytes = {
        let received = received.clone();
        move || {
            received
                .load(std::sync::atomic::Ordering::Relaxed)
                .saturating_sub(codec::SERVER_HELLO_LEN as u64)
        }
    };
    let send_flow_ack = {
        let acked = acked.clone();
        let flow_tx = flow_tx.clone();
        move |received: u64| {
            if let Some(tx) = &flow_tx
                && received > acked.load(std::sync::atomic::Ordering::Relaxed)
                && tx.try_send(ClientMessage::FlowAck { received }).is_ok()
            {
                acked.store(received, std::sync::atomic::Ordering::Relaxed);
            }
        }
    };
    let flow_ticker = flow_tx.is_some().then(|| {
        let send_flow_ack = send_flow_ack.clone();
        let frame_bytes = frame_bytes.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(FLOW_ACK_INTERVAL);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                send_flow_ack(frame_bytes());
            }
        })
    });

    // Reader loop — reuse a single buffer across frames to avoid per-frame allocation.
    let mut frame_buf = Vec::with_capacity(64 * 1024);
    let mut exit: Result<(), DisconnectReason> = Ok(());
    loop {
        if flow_tx.is_some() {
            let received = frame_bytes();
            if received.saturating_sub(acked.load(std::sync::atomic::Ordering::Relaxed))
                >= FLOW_ACK_BYTES
            {
                send_flow_ack(received);
            }
        }
        match codec::read_frame_reuse(&mut reader, &mut frame_buf).await {
            Ok(codec::Frame::ServerMsg(msg)) => {
                if event_tx.send(ServerEvent::Control(msg)).is_err() {
                    break;
                }
                if let Some(ref proxy) = wake_proxy {
                    let _ = proxy.send_event(());
                }
            }
            Ok(codec::Frame::CellDelta(delta)) => {
                if event_tx.send(ServerEvent::CellDelta(delta)).is_err() {
                    break;
                }
                if let Some(ref proxy) = wake_proxy {
                    let _ = proxy.send_event(());
                }
            }
            Ok(codec::Frame::FullPaneSync(sync)) => {
                if event_tx.send(ServerEvent::FullPaneSync(sync)).is_err() {
                    break;
                }
                if let Some(ref proxy) = wake_proxy {
                    let _ = proxy.send_event(());
                }
            }
            Ok(codec::Frame::ClientMsg(_)) => {
                // Shouldn't receive client messages from server
            }
            Err(e) => {
                exit = Err(if e.kind() == io::ErrorKind::UnexpectedEof {
                    DisconnectReason::RemoteEof
                } else {
                    log::warn!("server read error: {e}");
                    DisconnectReason::Other(format!("server read error: {e}"))
                });
                break;
            }
        }
    }

    write_handle.abort();
    if let Some(t) = flow_ticker {
        t.abort();
    }
    exit
}

/// FlowAck cadence: every this many received bytes...
const FLOW_ACK_BYTES: u64 = 16 * 1024;
/// ...or this long after unacknowledged data arrived.
const FLOW_ACK_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);

/// Connect to a running server session, or spawn a new one.
/// Returns channels for bidirectional communication. `cancel` can be notified
/// to unwind the connection early (Esc while waiting for the first StateSync).
pub fn connect_or_spawn(
    session_name: &str,
    viewport: codec::ClientHello,
    wake_proxy: Option<EventLoopProxy<()>>,
    cancel: Arc<tokio::sync::Notify>,
) -> io::Result<(Sender<ClientMessage>, Receiver<ServerEvent>)> {
    // Validate session name using the same function as the server to prevent
    // divergent validation rules (client allows what server rejects or vice versa).
    if let Err(reason) = loom_session::names::validate_name(session_name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid session name: {reason}"),
        ));
    }
    // Launch the server if none is accepting connections — unless the one
    // we already launched is still alive (starting up, or wedged): a second
    // copy would only race it for the socket. Non-blocking; the IO thread
    // waits for the socket below.
    if !server_is_running() && !spawned_server_alive() {
        spawn_server()?;
    }

    let (msg_tx, msg_rx) = crossbeam_channel::bounded::<ClientMessage>(256);
    // Unbounded: reader must never block on send, otherwise it can't detect
    // socket EOF and the TUI freezes.  Memory is bounded in practice because
    // the main thread drains ~12 000 events/sec (budget=200 × 60 fps).
    let (event_tx, event_rx) = crossbeam_channel::unbounded::<ServerEvent>();

    let _session = session_name.to_string();
    std::thread::Builder::new()
        .name("server-io".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("tokio runtime");
            rt.block_on(async move {
                let stream = match wait_for_local_server(&cancel).await {
                    Ok(s) => s,
                    Err(reason) => {
                        log::error!("failed to connect to server: {reason}");
                        let _ = event_tx.send(ServerEvent::Disconnected(reason));
                        if let Some(ref proxy) = wake_proxy {
                            let _ = proxy.send_event(());
                        }
                        return;
                    }
                };

                #[cfg(unix)]
                let (reader, writer) = stream.into_split();
                #[cfg(windows)]
                let (reader, writer) = tokio::io::split(stream);
                let reason = tokio::select! {
                    r = run_protocol_io(
                        reader,
                        writer,
                        &viewport,
                        msg_rx,
                        event_tx.clone(),
                        wake_proxy.clone(),
                        None,
                    ) => match r {
                        Ok(()) => DisconnectReason::RemoteEof,
                        Err(r) => r,
                    },
                    _ = cancel.notified() => DisconnectReason::Cancelled,
                };
                let _ = event_tx.send(ServerEvent::Disconnected(reason));
                if let Some(ref proxy) = wake_proxy {
                    let _ = proxy.send_event(());
                }
            });
        })?;

    Ok((msg_tx, event_rx))
}

/// Connect to a remote loom-server. SSH (`ssh -W`) is always the bootstrap
/// channel; depending on `opts.transport` the data path is then upgraded to
/// the encrypted UDP (KCP) transport. `cancel` can be notified to kill the
/// ssh child and surface `DisconnectReason::Cancelled`.
pub fn connect_remote(
    host: &str,
    remote_port: u16,
    ssh_port: u16,
    opts: crate::remote_kcp::RemoteTransportOptions,
    viewport: codec::ClientHello,
    wake_proxy: Option<EventLoopProxy<()>>,
    cancel: Arc<tokio::sync::Notify>,
) -> io::Result<(Sender<ClientMessage>, Receiver<ServerEvent>)> {
    // Defence-in-depth: refuse to reach `ssh` with an unvalidated host even if
    // a future caller forgets to run its own check. `--` in the argv already
    // blocks option-injection, but keeping argv hygiene as a second layer.
    if let Err(e) = crate::remote_validate::validate_fields(host, remote_port, ssh_port) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid remote target: {e}"),
        ));
    }
    let (msg_tx, msg_rx) = crossbeam_channel::bounded::<ClientMessage>(256);
    // Unbounded: reader must never block on send, otherwise it can't detect
    // socket EOF and the TUI freezes.  Memory is bounded in practice because
    // the main thread drains ~12 000 events/sec (budget=200 × 60 fps).
    let (event_tx, event_rx) = crossbeam_channel::unbounded::<ServerEvent>();

    let host = host.to_string();
    let flow_tx = msg_tx.clone();

    std::thread::Builder::new()
        .name("remote-io".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("tokio runtime");
            rt.block_on(async move {
                let target = RemoteTarget {
                    host: &host,
                    remote_port,
                    ssh_port,
                    opts: &opts,
                };
                // `remote_session` races every phase against `cancel`, so Esc
                // during "Connecting" takes effect immediately, and a live UDP
                // session still gets to send CLOSE before this runtime ends.
                let reason = remote_session(
                    target,
                    &viewport,
                    msg_rx,
                    event_tx.clone(),
                    wake_proxy.clone(),
                    flow_tx,
                    &cancel,
                )
                .await;
                let _ = event_tx.send(ServerEvent::Disconnected(reason));
                if let Some(ref proxy) = wake_proxy {
                    let _ = proxy.send_event(());
                }
            });
        })?;

    Ok((msg_tx, event_rx))
}

#[derive(Clone, Copy)]
struct RemoteTarget<'a> {
    host: &'a str,
    remote_port: u16,
    ssh_port: u16,
    opts: &'a crate::remote_kcp::RemoteTransportOptions,
}

/// Outcome of offering the KCP upgrade over a fresh ssh tunnel.
enum Negotiated {
    /// UDP path established and selected; the tunnel can be closed.
    Kcp(loom_kcp::KcpStream),
    /// Continue on the tunnel (refused, punch failed, or never offered);
    /// the next bytes on it are the normal ClientHello. `server_replied`:
    /// the server answered the upgrade request, so it is new enough to
    /// understand `FlowAck`.
    Stream { server_replied: bool },
    /// The tunnel closed before an UpgradeReply: a server without KCP
    /// support, or ssh itself failed (decided from its stderr).
    ClosedBeforeReply,
    /// Forced `kcp` transport could not be used.
    Unavailable(String),
}

fn ssh_spawn_reason(e: io::Error) -> DisconnectReason {
    log::error!("failed to spawn ssh: {e}");
    if e.kind() == io::ErrorKind::NotFound {
        DisconnectReason::SshNotFound
    } else {
        DisconnectReason::SshSpawnFailed(e.to_string())
    }
}

/// One remote connection attempt, from spawning ssh to the end of the
/// protocol loop. Returns the reason to report.
async fn remote_session(
    target: RemoteTarget<'_>,
    viewport: &codec::ClientHello,
    msg_rx: crossbeam_channel::Receiver<ClientMessage>,
    event_tx: crossbeam_channel::Sender<ServerEvent>,
    wake_proxy: Option<EventLoopProxy<()>>,
    flow_tx: Sender<ClientMessage>,
    cancel: &tokio::sync::Notify,
) -> DisconnectReason {
    let spawn_started = std::time::Instant::now();
    // Cancelling while connecting drops the future, which kills ssh
    // (kill_on_drop) and stops any half-established UDP session.
    let path = tokio::select! {
        p = establish_data_path(target, spawn_started) => p,
        _ = cancel.notified() => return DisconnectReason::Cancelled,
    };
    match path {
        DataPath::Done(reason) => reason,
        DataPath::Kcp(stream) => {
            run_kcp_session(
                stream, viewport, msg_rx, event_tx, wake_proxy, flow_tx, cancel,
            )
            .await
        }
        DataPath::Ssh {
            mut tunnel,
            flow_ack,
        } => {
            let (stdin, stdout) = tunnel.take_stdio();
            if !flow_ack {
                log::debug!(
                    "remote {}: server not known to support FlowAck",
                    target.host
                );
            }
            let (proto_result, cancelled) = tokio::select! {
                r = run_protocol_io(
                    stdout,
                    stdin,
                    viewport,
                    msg_rx,
                    event_tx,
                    wake_proxy,
                    flow_ack.then_some(flow_tx),
                ) => (r, false),
                _ = cancel.notified() => (Ok(()), true),
            };
            let (exit_status, stderr_trimmed) = tunnel.shutdown().await;
            if cancelled {
                return DisconnectReason::Cancelled;
            }
            classify_disconnect(
                proto_result,
                &stderr_trimmed,
                exit_status,
                spawn_started.elapsed(),
            )
        }
    }
}

/// Where the loomtty protocol of a remote connection will run.
enum DataPath {
    Kcp(loom_kcp::KcpStream),
    /// The SSH stream. `flow_ack`: the server is known to understand
    /// `FlowAck` (an older server drops the connection on it).
    Ssh {
        tunnel: Box<SshTunnel>,
        flow_ack: bool,
    },
    /// The attempt already failed with this reason.
    Done(DisconnectReason),
}

/// Spawn ssh and, unless the transport is `ssh`, offer the UDP upgrade.
async fn establish_data_path(
    target: RemoteTarget<'_>,
    spawn_started: std::time::Instant,
) -> DataPath {
    use crate::remote_kcp::{
        cache_key, effective_transport, forget_flow_capable, is_flow_capable, remember_fallback,
        remember_flow_capable,
    };
    use loom_config::schema::RemoteTransport;

    let key = cache_key(target.host, target.remote_port);
    let ssh_path = |tunnel: SshTunnel, server_replied: bool| {
        if server_replied {
            remember_flow_capable(&key);
        }
        DataPath::Ssh {
            tunnel: Box::new(tunnel),
            flow_ack: server_replied || is_flow_capable(&key),
        }
    };
    let mode = effective_transport(target.opts.transport, &key);
    // `ssh -G` + DNS run while ssh connects.
    let udp_targets = (mode != RemoteTransport::Ssh).then(|| {
        let host = target.host.to_string();
        let udp_host = target.opts.udp_host.clone();
        let ssh_port = target.ssh_port;
        tokio::spawn(async move {
            crate::remote_kcp::resolve_udp_targets(&host, ssh_port, udp_host.as_deref()).await
        })
    });
    let spawn = || SshTunnel::spawn(target.host, target.remote_port, target.ssh_port, &[]);
    let mut tunnel = match spawn().await {
        Ok(t) => t,
        Err(e) => return DataPath::Done(ssh_spawn_reason(e)),
    };
    let Some(udp_targets) = udp_targets else {
        return ssh_path(tunnel, false);
    };
    let udp_targets = udp_targets.await.unwrap_or_default();
    let negotiated = {
        let stdin = tunnel.stdin.as_mut().expect("stdio present");
        let stdout = tunnel.stdout.as_mut().expect("stdio present");
        negotiate_kcp(stdin, stdout, &udp_targets, target.opts, mode, &key).await
    };
    match negotiated {
        Negotiated::Kcp(stream) => {
            remember_flow_capable(&key);
            let _ = tunnel
                .close_gracefully(std::time::Duration::from_secs(3))
                .await;
            log::info!(
                "remote {}: data path on UDP (KCP), established in {} ms",
                target.host,
                spawn_started.elapsed().as_millis()
            );
            DataPath::Kcp(stream)
        }
        Negotiated::Stream { server_replied } => {
            log::info!("remote {}: data path on the SSH stream", target.host);
            ssh_path(tunnel, server_replied)
        }
        Negotiated::Unavailable(why) => {
            let (_exit, stderr) = tunnel.shutdown().await;
            DataPath::Done(
                classify_ssh_stderr(&stderr).unwrap_or(DisconnectReason::TransportUnavailable(why)),
            )
        }
        Negotiated::ClosedBeforeReply => {
            let (exit, stderr) = tunnel.shutdown().await;
            if let Some(reason) = classify_ssh_stderr(&stderr) {
                return DataPath::Done(reason);
            }
            if exit.is_some_and(|s| !s.success()) && !stderr.is_empty() {
                return DataPath::Done(classify_disconnect(
                    Ok(()),
                    &stderr,
                    exit,
                    spawn_started.elapsed(),
                ));
            }
            if mode == RemoteTransport::Kcp {
                return DataPath::Done(DisconnectReason::TransportUnavailable(
                    "the server closed the connection on the upgrade request \
                     (a loomtty-server without KCP support?)"
                        .into(),
                ));
            }
            // A server that predates the upgrade: plain ssh from now on.
            log::info!(
                "remote {}: server does not support the UDP transport; using SSH",
                target.host
            );
            remember_fallback(&key);
            forget_flow_capable(&key);
            match spawn().await {
                Ok(t) => ssh_path(t, false),
                Err(e) => DataPath::Done(ssh_spawn_reason(e)),
            }
        }
    }
}

/// Offer the UDP upgrade on a fresh tunnel. `mode` is `Auto` or `Kcp`.
async fn negotiate_kcp<W, R>(
    stdin: &mut W,
    stdout: &mut R,
    udp_targets: &[std::net::Ipv4Addr],
    opts: &crate::remote_kcp::RemoteTransportOptions,
    mode: loom_config::schema::RemoteTransport,
    cache_key: &str,
) -> Negotiated
where
    W: tokio::io::AsyncWrite + Unpin,
    R: tokio::io::AsyncRead + Unpin,
{
    use loom_config::schema::RemoteTransport;
    use loom_kcp::bootstrap::{self, SELECT_KCP, SELECT_STREAM};
    use tokio::io::AsyncWriteExt;

    let forced = mode == RemoteTransport::Kcp;
    let not_offered = |why: String, server_replied: bool| {
        if forced {
            Negotiated::Unavailable(why)
        } else {
            log::info!("UDP transport not attempted: {why}");
            Negotiated::Stream { server_replied }
        }
    };
    let Some(&server_ip) = udp_targets.first() else {
        return not_offered(
            "no IPv4 address for the server (set `udp_host`?)".into(),
            false,
        );
    };
    let endpoint = match loom_kcp::ClientEndpoint::bind() {
        Ok(e) => e,
        Err(e) => return not_offered(format!("cannot bind a UDP socket: {e}"), false),
    };
    let candidate = match endpoint.advertise_for(server_ip) {
        Ok(c) => c,
        Err(e) => return not_offered(format!("no local address toward {server_ip}: {e}"), false),
    };
    let request = loom_kcp::UpgradeRequest {
        candidates: vec![candidate],
    };
    if bootstrap::write_request(stdin, &request).await.is_err() {
        return Negotiated::ClosedBeforeReply;
    }
    let reply = match tokio::time::timeout(HANDSHAKE_GRACE, bootstrap::read_reply(stdout)).await {
        Err(_) => return Negotiated::Unavailable("no reply to the upgrade request".into()),
        Ok(Err(e)) if e.kind() == io::ErrorKind::UnexpectedEof => {
            return Negotiated::ClosedBeforeReply;
        }
        Ok(Err(e)) => return Negotiated::Unavailable(format!("bad upgrade reply: {e}")),
        Ok(Ok(r)) => r,
    };
    let params = match reply {
        loom_kcp::UpgradeReply::Ok(p) => p,
        loom_kcp::UpgradeReply::Refused(status) => {
            let why = match status {
                loom_kcp::Status::Disabled => "disabled on the server ([remote.kcp])".to_string(),
                loom_kcp::Status::Busy => "the server has too many UDP sessions".to_string(),
                other => format!("refused by the server ({other:?})"),
            };
            // The server now expects a ClientHello on this stream.
            return not_offered(why, true);
        }
    };
    let server_addrs: Vec<std::net::SocketAddr> = udp_targets
        .iter()
        .map(|ip| std::net::SocketAddr::from((*ip, params.udp_port)))
        .collect();
    match endpoint
        .establish(&params, &server_addrs, opts.punch_timeout)
        .await
    {
        Ok(stream) => {
            if stdin.write_all(&[SELECT_KCP]).await.is_err() || stdin.flush().await.is_err() {
                return Negotiated::Unavailable("ssh closed before Select".into());
            }
            Negotiated::Kcp(stream)
        }
        Err(e) => {
            let _ = stdin.write_all(&[SELECT_STREAM]).await;
            let _ = stdin.flush().await;
            if forced {
                Negotiated::Unavailable(format!("{e} (UDP to {server_ip} blocked?)"))
            } else {
                log::info!("UDP transport: {e}; staying on SSH");
                crate::remote_kcp::remember_fallback(cache_key);
                Negotiated::Stream {
                    server_replied: true,
                }
            }
        }
    }
}

/// Run the protocol over an established KCP session and classify its end.
async fn run_kcp_session(
    stream: loom_kcp::KcpStream,
    viewport: &codec::ClientHello,
    msg_rx: crossbeam_channel::Receiver<ClientMessage>,
    event_tx: crossbeam_channel::Sender<ServerEvent>,
    wake_proxy: Option<EventLoopProxy<()>>,
    flow_tx: Sender<ClientMessage>,
    cancel: &tokio::sync::Notify,
) -> DisconnectReason {
    let mut done = stream.done;
    let closer = stream.closer;
    let (r, w) = tokio::io::split(stream.io);
    let (proto, cancelled) = tokio::select! {
        r = run_protocol_io(r, w, viewport, msg_rx, event_tx, wake_proxy, Some(flow_tx)) => (r, false),
        _ = cancel.notified() => (Ok(()), true),
    };
    // Ask the driver to flush and send CLOSE (the pipe alone is not enough:
    // the protocol writer task may still hold its half while blocked on the
    // UI channel). Wait for it, bounded, so the server does not have to
    // time the session out after this runtime ends.
    if let Some(closer) = &closer {
        closer.close();
    }
    let close = tokio::time::timeout(std::time::Duration::from_millis(2500), &mut done)
        .await
        .ok()
        .and_then(|r| r.ok());
    if let Some(reason) = close {
        log::info!("UDP session ended: {reason:?}");
    }
    if cancelled {
        return DisconnectReason::Cancelled;
    }
    kcp_disconnect_reason(proto, close)
}

/// A dead UDP path is a timeout (reconnect with a new session); otherwise
/// the protocol loop's own classification stands.
fn kcp_disconnect_reason(
    proto: Result<(), DisconnectReason>,
    close: Option<loom_kcp::CloseReason>,
) -> DisconnectReason {
    match (proto, close) {
        (_, Some(loom_kcp::CloseReason::Dead)) => DisconnectReason::Timeout,
        (Err(r), _) => r,
        (Ok(()), _) => DisconnectReason::RemoteEof,
    }
}

/// Fire-and-forget: probe a remote host for loom-server, query its sessions.
/// Sends the result through `result_tx`. Runs entirely in a background thread.
pub fn query_remote_sessions(
    host_name: &str,
    host: &str,
    remote_port: u16,
    ssh_port: u16,
    result_tx: crossbeam_channel::Sender<RemoteQueryResult>,
) {
    let host_name = host_name.to_string();
    let host = host.to_string();

    std::thread::Builder::new()
        .name("remote-query".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime");

            let result = rt.block_on(async {
                match tokio::time::timeout(
                    REMOTE_PROBE_TIMEOUT,
                    probe_remote(&host, remote_port, ssh_port),
                )
                .await
                {
                    Ok(r) => r,
                    Err(_) => RemoteProbeResult::Error(probe_timeout_message()),
                }
            });

            let _ = result_tx.send(RemoteQueryResult {
                host_name,
                host,
                port: remote_port,
                ssh_port,
                result,
            });
        })
        .ok();
}

/// Upper bound for one palette probe (ssh connect + auth + handshake +
/// ListSessions). ssh alone needs several round trips; on a ~200 ms link
/// with 10%+ loss a single lost handshake packet costs a 1-3 s TCP
/// retransmit, so the old 5 s cap killed ssh mid-auth and the palette
/// reported a healthy server as unreachable.
const REMOTE_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

fn probe_timeout_message() -> String {
    format!(
        "connection timed out: no answer within {} s (slow or lossy link?)",
        REMOTE_PROBE_TIMEOUT.as_secs()
    )
}

pub fn probe_remote_sessions_blocking(host: &str, remote_port: u16, ssh_port: u16) -> Vec<String> {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            log::warn!("failed to build probe runtime: {e}");
            return Vec::new();
        }
    };

    let result = rt.block_on(async {
        match tokio::time::timeout(
            REMOTE_PROBE_TIMEOUT,
            probe_remote(host, remote_port, ssh_port),
        )
        .await
        {
            Ok(r) => r,
            Err(_) => RemoteProbeResult::Error(probe_timeout_message()),
        }
    });

    match result {
        // Callers pick a session to attach to from this list: an ephemeral
        // session (the one `loomtty run` uses) is attached only by name.
        RemoteProbeResult::Sessions(sessions) => sessions
            .into_iter()
            .filter(|s| !s.is_ephemeral())
            .map(|s| s.name)
            .collect(),
        RemoteProbeResult::NoServer | RemoteProbeResult::Error(_) => Vec::new(),
    }
}

/// Internal: SSH tunnel → handshake → ListSessions → return result.
///
/// Three-way outcome:
///   - `Sessions(...)` — reached a loom-server and listed its sessions.
///   - `NoServer` — ssh connected, but nothing answered the handshake
///     (loom-server isn't running on the remote).
///   - `Error(msg)` — ssh itself failed (DNS, auth, refused, spawn). Stderr
///     tail drives the message, so the palette displays the real cause
///     instead of the misleading "(no loomtty-server)".
async fn probe_remote(host: &str, remote_port: u16, ssh_port: u16) -> RemoteProbeResult {
    if let Err(e) = crate::remote_validate::validate_fields(host, remote_port, ssh_port) {
        return RemoteProbeResult::Error(format!("invalid remote target: {e}"));
    }

    let mut tunnel = match SshTunnel::spawn(
        host,
        remote_port,
        ssh_port,
        &[
            "-o",
            "ConnectTimeout=10",
            "-o",
            "StrictHostKeyChecking=accept-new",
        ],
    )
    .await
    {
        Ok(t) => t,
        Err(e) => {
            if e.kind() == io::ErrorKind::NotFound {
                return RemoteProbeResult::Error("ssh binary not found in PATH".into());
            }
            return RemoteProbeResult::Error(format!("ssh spawn failed: {e}"));
        }
    };

    let (stdin, stdout) = tunnel.take_stdio();
    let mut reader = tokio::io::BufReader::new(stdout);
    let mut writer = tokio::io::BufWriter::new(stdin);

    let hello = codec::ClientHello {
        width: 800,
        height: 600,
        cell_width: 10.0,
        cell_height: 20.0,
        // `__control__` is the server's CLI-command sentinel: it passes the
        // session-name gate (which rejects any other `__`-prefixed name),
        // creates no session, and doesn't reset the idle-shutdown timer —
        // exactly what a list-only probe wants. `loomtty ls` uses the same.
        session_name: "__control__".to_string(),
    };

    // Wrap the whole handshake+ListSessions sequence so every early return
    // funnels through one cleanup path. We don't care *which* stage tripped —
    // the cleanup + stderr classification handles the diagnosis.
    let outcome: Result<Vec<SessionInfo>, ()> = async {
        codec::write_client_hello(&mut writer, &hello)
            .await
            .map_err(|_| ())?;
        codec::read_server_hello(&mut reader)
            .await
            .map_err(|_| ())?;
        codec::encode_client_msg(&mut writer, &ClientMessage::ListSessions { all: true })
            .await
            .map_err(|_| ())?;
        use tokio::io::AsyncWriteExt;
        let _ = writer.flush().await;
        loop {
            match codec::read_frame(&mut reader).await {
                Ok(codec::Frame::ServerMsg(ServerMessage::SessionList { sessions })) => {
                    return Ok(sessions);
                }
                Ok(_) => continue,
                Err(_) => return Err(()),
            }
        }
    }
    .await;

    let (_exit, stderr_trimmed) = tunnel.shutdown().await;

    match outcome {
        Ok(sessions) => RemoteProbeResult::Sessions(sessions),
        Err(()) => {
            // If ssh printed something recognizable it was an ssh-layer
            // failure (DNS/auth/refused), not "no server listening".
            if !stderr_trimmed.is_empty() {
                if let Some(reason) = classify_ssh_stderr(&stderr_trimmed) {
                    return RemoteProbeResult::Error(reason.to_string());
                }
                return RemoteProbeResult::Error(
                    stderr_trimmed
                        .lines()
                        .last()
                        .unwrap_or(&stderr_trimmed)
                        .to_string(),
                );
            }
            // ssh exited quietly or is still happy — the remote just isn't
            // running a loom-server.
            RemoteProbeResult::NoServer
        }
    }
}

/// Probe whether a loomtty server is currently accepting connections.
///
/// Non-destructive: on Unix it connects to the socket (removing a stale
/// one left by a crashed server); on Windows it uses `WaitNamedPipeW`
/// without consuming the server's single pipe instance. Shared by
/// `connect_or_spawn` and `loomtty web` so neither spawns a duplicate
/// daemon over a live one (which would corrupt the per-user socket).
pub(crate) fn server_is_running() -> bool {
    #[cfg(unix)]
    {
        let sock_path = transport::server_socket_path();
        if !sock_path.exists() {
            return false;
        }
        match std::os::unix::net::UnixStream::connect(&sock_path) {
            Ok(_) => true,
            Err(_) => {
                // Socket file exists but nobody is listening — stale.
                log::info!("removing stale server socket: {}", sock_path.display());
                let _ = std::fs::remove_file(&sock_path);
                false
            }
        }
    }
    #[cfg(windows)]
    {
        // Opening a named pipe consumes the server's only instance; probe
        // with WaitNamedPipeW (timeout 0 = just check existence) instead.
        use std::os::windows::ffi::OsStrExt;
        unsafe extern "system" {
            fn WaitNamedPipeW(name: *const u16, timeout: u32) -> i32;
        }
        let pipe_name = transport::server_pipe_name();
        let wide: Vec<u16> = std::ffi::OsStr::new(&pipe_name)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        unsafe { WaitNamedPipeW(wide.as_ptr(), 0) != 0 }
    }
}

/// How long to keep waiting on a server *we launched* that is still alive
/// but not yet accepting. Startup includes resolving the login-shell
/// environment (up to 5 s on macOS), so this must comfortably exceed that.
const SERVER_START_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// How long to keep retrying a server we did not launch (or one that exited
/// cleanly), e.g. one another client is restarting.
const SERVER_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// The server process this client launched, kept so we (a) never launch a
/// second copy while it is still starting, (b) can tell "it exited with an
/// error before serving anyone" (permanent — show why) from "it went away
/// after serving us" (transient — relaunch), and (c) reap it.
static SPAWNED_SERVER: Mutex<Option<SpawnedServer>> = Mutex::new(None);

struct SpawnedServer {
    child: std::process::Child,
    /// File the child's stderr (its log) goes to, and its length at launch:
    /// everything after `log_offset` belongs to this child.
    log_path: std::path::PathBuf,
    log_offset: u64,
    /// Set once a connection to it succeeded.
    served: bool,
}

enum SpawnedState {
    /// No server of ours is pending: either we never launched one, or it
    /// ended after having served us (a crash or a tray Quit — relaunching
    /// is the right response).
    None,
    /// Ours, still running.
    Alive,
    /// Ours, and it exited before ever accepting a connection.
    StartFailed(String),
}

fn spawned_server_state() -> SpawnedState {
    let mut guard = SPAWNED_SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let Some(spawned) = guard.as_mut() else {
        return SpawnedState::None;
    };
    let status = match spawned.child.try_wait() {
        Ok(None) => return SpawnedState::Alive,
        Ok(Some(status)) => status,
        Err(e) => {
            log::warn!("cannot poll the server process: {e}");
            *guard = None;
            return SpawnedState::None;
        }
    };
    let spawned = guard.take().expect("checked above");
    if spawned.served {
        log::warn!("server exited ({status}) after serving this client");
        return SpawnedState::None;
    }
    SpawnedState::StartFailed(describe_start_failure(
        &spawned.log_path,
        spawned.log_offset,
        status,
    ))
}

fn spawned_server_alive() -> bool {
    matches!(spawned_server_state(), SpawnedState::Alive)
}

fn mark_spawned_server_served() {
    let mut guard = SPAWNED_SERVER.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(spawned) = guard.as_mut() {
        spawned.served = true;
    }
}

/// Summarise why a launched server died: the last thing it logged (usually
/// the fatal error), plus where to find the full log.
fn describe_start_failure(
    log_path: &std::path::Path,
    log_offset: u64,
    status: std::process::ExitStatus,
) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let mut output = String::new();
    if let Ok(mut f) = std::fs::File::open(log_path)
        && f.seek(SeekFrom::Start(log_offset)).is_ok()
    {
        let _ = f.take(STDERR_TAIL_CAP as u64).read_to_string(&mut output);
    }
    let last = output
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        // env_logger lines start with "[<time> LEVEL target] "; the message
        // is what matters in a one-line banner.
        .map(|l| match (l.starts_with('['), l.find("] ")) {
            (true, Some(i)) => &l[i + 2..],
            _ => l,
        })
        .unwrap_or("no output");
    format!("{last} ({status}; log: {})", log_path.display())
}

#[cfg(unix)]
type LocalStream = tokio::net::UnixStream;
#[cfg(windows)]
type LocalStream = tokio::net::windows::named_pipe::NamedPipeClient;

/// Connect to the local server socket, waiting while a server we launched
/// is still starting. Gives up early — with a permanent reason — when that
/// server exits or hangs, so the reconnect loop doesn't launch copy after
/// copy of a server that can't start.
async fn wait_for_local_server(
    cancel: &tokio::sync::Notify,
) -> Result<LocalStream, DisconnectReason> {
    let started = std::time::Instant::now();
    loop {
        #[cfg(unix)]
        let attempt = tokio::net::UnixStream::connect(transport::server_socket_path()).await;
        #[cfg(windows)]
        let attempt = tokio::net::windows::named_pipe::ClientOptions::new()
            .open(transport::server_pipe_name());
        let err = match attempt {
            Ok(stream) => {
                mark_spawned_server_served();
                return Ok(stream);
            }
            Err(e) => e,
        };
        let waited = started.elapsed();
        match spawned_server_state() {
            SpawnedState::StartFailed(why) => {
                return Err(DisconnectReason::ServerStartFailed(why));
            }
            SpawnedState::Alive if waited >= SERVER_START_TIMEOUT => {
                return Err(DisconnectReason::ServerStartFailed(format!(
                    "the server process is running but has not accepted connections \
                     after {}s ({err})",
                    SERVER_START_TIMEOUT.as_secs(),
                )));
            }
            SpawnedState::None if waited >= SERVER_CONNECT_TIMEOUT => {
                return Err(DisconnectReason::Other(format!(
                    "failed to connect to local server: {err}"
                )));
            }
            SpawnedState::Alive | SpawnedState::None => {}
        }
        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_millis(20)) => {}
            _ = cancel.notified() => return Err(DisconnectReason::Cancelled),
        }
    }
}

fn spawn_server() -> io::Result<()> {
    use std::process::{Command, Stdio};
    let server_exe = crate::web::server_exe_path();

    // Ensure socket directory exists
    let sock_path = transport::server_socket_path();
    let log_dir = sock_path
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    std::fs::create_dir_all(&log_dir)?;

    // The server logs to stderr unless daemonized. Append it to the shared
    // server log rather than discarding it: it is the only record of why a
    // server failed to start, and `describe_start_failure` quotes it.
    let log_path = log_dir.join("server.log");
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;
    let log_offset = log.metadata().map(|m| m.len()).unwrap_or(0);

    log::info!("spawning server: {}", server_exe.display());

    let mut cmd = Command::new(&server_exe);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log));

    // Detach from our session/console so the server outlives the client.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }

    let child = cmd.spawn()?;
    *SPAWNED_SERVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(SpawnedServer {
        child,
        log_path,
        log_offset,
        served: false,
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn start_failure_quotes_only_this_launch_and_strips_log_prefix() {
        use std::os::unix::process::ExitStatusExt;
        let dir = std::env::temp_dir().join(format!("loom-start-failure-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("server.log");
        let earlier = "[2026-10-01T00:00:00Z ERROR loomtty_server] an older run's error\n";
        std::fs::write(
            &log,
            format!(
                "{earlier}[2026-10-01T00:00:01Z INFO  loomtty_server] starting\n\
                 Error: config: web.port: port 0 is OS-assigned ephemeral\n\n"
            ),
        )
        .unwrap();

        let msg = describe_start_failure(
            &log,
            earlier.len() as u64,
            std::process::ExitStatus::from_raw(1 << 8),
        );
        assert!(
            msg.starts_with("Error: config: web.port: port 0 is OS-assigned ephemeral ("),
            "{msg}"
        );
        assert!(msg.contains("exit status: 1"), "{msg}");
        assert!(msg.contains("server.log"), "{msg}");

        // A launch that logged nothing still produces a usable message.
        let len = std::fs::metadata(&log).unwrap().len();
        let silent = describe_start_failure(&log, len, std::process::ExitStatus::from_raw(1 << 8));
        assert!(silent.starts_with("no output ("), "{silent}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn server_start_failure_is_permanent() {
        assert!(DisconnectReason::ServerStartFailed("boom".into()).is_permanent());
    }

    #[test]
    fn classify_dns_failure() {
        let tail = "ssh: Could not resolve hostname bogus.example: Name or service not known\r\n";
        assert!(matches!(
            classify_ssh_stderr(tail),
            Some(DisconnectReason::DnsFailure(_))
        ));
    }

    #[test]
    fn classify_permission_denied() {
        let tail = "Permission denied (publickey,password).\r\n";
        assert!(matches!(
            classify_ssh_stderr(tail),
            Some(DisconnectReason::PermissionDenied(_))
        ));
    }

    #[test]
    fn classify_host_key_changed() {
        let tail = "@    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @\nHost key verification failed.\n";
        assert!(matches!(
            classify_ssh_stderr(tail),
            Some(DisconnectReason::HostKeyChanged(_))
        ));
    }

    #[test]
    fn classify_connection_refused() {
        let tail = "ssh: connect to host example.com port 22: Connection refused\r\n";
        assert!(matches!(
            classify_ssh_stderr(tail),
            Some(DisconnectReason::ConnectionRefused(_))
        ));
    }

    #[test]
    fn classify_timeout() {
        let tail = "ssh: connect to host example.com port 22: Operation timed out\r\n";
        assert!(matches!(
            classify_ssh_stderr(tail),
            Some(DisconnectReason::Timeout)
        ));
    }

    #[test]
    fn classify_unknown_returns_none() {
        assert!(classify_ssh_stderr("Debug: pure log noise").is_none());
        assert!(classify_ssh_stderr("").is_none());
    }

    #[test]
    fn permanent_flag_separates_retry_policy() {
        use DisconnectReason::*;
        assert!(DnsFailure("x".into()).is_permanent());
        assert!(PermissionDenied("x".into()).is_permanent());
        assert!(HostKeyChanged("x".into()).is_permanent());
        assert!(ConnectionRefused("x".into()).is_permanent());
        assert!(SshNotFound.is_permanent());
        assert!(InvalidTarget("x".into()).is_permanent());
        assert!(Cancelled.is_permanent());

        assert!(!Timeout.is_permanent());
        assert!(!RemoteEof.is_permanent());
        assert!(!Other("transient".into()).is_permanent());
    }

    #[test]
    fn classify_disconnect_prefers_stderr_match_over_proto_timeout() {
        // When ssh prints "Could not resolve hostname…", we want the reason
        // to be DnsFailure even though the protocol loop timed out waiting
        // for the server hello that never came.
        let r = classify_disconnect(
            Err(DisconnectReason::Timeout),
            "ssh: Could not resolve hostname foo: Name or service not known",
            Some(fake_exit(255)),
            std::time::Duration::from_secs(10),
        );
        assert!(matches!(r, DisconnectReason::DnsFailure(_)));
    }

    #[test]
    fn classify_disconnect_falls_through_to_proto_when_stderr_silent() {
        let r = classify_disconnect(
            Err(DisconnectReason::HandshakeFailed("bad magic".into())),
            "",
            Some(fake_exit(1)),
            std::time::Duration::from_secs(1),
        );
        assert!(matches!(r, DisconnectReason::HandshakeFailed(_)));
    }

    #[test]
    fn classify_disconnect_clean_exit_yields_remote_eof() {
        let r = classify_disconnect(
            Ok(()),
            "",
            Some(fake_exit(0)),
            std::time::Duration::from_secs(60),
        );
        assert!(matches!(r, DisconnectReason::RemoteEof));
    }

    /// Construct a fake `ExitStatus` with the given code for classification
    /// tests. Platform-specific because `ExitStatus` can only be built via
    /// `From<RawExitStatus>` extensions.
    fn fake_exit(code: i32) -> std::process::ExitStatus {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            std::process::ExitStatus::from_raw(code << 8)
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::ExitStatusExt;
            std::process::ExitStatus::from_raw(code as u32)
        }
    }

    #[test]
    fn stderr_tail_is_bounded() {
        let tail = StderrTail::default();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            // Feed more than the cap and verify only the trailing window is kept.
            let mut huge = Vec::new();
            for _ in 0..16 {
                huge.extend_from_slice(&b"x".repeat(1024));
            }
            huge.extend_from_slice(b"FINAL");
            let reader = std::io::Cursor::new(huge);
            drain_stderr(tokio::io::BufReader::new(reader), tail.clone()).await;
        });
        let snapshot = tail.snapshot();
        assert!(snapshot.len() <= STDERR_TAIL_CAP);
        assert!(snapshot.ends_with("FINAL"));
    }

    // ── KCP transport negotiation ──────────────────────────────────

    use crate::remote_kcp::RemoteTransportOptions;
    use loom_config::schema::RemoteTransport;
    use std::time::Duration;

    fn opts(punch_ms: u64) -> RemoteTransportOptions {
        RemoteTransportOptions {
            transport: RemoteTransport::Auto,
            udp_host: None,
            punch_timeout: Duration::from_millis(punch_ms),
        }
    }

    /// A fake server end of the ssh stream: reads the UpgradeRequest and
    /// answers with `reply` (or closes the stream when `None`), then
    /// returns the Select byte if one arrives.
    fn fake_server(
        reply: Option<loom_kcp::UpgradeReply>,
    ) -> (
        tokio::io::DuplexStream,
        tokio::io::DuplexStream,
        tokio::task::JoinHandle<Option<u8>>,
    ) {
        use tokio::io::AsyncReadExt;
        let (client_w, mut server_r) = tokio::io::duplex(4096);
        let (mut server_w, client_r) = tokio::io::duplex(4096);
        let task = tokio::spawn(async move {
            let req = loom_kcp::bootstrap::read_request(&mut server_r)
                .await
                .ok()?;
            assert!(matches!(req, loom_kcp::bootstrap::RequestRead::Request(_)));
            let reply = reply?;
            loom_kcp::bootstrap::write_reply(&mut server_w, &reply)
                .await
                .ok()?;
            let mut sel = [0u8; 1];
            server_r.read_exact(&mut sel).await.ok()?;
            Some(sel[0])
        });
        (client_w, client_r, task)
    }

    fn unanswered_params() -> loom_kcp::SessionParams {
        // A port nothing listens on: punching can never succeed.
        let port = std::net::UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        loom_kcp::SessionParams {
            session_id: 77,
            key: loom_kcp::SessionKey::from_bytes([5; 32]),
            udp_port: port,
            dup_delay_ms: 15,
            dup_max_bytes: 300,
            keepalive_ms: 1000,
            dead_after_ms: 15000,
        }
    }

    const LOCAL: [std::net::Ipv4Addr; 1] = [std::net::Ipv4Addr::LOCALHOST];

    #[tokio::test]
    async fn disabled_server_keeps_auto_on_the_stream_and_fails_forced_kcp() {
        let disabled = loom_kcp::UpgradeReply::Refused(loom_kcp::Status::Disabled);
        let (mut w, mut r, _t) = fake_server(Some(disabled.clone()));
        let n = negotiate_kcp(
            &mut w,
            &mut r,
            &LOCAL,
            &opts(300),
            RemoteTransport::Auto,
            "t:1",
        )
        .await;
        assert!(matches!(
            n,
            Negotiated::Stream {
                server_replied: true
            }
        ));
        let (mut w, mut r, _t) = fake_server(Some(disabled));
        let n = negotiate_kcp(
            &mut w,
            &mut r,
            &LOCAL,
            &opts(300),
            RemoteTransport::Kcp,
            "t:2",
        )
        .await;
        let Negotiated::Unavailable(why) = n else {
            panic!("forced kcp must fail")
        };
        assert!(why.contains("disabled"), "{why}");
        assert!(DisconnectReason::TransportUnavailable(why).is_permanent());
    }

    #[tokio::test]
    async fn eof_before_reply_is_reported_as_legacy_server() {
        let (mut w, mut r, _t) = fake_server(None);
        let n = negotiate_kcp(
            &mut w,
            &mut r,
            &LOCAL,
            &opts(300),
            RemoteTransport::Auto,
            "t:3",
        )
        .await;
        assert!(matches!(n, Negotiated::ClosedBeforeReply));
    }

    #[tokio::test]
    async fn blocked_udp_falls_back_with_select_s_and_is_negative_cached() {
        let key = "blocked-udp-test:7890";
        let (mut w, mut r, server) =
            fake_server(Some(loom_kcp::UpgradeReply::Ok(unanswered_params())));
        let started = std::time::Instant::now();
        let n = negotiate_kcp(
            &mut w,
            &mut r,
            &LOCAL,
            &opts(300),
            RemoteTransport::Auto,
            key,
        )
        .await;
        assert!(matches!(
            n,
            Negotiated::Stream {
                server_replied: true
            }
        ));
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_eq!(server.await.unwrap(), Some(b'S'));
        assert_eq!(
            crate::remote_kcp::effective_transport(RemoteTransport::Auto, key),
            RemoteTransport::Ssh,
            "a host whose UDP is blocked is not retried for a while"
        );
        // Forced mode reports the failure instead.
        let (mut w, mut r, _t) = fake_server(Some(loom_kcp::UpgradeReply::Ok(unanswered_params())));
        let n = negotiate_kcp(
            &mut w,
            &mut r,
            &LOCAL,
            &opts(300),
            RemoteTransport::Kcp,
            "t:4",
        )
        .await;
        assert!(matches!(n, Negotiated::Unavailable(_)));
    }

    #[tokio::test]
    async fn no_ipv4_target_skips_the_upgrade() {
        let (mut w, mut r, _t) = fake_server(None);
        let n = negotiate_kcp(
            &mut w,
            &mut r,
            &[],
            &opts(300),
            RemoteTransport::Auto,
            "t:5",
        )
        .await;
        assert!(matches!(
            n,
            Negotiated::Stream {
                server_replied: false
            }
        ));
        let n = negotiate_kcp(&mut w, &mut r, &[], &opts(300), RemoteTransport::Kcp, "t:6").await;
        assert!(matches!(n, Negotiated::Unavailable(_)));
    }

    #[tokio::test]
    async fn real_hub_upgrade_selects_kcp() {
        let hub = loom_kcp::UdpHub::bind(loom_kcp::HubConfig {
            bind: std::net::Ipv4Addr::LOCALHOST,
            ..Default::default()
        })
        .unwrap();
        let (client_w, mut server_r) = tokio::io::duplex(4096);
        let (mut server_w, client_r) = tokio::io::duplex(4096);
        let server_hub = hub.clone();
        let server = tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let loom_kcp::bootstrap::RequestRead::Request(req) =
                loom_kcp::bootstrap::read_request(&mut server_r)
                    .await
                    .unwrap()
            else {
                panic!()
            };
            let pending = server_hub.create_session(&req.candidates).unwrap();
            loom_kcp::bootstrap::write_reply(&mut server_w, &pending.reply())
                .await
                .unwrap();
            let mut sel = [0u8; 1];
            server_r.read_exact(&mut sel).await.unwrap();
            (sel[0], pending.activate())
        });
        let (mut w, mut r) = (client_w, client_r);
        let n = negotiate_kcp(
            &mut w,
            &mut r,
            &LOCAL,
            &opts(3000),
            RemoteTransport::Kcp,
            "t:7",
        )
        .await;
        let Negotiated::Kcp(mut client) = n else {
            panic!("expected the UDP path")
        };
        let (sel, mut srv) = server.await.unwrap();
        assert_eq!(sel, b'K');
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        client.io.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        srv.io.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping");
    }

    #[test]
    fn dead_udp_session_reconnects_as_timeout() {
        use loom_kcp::CloseReason;
        assert!(matches!(
            kcp_disconnect_reason(Err(DisconnectReason::RemoteEof), Some(CloseReason::Dead)),
            DisconnectReason::Timeout
        ));
        assert!(matches!(
            kcp_disconnect_reason(
                Err(DisconnectReason::RemoteEof),
                Some(CloseReason::PeerClosed)
            ),
            DisconnectReason::RemoteEof
        ));
        assert!(matches!(
            kcp_disconnect_reason(Ok(()), None),
            DisconnectReason::RemoteEof
        ));
        assert!(!DisconnectReason::Timeout.is_permanent());
    }

    /// Run `run_protocol_io` against a fake server that writes `frames`
    /// Pong frames; returns every FlowAck value it received and the total
    /// frame bytes written after the ServerHello.
    async fn flow_acks_from_client(flow: bool, frames: u64) -> (Vec<u64>, u64) {
        use tokio::io::AsyncWriteExt;
        let (client_io, server_io) = tokio::io::duplex(1 << 20);
        let (cr, cw) = tokio::io::split(client_io);
        let (msg_tx, msg_rx) = crossbeam_channel::unbounded();
        let (event_tx, event_rx) = crossbeam_channel::unbounded();
        let client = tokio::spawn(async move {
            let viewport = codec::ClientHello {
                session_name: "flow".into(),
                width: 800,
                height: 600,
                cell_width: 8.0,
                cell_height: 16.0,
            };
            let flow_tx = flow.then_some(msg_tx);
            run_protocol_io(cr, cw, &viewport, msg_rx, event_tx, None, flow_tx).await
        });
        let (sr, mut sw) = tokio::io::split(server_io);
        let mut sr = tokio::io::BufReader::new(sr);
        codec::read_client_hello(&mut sr).await.unwrap();
        codec::write_server_hello(&mut sw).await.unwrap();
        let mut total = 0u64;
        for seq in 0..frames {
            let f = codec::frame_server_msg(&ServerMessage::Pong {
                seq,
                client_time_us: seq,
            })
            .unwrap();
            total += f.len() as u64;
            sw.write_all(&f).await.unwrap();
        }
        sw.flush().await.unwrap();
        let mut acks = Vec::new();
        // Collect client frames for a while: the 50 ms ticker sends the
        // final FlowAck well within this.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(600);
        while let Ok(frame) = tokio::time::timeout_at(deadline, codec::read_frame(&mut sr)).await {
            if let codec::Frame::ClientMsg(ClientMessage::FlowAck { received }) = frame.unwrap() {
                acks.push(received);
            }
        }
        assert_eq!(
            event_rx.try_iter().count() as u64,
            frames,
            "every frame delivered"
        );
        drop((sr, sw));
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), client).await;
        (acks, total)
    }

    /// The client's FlowAck counts exactly the frame bytes after the
    /// ServerHello, which is what the server's `written` counts: an
    /// under-count would throttle the session forever, an over-count would
    /// disable the window.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn flow_ack_counts_frame_bytes_after_the_server_hello() {
        let (acks, total) = flow_acks_from_client(true, 3000).await;
        assert!(
            total > 2 * FLOW_ACK_BYTES,
            "enough data for byte-triggered acks"
        );
        assert!(acks.len() >= 2, "acks: {acks:?}");
        assert!(acks.windows(2).all(|w| w[0] < w[1]), "cumulative: {acks:?}");
        assert!(acks.iter().all(|&a| a <= total), "never above written");
        assert_eq!(*acks.last().unwrap(), total, "final ack covers every byte");
    }

    /// Without `flow_tx` (local server, or a remote one not known to
    /// understand FlowAck) no FlowAck is ever sent.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn no_flow_ack_without_flow_tx() {
        let (acks, _) = flow_acks_from_client(false, 3000).await;
        assert!(acks.is_empty(), "acks: {acks:?}");
    }
}
