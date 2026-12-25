//! The per-session KCP driver (same code on both sides).
//!
//! One task owns the `kcp::Kcp` instance, the sealer/opener pair, the
//! duplication scheduler and one end of an in-memory duplex pipe. The other
//! end of the pipe is the session's byte stream for the application
//! (`handle_client` on the server, `run_protocol_io` on the client), which
//! therefore does not know it runs over UDP.

use std::collections::VecDeque;
use std::io::Write;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::{Buf, BytesMut};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::bootstrap::SessionParams;
use crate::dup::{DupPolicy, Duplicator};
use crate::seal::{Direction, KCP_MTU, Kind, Opener, Sealer, SessionKey};
use crate::sys::TimerResolutionGuard;
use crate::{PUNCH_INTERVAL, RCV_WND, SND_WND};

/// Size of the in-memory pipe between the driver and the application.
pub const APP_PIPE_BYTES: usize = 64 * 1024;
/// Bytes pulled out of KCP ahead of the application before KCP's receive
/// queue is left to fill (which shrinks the advertised window).
const TO_APP_LIMIT: usize = 64 * 1024;
/// Largest chunk read from the application per KCP `send`.
const APP_READ_CHUNK: usize = 16 * 1024;
/// How long a closing session may spend flushing unacknowledged data.
const CLOSE_FLUSH: Duration = Duration::from_secs(2);
/// How long a server-shutdown close keeps reading the application pipe and
/// retransmitting so the final ServerShutdown frame reaches the client: at
/// least this long...
const SHUTDOWN_FLUSH: Duration = Duration::from_millis(300);
/// ...and at least two round trips plus a margin (one retransmission on a
/// lossy link), but never longer than this.
const SHUTDOWN_FLUSH_MAX: Duration = Duration::from_millis(1000);
/// After the peer's CLOSE, how long received stream data is still handed to
/// the application (the final frames before the close, e.g. ServerShutdown).
const PEER_CLOSE_DRAIN: Duration = Duration::from_secs(1);
/// How often a session logs its counters.
const STATS_INTERVAL: Duration = Duration::from_secs(60);

/// Where sealed datagrams go. Sends never block: a full socket buffer is
/// just loss, which KCP repairs.
pub trait DatagramSink: Send + Sync + 'static {
    fn send_to(&self, datagram: &[u8], to: SocketAddr);
}

impl DatagramSink for std::net::UdpSocket {
    fn send_to(&self, datagram: &[u8], to: SocketAddr) {
        if let Err(e) = std::net::UdpSocket::send_to(self, datagram, to)
            && e.kind() != std::io::ErrorKind::WouldBlock
        {
            log::debug!("udp send to {to} failed: {e}");
        }
    }
}

/// A received datagram and its source address.
pub type Inbound = (Vec<u8>, SocketAddr);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Client,
    Server,
}

/// Why a session ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseReason {
    /// The local application closed its end of the pipe.
    AppClosed,
    /// The peer sent CLOSE.
    PeerClosed,
    /// No authenticated datagram for the liveness timeout.
    Dead,
    /// The server is shutting down.
    Shutdown,
    /// Packet numbers exhausted.
    Exhausted,
    /// The datagram source went away (socket or hub closed).
    InboundClosed,
}

impl CloseReason {
    fn wire_code(self) -> u8 {
        match self {
            CloseReason::AppClosed => 0,
            CloseReason::Shutdown => 1,
            _ => 2,
        }
    }
}

/// Counters for logs and tests.
#[derive(Debug, Default)]
pub struct DriverStats {
    pub datagrams_sent: AtomicU64,
    pub datagrams_received: AtomicU64,
    pub duplicates_sent: AtomicU64,
    /// Datagrams that failed authentication or framing checks.
    pub dropped: AtomicU64,
    /// Authentic-looking datagrams already seen (mostly our peer's
    /// intentional duplicates) or older than the replay window.
    pub replayed: AtomicU64,
    pub pings_sent: AtomicU64,
    /// Last PING/PONG round trip in microseconds (0 = none yet).
    pub rtt_us: AtomicU64,
    pub established: AtomicBool,
}

/// Session configuration for a driver.
#[derive(Debug, Clone)]
pub struct DriverConfig {
    pub role: Role,
    pub session_id: u64,
    pub key: SessionKey,
    pub dup_delay: Duration,
    pub dup_max_bytes: usize,
    pub keepalive: Duration,
    pub dead_after: Duration,
    /// Addresses to send punch PINGs to until the path is up.
    pub punch_targets: Vec<SocketAddr>,
    /// Stop punching after this long.
    pub punch_for: Duration,
}

impl DriverConfig {
    pub fn from_params(role: Role, p: &SessionParams, punch_targets: Vec<SocketAddr>) -> Self {
        DriverConfig {
            role,
            session_id: p.session_id,
            key: p.key.clone(),
            dup_delay: Duration::from_millis(p.dup_delay_ms as u64),
            dup_max_bytes: p.dup_max_bytes as usize,
            keepalive: Duration::from_millis(p.keepalive_ms.max(100) as u64),
            dead_after: Duration::from_millis(p.dead_after_ms.max(1000) as u64),
            punch_targets,
            punch_for: crate::HANDSHAKE_GRACE,
        }
    }
}

/// The application side of an established session.
pub struct KcpStream {
    /// The session's byte stream.
    pub io: DuplexStream,
    /// Resolves when the driver ends (after a normal close it has already
    /// sent CLOSE to the peer).
    pub done: JoinHandle<CloseReason>,
    pub stats: Arc<DriverStats>,
    /// Ends the session explicitly (flush, then CLOSE to the peer). Closing
    /// the pipe does the same, but only once every clone of both halves is
    /// gone, which a task blocked elsewhere can delay indefinitely.
    pub closer: Option<KcpCloser>,
}

/// Handle that asks a session's driver to close.
pub struct KcpCloser(watch::Sender<bool>);

impl KcpCloser {
    pub fn new(tx: watch::Sender<bool>) -> KcpCloser {
        KcpCloser(tx)
    }

    pub fn close(&self) {
        let _ = self.0.send(true);
    }
}

/// A freshly spawned driver.
pub struct Spawned {
    pub app: DuplexStream,
    /// Becomes true once the path is established (client: authenticated
    /// PONG received; server: first authenticated datagram).
    pub established: watch::Receiver<bool>,
    pub done: JoinHandle<CloseReason>,
    pub stats: Arc<DriverStats>,
}

/// Start a driver task. `shutdown` (if any) turning true closes the session
/// with reason [`CloseReason::Shutdown`] after a short flush.
pub fn spawn_driver(
    cfg: DriverConfig,
    inbound: mpsc::Receiver<Inbound>,
    sink: Arc<dyn DatagramSink>,
    shutdown: Option<watch::Receiver<bool>>,
) -> Spawned {
    let (app, driver_end) = tokio::io::duplex(APP_PIPE_BYTES);
    let (est_tx, est_rx) = watch::channel(false);
    let stats = Arc::new(DriverStats::default());
    let engine = Engine::new(cfg, sink, stats.clone());
    let done = tokio::spawn(run(engine, driver_end, inbound, shutdown, est_tx));
    Spawned {
        app,
        established: est_rx,
        done,
        stats,
    }
}

/// KCP output callback: collects output buffers for sealing.
#[derive(Clone, Default)]
struct Collect(Arc<Mutex<VecDeque<Vec<u8>>>>);

impl Write for Collect {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(buf.to_vec());
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct Engine {
    cfg: DriverConfig,
    kcp: kcp::Kcp<Collect>,
    out: Collect,
    sealer: Sealer,
    opener: Opener,
    dup: Duplicator,
    sink: Arc<dyn DatagramSink>,
    stats: Arc<DriverStats>,
    peer: Option<SocketAddr>,
    established: bool,
    start: Instant,
    last_rx: Instant,
    last_tx: Instant,
    next_punch: Option<Instant>,
    punch_until: Instant,
    next_stats: Instant,
    fatal: Option<CloseReason>,
    scratch: Vec<u8>,
}

impl Engine {
    fn new(cfg: DriverConfig, sink: Arc<dyn DatagramSink>, stats: Arc<DriverStats>) -> Engine {
        let now = Instant::now();
        let (send_dir, recv_dir) = match cfg.role {
            Role::Client => (Direction::ClientToServer, Direction::ServerToClient),
            Role::Server => (Direction::ServerToClient, Direction::ClientToServer),
        };
        let out = Collect::default();
        // KCP needs a conversation id; it carries no security meaning.
        let mut kcp = kcp::Kcp::new_stream(cfg.session_id as u32, out.clone());
        kcp.set_nodelay(true, 10, 2, true);
        kcp.set_wndsize(SND_WND, RCV_WND);
        kcp.set_mtu(KCP_MTU).expect("valid KCP MTU");
        // Liveness is ours (dead_after), not KCP's retransmission count.
        kcp.set_maximum_resend_times(1000);
        Engine {
            sealer: Sealer::new(&cfg.key, cfg.session_id, send_dir),
            opener: Opener::new(&cfg.key, cfg.session_id, recv_dir),
            dup: Duplicator::new(
                DupPolicy {
                    delay: cfg.dup_delay,
                    max_bytes: cfg.dup_max_bytes,
                },
                now,
            ),
            punch_until: now + cfg.punch_for,
            next_punch: (!cfg.punch_targets.is_empty()).then_some(now),
            cfg,
            kcp,
            out,
            sink,
            stats,
            peer: None,
            established: false,
            start: now,
            last_rx: now,
            last_tx: now,
            next_stats: now + STATS_INTERVAL,
            fatal: None,
            scratch: vec![0u8; KCP_MTU],
        }
    }

    fn now_ms(&self) -> u32 {
        self.start.elapsed().as_millis() as u32
    }

    fn now_us(&self) -> u64 {
        self.start.elapsed().as_micros() as u64
    }

    fn backlogged(&self) -> bool {
        self.kcp.wait_snd() >= SND_WND as usize / 2
    }

    /// Seal and send one datagram, scheduling a duplicate when the policy
    /// allows it.
    fn send_kind(&mut self, kind: Kind, body: &[u8], to: SocketAddr) {
        let datagram = match self.sealer.seal(kind, body) {
            Ok(d) => d,
            Err(crate::seal::SealError::Exhausted) => {
                self.fatal = Some(CloseReason::Exhausted);
                return;
            }
            Err(e) => {
                log::warn!("kcp: cannot seal {kind:?} ({} bytes): {e:?}", body.len());
                return;
            }
        };
        self.sink.send_to(&datagram, to);
        self.stats.datagrams_sent.fetch_add(1, Ordering::Relaxed);
        let now = Instant::now();
        self.last_tx = now;
        let backlogged = self.backlogged();
        self.dup
            .consider(1 + body.len(), &datagram, backlogged, now);
    }

    /// Seal every KCP output buffer as a DATA datagram to the peer.
    fn emit(&mut self) {
        loop {
            let next = self
                .out
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pop_front();
            let Some(buf) = next else { break };
            if let Some(peer) = self.peer {
                self.send_kind(Kind::Data, &buf, peer);
            }
        }
    }

    fn flush_kcp(&mut self) {
        let _ = self.kcp.flush();
        self.emit();
    }

    fn ping(&mut self, to: SocketAddr, punch: bool) {
        let mut body = [0u8; 9];
        body[..8].copy_from_slice(&self.now_us().to_le_bytes());
        body[8] = punch as u8;
        self.stats.pings_sent.fetch_add(1, Ordering::Relaxed);
        self.send_kind(Kind::Ping, &body, to);
    }

    fn punching(&self) -> bool {
        match self.cfg.role {
            Role::Client => !self.established,
            Role::Server => self.peer.is_none(),
        }
    }

    fn mark_established(&mut self) {
        if !self.established {
            self.established = true;
            self.stats.established.store(true, Ordering::Release);
            log::info!(
                "kcp session {:016x}: path established via {:?} after {} ms",
                self.cfg.session_id,
                self.peer,
                self.start.elapsed().as_millis()
            );
        }
    }

    fn on_datagram(&mut self, datagram: &[u8], from: SocketAddr) -> Option<CloseReason> {
        let opened = match self.opener.open(datagram) {
            Ok(o) => o,
            Err(crate::seal::OpenError::Replayed) => {
                self.stats.replayed.fetch_add(1, Ordering::Relaxed);
                return None;
            }
            Err(e) => {
                let n = self.stats.dropped.fetch_add(1, Ordering::Relaxed);
                if n < 10 || n.is_power_of_two() {
                    log::debug!("kcp: dropped datagram from {from}: {e:?} (#{})", n + 1);
                }
                return None;
            }
        };
        self.stats
            .datagrams_received
            .fetch_add(1, Ordering::Relaxed);
        self.last_rx = Instant::now();
        match self.peer {
            None => self.peer = Some(from),
            // Roaming (mosh semantics): only the newest datagram moves us.
            Some(p) if p != from && opened.newest => {
                log::info!(
                    "kcp session {:016x}: peer moved {p} -> {from}",
                    self.cfg.session_id
                );
                self.peer = Some(from);
            }
            _ => {}
        }
        if self.cfg.role == Role::Server {
            self.mark_established();
        }
        match opened.kind {
            Kind::Data => {
                let _ = self.kcp.input(&opened.body);
            }
            Kind::Ping => {
                if opened.body.len() >= 8 {
                    let echo: [u8; 8] = opened.body[..8].try_into().expect("8 bytes");
                    self.send_kind(Kind::Pong, &echo, from);
                }
            }
            Kind::Pong => {
                if opened.body.len() >= 8 {
                    let sent = u64::from_le_bytes(opened.body[..8].try_into().expect("8 bytes"));
                    let rtt = self.now_us().saturating_sub(sent);
                    self.stats.rtt_us.store(rtt.max(1), Ordering::Relaxed);
                }
                self.mark_established();
            }
            Kind::Close => return Some(CloseReason::PeerClosed),
        }
        None
    }

    /// Move received stream bytes out of KCP, but never more than
    /// `TO_APP_LIMIT` ahead of the application, so a slow reader shrinks
    /// KCP's advertised window instead of growing our buffer.
    fn pull_app(&mut self, to_app: &mut BytesMut) -> bool {
        let mut pulled = false;
        while to_app.len() < TO_APP_LIMIT {
            match self.kcp.recv(&mut self.scratch) {
                Ok(n) => {
                    to_app.extend_from_slice(&self.scratch[..n]);
                    pulled = true;
                }
                Err(_) => break,
            }
        }
        pulled
    }

    /// Timers: KCP update, due duplicates, punching, keepalive, liveness.
    fn on_timer(&mut self, now: Instant) -> Option<CloseReason> {
        let _ = self.kcp.update(self.now_ms());
        self.emit();
        while let Some(copy) = self.dup.pop_due(now) {
            if let Some(peer) = self.peer {
                self.sink.send_to(&copy, peer);
                self.stats.duplicates_sent.fetch_add(1, Ordering::Relaxed);
            }
        }
        if self.punching() {
            if now >= self.punch_until {
                self.next_punch = None;
            } else if let Some(at) = self.next_punch
                && now >= at
            {
                for target in self.cfg.punch_targets.clone() {
                    self.ping(target, true);
                }
                self.next_punch = Some(now + PUNCH_INTERVAL);
            }
        } else {
            self.next_punch = None;
        }
        if let Some(peer) = self.peer
            && now.saturating_duration_since(self.last_tx) >= self.cfg.keepalive
        {
            self.ping(peer, false);
        }
        if now.saturating_duration_since(self.last_rx) >= self.cfg.dead_after {
            log::info!(
                "kcp session {:016x}: no datagram for {} s, closing",
                self.cfg.session_id,
                self.cfg.dead_after.as_secs()
            );
            return Some(CloseReason::Dead);
        }
        if now >= self.next_stats {
            self.next_stats = now + STATS_INTERVAL;
            self.log_stats();
        }
        self.fatal
    }

    /// Flush window for a server-shutdown close: two measured round trips
    /// plus 100 ms, within [`SHUTDOWN_FLUSH`, `SHUTDOWN_FLUSH_MAX`].
    fn shutdown_flush(&self) -> Duration {
        let rtt = Duration::from_micros(self.stats.rtt_us.load(Ordering::Relaxed));
        (rtt * 2 + Duration::from_millis(100)).clamp(SHUTDOWN_FLUSH, SHUTDOWN_FLUSH_MAX)
    }

    fn log_stats(&self) {
        let s = &self.stats;
        log::info!(
            "kcp session {:016x}: rtt={}ms sent={} recv={} dup_sent={} dup_or_replay_rx={} dropped={} wait_snd={}",
            self.cfg.session_id,
            s.rtt_us.load(Ordering::Relaxed) / 1000,
            s.datagrams_sent.load(Ordering::Relaxed),
            s.datagrams_received.load(Ordering::Relaxed),
            s.duplicates_sent.load(Ordering::Relaxed),
            s.replayed.load(Ordering::Relaxed),
            s.dropped.load(Ordering::Relaxed),
            self.kcp.wait_snd(),
        );
    }

    fn next_wake(&self, now: Instant, closing: Option<Instant>) -> Instant {
        let kcp_ms = self.kcp.check(self.now_ms()).max(1) as u64;
        let mut wake = now + Duration::from_millis(kcp_ms);
        let mut consider = |t: Option<Instant>| {
            if let Some(t) = t
                && t < wake
            {
                wake = t;
            }
        };
        consider(self.dup.next_due());
        consider(self.next_punch);
        consider(self.peer.map(|_| self.last_tx + self.cfg.keepalive));
        consider(Some(self.last_rx + self.cfg.dead_after));
        consider(closing);
        consider(Some(self.next_stats));
        wake.max(now + Duration::from_millis(1))
    }

    async fn send_close(&mut self, reason: CloseReason) {
        let Some(peer) = self.peer else { return };
        // Three fresh datagrams (new packet numbers, so the replay window
        // does not discard the repeats), 20 ms apart.
        for i in 0..3 {
            self.send_kind(Kind::Close, &[reason.wire_code()], peer);
            if i < 2 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }
}

/// Hand everything KCP has already reassembled to the application, bounded
/// by `PEER_CLOSE_DRAIN` in case the application stopped reading.
async fn drain_to_app<W>(eng: &mut Engine, app_w: &mut W, to_app: &mut BytesMut)
where
    W: tokio::io::AsyncWrite + Unpin,
{
    let deadline = Instant::now() + PEER_CLOSE_DRAIN;
    loop {
        eng.pull_app(to_app);
        if to_app.is_empty() {
            break;
        }
        match tokio::time::timeout_at(deadline, app_w.write_all(&to_app[..])).await {
            Ok(Ok(())) => to_app.clear(),
            _ => break,
        }
    }
    let _ = tokio::time::timeout_at(deadline, app_w.flush()).await;
}

async fn wait_shutdown(rx: &mut Option<watch::Receiver<bool>>) {
    match rx {
        Some(r) => loop {
            if *r.borrow_and_update() {
                return;
            }
            if r.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        },
        None => std::future::pending().await,
    }
}

async fn run(
    mut eng: Engine,
    app: DuplexStream,
    mut inbound: mpsc::Receiver<Inbound>,
    mut shutdown: Option<watch::Receiver<bool>>,
    established_tx: watch::Sender<bool>,
) -> CloseReason {
    let _timer = TimerResolutionGuard::acquire();
    let (mut app_r, mut app_w) = tokio::io::split(app);
    let mut to_app = BytesMut::new();
    let mut read_buf = vec![0u8; APP_READ_CHUNK];
    let mut app_eof = false;
    // (deadline, reason) once the session is closing.
    let mut closing: Option<(Instant, CloseReason)> = None;
    let _ = eng.kcp.update(eng.now_ms());

    let reason = loop {
        let now = Instant::now();
        if let Some(r) = eng.on_timer(now) {
            break r;
        }
        if eng.established && !*established_tx.borrow() {
            let _ = established_tx.send(true);
        }
        if let Some((deadline, reason)) = closing {
            let flushed = match reason {
                CloseReason::Shutdown => app_eof && eng.kcp.wait_snd() == 0,
                _ => eng.kcp.wait_snd() == 0,
            };
            if eng.peer.is_none() || flushed || now >= deadline {
                eng.send_close(reason).await;
                break reason;
            }
        }
        let wake = eng.next_wake(now, closing.map(|(d, _)| d));
        let reading_allowed = match closing {
            None => true,
            Some((_, CloseReason::Shutdown)) => true,
            Some(_) => false,
        };
        let can_read = !app_eof
            && reading_allowed
            && eng.peer.is_some()
            && eng.kcp.wait_snd() < SND_WND as usize;
        tokio::select! {
            biased;
            msg = inbound.recv() => {
                let Some((d, from)) = msg else {
                    break CloseReason::InboundClosed;
                };
                let mut r = eng.on_datagram(&d, from);
                while r.is_none() {
                    match inbound.try_recv() {
                        Ok((d, from)) => r = eng.on_datagram(&d, from),
                        Err(_) => break,
                    }
                }
                if let Some(r) = r {
                    break r;
                }
                eng.pull_app(&mut to_app);
                eng.flush_kcp();
            }
            res = app_w.write(&to_app), if !to_app.is_empty() => {
                match res {
                    Ok(n) => {
                        to_app.advance(n);
                        if to_app.is_empty() && eng.pull_app(&mut to_app) {
                            // Reading may have reopened KCP's window.
                            eng.flush_kcp();
                        }
                    }
                    Err(_) => {
                        to_app.clear();
                        app_eof = true;
                        if closing.is_none() {
                            closing = Some((Instant::now() + CLOSE_FLUSH, CloseReason::AppClosed));
                        }
                    }
                }
            }
            res = app_r.read(&mut read_buf), if can_read => {
                match res {
                    Ok(0) | Err(_) => {
                        app_eof = true;
                        if closing.is_none() {
                            closing = Some((Instant::now() + CLOSE_FLUSH, CloseReason::AppClosed));
                        }
                    }
                    Ok(n) => {
                        let _ = eng.kcp.send(&read_buf[..n]);
                        // nodelay: keystrokes and small frames go out now,
                        // not at the next update tick.
                        eng.flush_kcp();
                    }
                }
            }
            _ = wait_shutdown(&mut shutdown) => {
                shutdown = None;
                // Server: process shutdown (keep reading briefly so the final
                // frame gets out). Client: the application asked to close.
                closing = Some(match eng.cfg.role {
                    Role::Server => (Instant::now() + eng.shutdown_flush(), CloseReason::Shutdown),
                    Role::Client => (Instant::now() + CLOSE_FLUSH, CloseReason::AppClosed),
                });
            }
            _ = tokio::time::sleep_until(wake) => {}
        }
    };
    if reason == CloseReason::PeerClosed {
        // Data that arrived before (or in the same batch as) the CLOSE is
        // part of the stream: deliver it before the pipe closes.
        drain_to_app(&mut eng, &mut app_w, &mut to_app).await;
    }
    eng.log_stats();
    log::info!("kcp session {:016x} ended: {reason:?}", eng.cfg.session_id);
    reason
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    const CA: &str = "192.0.2.1:1000";
    const SA: &str = "198.51.100.1:2000";

    type SentLog = Arc<Mutex<Vec<(Vec<u8>, SocketAddr)>>>;

    /// In-memory link: datagrams sent to `to` are delivered (with source
    /// `from`) to the matching inbound channel unless the link is cut.
    struct Link {
        deliver: mpsc::Sender<Inbound>,
        from: SocketAddr,
        cut: Arc<AtomicBool>,
        sent: SentLog,
    }

    impl DatagramSink for Link {
        fn send_to(&self, d: &[u8], to: SocketAddr) {
            self.sent.lock().unwrap().push((d.to_vec(), to));
            if !self.cut.load(Ordering::Acquire) {
                let _ = self.deliver.try_send((d.to_vec(), self.from));
            }
        }
    }

    fn cfg(role: Role, targets: Vec<SocketAddr>) -> DriverConfig {
        DriverConfig {
            role,
            session_id: 0xabcdef,
            key: SessionKey::from_bytes([3; 32]),
            dup_delay: Duration::from_millis(15),
            dup_max_bytes: 300,
            keepalive: Duration::from_millis(1000),
            dead_after: Duration::from_millis(15_000),
            punch_targets: targets,
            punch_for: Duration::from_secs(30),
        }
    }

    struct Pair {
        client: Spawned,
        server: Spawned,
        cut: Arc<AtomicBool>,
        server_sent: SentLog,
    }

    fn pair() -> Pair {
        let (c_tx, c_rx) = mpsc::channel(4096);
        let (s_tx, s_rx) = mpsc::channel(4096);
        let cut = Arc::new(AtomicBool::new(false));
        let server_sent = Arc::new(Mutex::new(Vec::new()));
        let client_link = Arc::new(Link {
            deliver: s_tx,
            from: CA.parse().unwrap(),
            cut: cut.clone(),
            sent: Default::default(),
        });
        let server_link = Arc::new(Link {
            deliver: c_tx,
            from: SA.parse().unwrap(),
            cut: cut.clone(),
            sent: server_sent.clone(),
        });
        let server = spawn_driver(
            cfg(Role::Server, vec![CA.parse().unwrap()]),
            s_rx,
            server_link,
            None,
        );
        let client = spawn_driver(
            cfg(Role::Client, vec![SA.parse().unwrap()]),
            c_rx,
            client_link,
            None,
        );
        Pair {
            client,
            server,
            cut,
            server_sent,
        }
    }

    async fn established(s: &mut Spawned) {
        tokio::time::timeout(Duration::from_secs(5), s.established.wait_for(|v| *v))
            .await
            .expect("established in time")
            .expect("driver alive");
    }

    #[tokio::test(start_paused = true)]
    async fn bytes_flow_both_ways_after_punching() {
        let mut p = pair();
        established(&mut p.client).await;
        p.client.app.write_all(b"key").await.unwrap();
        let mut buf = [0u8; 3];
        p.server.app.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"key");
        let reply = vec![7u8; 100_000];
        p.server.app.write_all(&reply).await.unwrap();
        let mut got = vec![0u8; reply.len()];
        p.client.app.read_exact(&mut got).await.unwrap();
        assert_eq!(got, reply);
        // Copies of the small datagrams (the key, acks) go out 15 ms later.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(p.client.stats.duplicates_sent.load(Ordering::Relaxed) > 0);
    }

    #[tokio::test(start_paused = true)]
    async fn app_close_sends_close_and_peer_sees_eof() {
        let mut p = pair();
        established(&mut p.client).await;
        drop(p.client.app);
        let reason = tokio::time::timeout(Duration::from_secs(5), p.server.done)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reason, CloseReason::PeerClosed);
        let mut buf = [0u8; 1];
        assert_eq!(p.server.app.read(&mut buf).await.unwrap(), 0);
        assert_eq!(p.client.done.await.unwrap(), CloseReason::AppClosed);
    }

    #[tokio::test(start_paused = true)]
    async fn keepalive_then_dead_after_silence() {
        let mut p = pair();
        established(&mut p.client).await;
        let before = p.client.stats.pings_sent.load(Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert!(p.client.stats.pings_sent.load(Ordering::Relaxed) >= before + 2);
        assert!(!p.client.done.is_finished());
        p.cut.store(true, Ordering::Release);
        let reason = tokio::time::timeout(Duration::from_secs(20), &mut p.client.done)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reason, CloseReason::Dead);
        let mut buf = [0u8; 1];
        assert_eq!(p.client.app.read(&mut buf).await.unwrap(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn slow_reader_stops_the_sender_reading_its_app() {
        let mut p = pair();
        established(&mut p.client).await;
        // The client application does not read. The server keeps writing
        // until KCP's window and the pipes are full; that must happen
        // after a bounded amount of data, not after everything.
        let written = Arc::new(AtomicUsize::new(0));
        let w = written.clone();
        let mut server_app = p.server.app;
        let writer = tokio::spawn(async move {
            let chunk = vec![1u8; 8192];
            loop {
                if server_app.write_all(&chunk).await.is_err() {
                    break;
                }
                w.fetch_add(chunk.len(), Ordering::Relaxed);
            }
        });
        tokio::time::sleep(Duration::from_secs(3)).await;
        let stuck_at = written.load(Ordering::Relaxed);
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(
            written.load(Ordering::Relaxed),
            stuck_at,
            "writer kept going"
        );
        // pipe (64 KiB) + to_app (64 KiB) + KCP rcv window + send window
        // + pipe on the server side: well under 2 MiB.
        assert!(
            stuck_at < 2 * 1024 * 1024,
            "unbounded buffering: {stuck_at}"
        );
        // Once the client reads, data flows again.
        let mut sink = vec![0u8; 256 * 1024];
        p.client.app.read_exact(&mut sink).await.unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(written.load(Ordering::Relaxed) > stuck_at);
        writer.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn roaming_follows_only_the_newest_authenticated_datagram() {
        let (s_tx, s_rx) = mpsc::channel(64);
        let sent = Arc::new(Mutex::new(Vec::new()));
        let (dummy_tx, _dummy_rx) = mpsc::channel(64);
        let link = Arc::new(Link {
            deliver: dummy_tx,
            from: SA.parse().unwrap(),
            cut: Arc::new(AtomicBool::new(true)),
            sent: sent.clone(),
        });
        let mut server = spawn_driver(cfg(Role::Server, vec![]), s_rx, link, None);
        let key = SessionKey::from_bytes([3; 32]);
        let mut client = Sealer::new(&key, 0xabcdef, Direction::ClientToServer);
        let a: SocketAddr = "192.0.2.10:1".parse().unwrap();
        let b: SocketAddr = "192.0.2.11:1".parse().unwrap();
        let c: SocketAddr = "192.0.2.12:1".parse().unwrap();
        let d: SocketAddr = "192.0.2.13:1".parse().unwrap();
        let ping = |s: &mut Sealer| s.seal(Kind::Ping, &[0u8; 9]).unwrap();
        let p1 = ping(&mut client);
        let p2 = ping(&mut client);
        let p3 = ping(&mut client);
        s_tx.send((p1, a)).await.unwrap();
        established(&mut server).await;
        s_tx.send((p3, b)).await.unwrap(); // newest from b: moves
        s_tx.send((p2, c)).await.unwrap(); // older from c: does not move
        let mut forged = ping(&mut client);
        forged[20] ^= 1;
        s_tx.send((forged, d)).await.unwrap(); // unauthenticated: ignored
        tokio::time::sleep(Duration::from_millis(50)).await;
        // Server application data goes to the current peer.
        server.app.write_all(b"out").await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let sent = sent.lock().unwrap();
        assert!(sent.iter().all(|(_, to)| *to != d), "answered a forgery");
        // PONGs answer each authenticated PING at its source...
        assert!(sent.iter().any(|(_, to)| *to == c));
        // ...but data (larger than a PONG) only goes to b.
        let data_targets: Vec<_> = sent
            .iter()
            .filter(|(dg, _)| dg.len() > crate::seal::OVERHEAD + 9)
            .map(|(_, to)| *to)
            .collect();
        assert!(!data_targets.is_empty());
        assert!(data_targets.iter().all(|to| *to == b), "{data_targets:?}");
        assert_eq!(server.stats.dropped.load(Ordering::Relaxed), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn server_punches_candidates_until_first_datagram() {
        let p = pair();
        let mut client = p.client;
        established(&mut client).await;
        let punches_to_client = p
            .server_sent
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, to)| *to == CA.parse::<SocketAddr>().unwrap())
            .count();
        assert!(punches_to_client >= 1);
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_flushes_then_closes() {
        let (c_tx, c_rx) = mpsc::channel(4096);
        let (s_tx, s_rx) = mpsc::channel(4096);
        let cut = Arc::new(AtomicBool::new(false));
        let (stop_tx, stop_rx) = watch::channel(false);
        let mut server = spawn_driver(
            cfg(Role::Server, vec![CA.parse().unwrap()]),
            s_rx,
            Arc::new(Link {
                deliver: c_tx,
                from: SA.parse().unwrap(),
                cut: cut.clone(),
                sent: Default::default(),
            }),
            Some(stop_rx),
        );
        let mut client = spawn_driver(
            cfg(Role::Client, vec![SA.parse().unwrap()]),
            c_rx,
            Arc::new(Link {
                deliver: s_tx,
                from: CA.parse().unwrap(),
                cut,
                sent: Default::default(),
            }),
            None,
        );
        established(&mut client).await;
        server.app.write_all(b"bye").await.unwrap();
        stop_tx.send(true).unwrap();
        let mut buf = [0u8; 3];
        client.app.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"bye");
        assert_eq!(server.done.await.unwrap(), CloseReason::Shutdown);
        assert_eq!(client.done.await.unwrap(), CloseReason::PeerClosed);
    }

    /// Server -> client datagrams can be held back and then released as one
    /// burst, so the client sees stream data and the CLOSE in one batch.
    struct HoldLink {
        deliver: mpsc::Sender<Inbound>,
        from: SocketAddr,
        hold: Arc<AtomicBool>,
        held: SentLog,
    }

    impl DatagramSink for HoldLink {
        fn send_to(&self, d: &[u8], _to: SocketAddr) {
            if self.hold.load(Ordering::Acquire) {
                self.held.lock().unwrap().push((d.to_vec(), self.from));
            } else {
                let _ = self.deliver.try_send((d.to_vec(), self.from));
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn data_arriving_with_the_close_still_reaches_the_app() {
        let (c_tx, c_rx) = mpsc::channel(4096);
        let (s_tx, s_rx) = mpsc::channel(4096);
        let hold = Arc::new(AtomicBool::new(false));
        let held: SentLog = Default::default();
        let (stop_tx, stop_rx) = watch::channel(false);
        let mut server = spawn_driver(
            cfg(Role::Server, vec![CA.parse().unwrap()]),
            s_rx,
            Arc::new(HoldLink {
                deliver: c_tx.clone(),
                from: SA.parse().unwrap(),
                hold: hold.clone(),
                held: held.clone(),
            }),
            Some(stop_rx),
        );
        let mut client = spawn_driver(
            cfg(Role::Client, vec![SA.parse().unwrap()]),
            c_rx,
            Arc::new(Link {
                deliver: s_tx,
                from: CA.parse().unwrap(),
                cut: Arc::new(AtomicBool::new(false)),
                sent: Default::default(),
            }),
            None,
        );
        established(&mut client).await;
        hold.store(true, Ordering::Release);
        server.app.write_all(b"bye").await.unwrap();
        stop_tx.send(true).unwrap();
        // Unacknowledged: the server flushes until its deadline, then CLOSEs.
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), &mut server.done)
                .await
                .unwrap()
                .unwrap(),
            CloseReason::Shutdown
        );
        let burst: Vec<_> = held.lock().unwrap().drain(..).collect();
        assert!(
            burst.len() >= 4,
            "data + 3 CLOSE datagrams: {}",
            burst.len()
        );
        for d in burst {
            c_tx.try_send(d).unwrap();
        }
        let mut buf = [0u8; 3];
        tokio::time::timeout(Duration::from_secs(5), client.app.read_exact(&mut buf))
            .await
            .expect("data delivered before EOF")
            .expect("not EOF");
        assert_eq!(&buf, b"bye");
        assert_eq!(client.done.await.unwrap(), CloseReason::PeerClosed);
        let mut rest = [0u8; 1];
        assert_eq!(client.app.read(&mut rest).await.unwrap(), 0);
    }
}
