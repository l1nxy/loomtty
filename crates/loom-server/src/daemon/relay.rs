//! The connection pool behind `RelayOpen`.
//!
//! `loomtty run` / `runs` / `peer` exit after one command, so they cannot
//! keep an ssh connection open themselves. Instead they ask this (local)
//! server for one: `RelayOpen { host, port, ssh_port }` borrows a pooled
//! `ssh -W` tunnel that has already said hello to the remote server as a
//! `__control__` client, or opens a new one. After `RelayReady` every frame
//! is passed through unchanged in both directions, so the command line,
//! this server and the remote server may all be different versions.
//!
//! - A connection is lent to one client at a time.
//! - `RelayClose` gives it back. A client that goes away without it may
//!   have left a request behind (a run's waiter on the remote), so its
//!   connection is closed instead.
//! - An idle connection is pinged before it is lent again; no `Pong`
//!   within [`PING_LIMIT`] and it is closed with the host's other idle
//!   ones (they most likely died together), and a new one is opened.
//! - An idle connection closes after [`IDLE_CLOSE`] (a one-shot timer per
//!   connection; nothing wakes up while the pool is idle). Frames it
//!   receives while idle are dropped; a remote that hangs up removes it.
//! - At most [`MAX_PER_HOST`] connections per host (lent, idle and being
//!   opened); beyond that `RelayOpen` gets an `Error` and the client
//!   connects directly.
//!
//! The pool has its own lock, never held across an await: opening a
//! connection takes seconds and must not stall the server.

use super::client::FlowCounters;
use bytes::Bytes;
use loom_protocol::codec;
use loom_protocol::message::{ClientMessage, ServerMessage};
use loom_ssh::SshTunnel;
use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// Connections per host: lent, idle and being opened.
pub(crate) const MAX_PER_HOST: usize = 8;
/// An idle connection is closed after this long.
pub(crate) const IDLE_CLOSE: Duration = Duration::from_secs(10 * 60);
/// How long an idle connection has to answer the `Ping` before it is lent.
pub(crate) const PING_LIMIT: Duration = Duration::from_secs(3);
/// Opening a new connection: ssh gives up connecting after 10 s
/// (`ConnectTimeout`), then the remote server's hello follows.
const OPEN_LIMIT: Duration = Duration::from_secs(20);
/// Frames from the remote waiting for the borrower.
const FROM_REMOTE_FRAMES: usize = 64;

type BoxRead = Box<dyn AsyncRead + Unpin + Send>;
type BoxWrite = Box<dyn AsyncWrite + Unpin + Send>;

/// Which remote server a connection goes to. Connections are pooled per
/// target.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct RelayTarget {
    /// The ssh destination (`[user@]host`).
    pub host: String,
    /// The remote server's `[remote] port`.
    pub port: u16,
    pub ssh_port: u16,
}

/// A new transport to a remote server, before the hello.
pub(crate) struct Opened {
    pub reader: BoxRead,
    pub writer: BoxWrite,
    /// The ssh process behind it (killed when the connection is dropped);
    /// `None` in tests.
    pub tunnel: Option<SshTunnel>,
}

/// Opens a transport to a target: ssh in the server, in-memory pipes in
/// tests.
pub(crate) type Opener = Arc<
    dyn Fn(RelayTarget) -> Pin<Box<dyn Future<Output = io::Result<Opened>> + Send>> + Send + Sync,
>;

/// `ssh -W 127.0.0.1:<port>` with the options of a control connection.
pub(crate) fn ssh_opener() -> Opener {
    Arc::new(|t: RelayTarget| {
        Box::pin(async move {
            let mut tunnel =
                SshTunnel::spawn(&t.host, t.port, t.ssh_port, loom_ssh::SSH_OPTS).await?;
            let (stdin, stdout) = tunnel.take_stdio();
            Ok(Opened {
                reader: Box::new(stdout),
                writer: Box::new(stdin),
                tunnel: Some(tunnel),
            })
        })
    })
}

/// The pool. Cheap to clone.
#[derive(Clone)]
pub(crate) struct Pool(Arc<Shared>);

struct Shared {
    open: Opener,
    hosts: Mutex<HashMap<RelayTarget, Host>>,
    next_id: AtomicU64,
}

#[derive(Default)]
struct Host {
    /// Lent, idle and being opened.
    total: usize,
    /// Most recently returned last.
    idle: Vec<Idle>,
}

struct Idle {
    conn: Conn,
    /// Closes the connection after [`IDLE_CLOSE`].
    timer: JoinHandle<()>,
}

/// One of a host's [`MAX_PER_HOST`] places, released when dropped.
struct Slot {
    pool: Weak<Shared>,
    target: RelayTarget,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let Some(shared) = self.pool.upgrade() else {
            return;
        };
        let mut hosts = shared.hosts.lock().unwrap();
        if let Some(host) = hosts.get_mut(&self.target) {
            host.total = host.total.saturating_sub(1);
            if host.total == 0 {
                hosts.remove(&self.target);
            }
        }
    }
}

/// Where the reader task puts the remote's frames: the borrower's channel,
/// or nowhere while the connection is idle.
#[derive(Default)]
struct Link {
    sink: Mutex<Option<mpsc::Sender<Bytes>>>,
}

impl Link {
    fn set(&self, sink: Option<mpsc::Sender<Bytes>>) {
        *self.sink.lock().unwrap() = sink;
    }
}

/// A connection to a remote server that has said hello as a `__control__`
/// client. Dropping it closes it (and kills its ssh).
///
/// Never drop one while holding the pool lock: its slot takes the lock.
pub(crate) struct Conn {
    id: u64,
    /// The remote server's packed version, from its hello.
    version: u32,
    writer: BoxWrite,
    link: Arc<Link>,
    /// Reads the remote's frames for the connection's whole life, so a
    /// read is never cut off halfway through a frame.
    reader: JoinHandle<()>,
    _tunnel: Option<SshTunnel>,
    slot: Slot,
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

/// A connection lent out, with the channel its remote's frames arrive on.
pub(crate) struct Lent {
    conn: Conn,
    from_remote: mpsc::Receiver<Bytes>,
}

impl Pool {
    pub(crate) fn new(open: Opener) -> Pool {
        Pool(Arc::new(Shared {
            open,
            hosts: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
        }))
    }

    /// Lend a connection to `target`: an idle one that answers a ping, or
    /// a new one.
    pub(crate) async fn lend(&self, target: &RelayTarget) -> Result<Lent, String> {
        if let Some(idle) = self.take_idle(target) {
            idle.timer.abort();
            if let Some(lent) = ping(idle.conn).await {
                return Ok(lent);
            }
            // The others most likely died with it (sleep, a network
            // change): close them without a ping each.
            let dead = self.take_all_idle(target);
            log::info!(
                "relay: a pooled connection to {} did not answer; closing it and {} more idle",
                target.host,
                dead.len()
            );
            for idle in dead {
                idle.timer.abort();
            }
        }
        let slot = self.reserve(target)?;
        match tokio::time::timeout(OPEN_LIMIT, self.open(slot)).await {
            Ok(Ok(lent)) => {
                log::info!("relay: opened a connection to {}", target.host);
                Ok(lent)
            }
            Ok(Err(e)) => Err(format!("relay: cannot connect to {}: {e}", target.host)),
            Err(_) => Err(format!(
                "relay: no answer from {} within {} s",
                target.host,
                OPEN_LIMIT.as_secs()
            )),
        }
    }

    /// Put a connection whose borrower is done back in the pool.
    pub(crate) fn give_back(&self, lent: Lent) {
        let Lent { conn, from_remote } = lent;
        conn.link.set(None);
        drop(from_remote);
        if conn.reader.is_finished() {
            // The remote hung up.
            return;
        }
        let target = conn.slot.target.clone();
        let id = conn.id;
        let pool = Arc::downgrade(&self.0);
        let timer_target = target.clone();
        let close_at = tokio::time::Instant::now() + IDLE_CLOSE;
        let timer = tokio::spawn(async move {
            tokio::time::sleep_until(close_at).await;
            if let Some(shared) = pool.upgrade() {
                Pool(shared).close_idle(&timer_target, id);
            }
        });
        let mut hosts = self.0.hosts.lock().unwrap();
        hosts
            .entry(target)
            .or_default()
            .idle
            .push(Idle { conn, timer });
    }

    fn take_idle(&self, target: &RelayTarget) -> Option<Idle> {
        self.0.hosts.lock().unwrap().get_mut(target)?.idle.pop()
    }

    /// Every idle connection to `target`; drop them outside the lock.
    fn take_all_idle(&self, target: &RelayTarget) -> Vec<Idle> {
        let mut hosts = self.0.hosts.lock().unwrap();
        hosts
            .get_mut(target)
            .map(|host| std::mem::take(&mut host.idle))
            .unwrap_or_default()
    }

    /// Close the idle connection `id`, if it is still idle.
    fn close_idle(&self, target: &RelayTarget, id: u64) {
        let gone = {
            let mut hosts = self.0.hosts.lock().unwrap();
            hosts.get_mut(target).and_then(|host| {
                let i = host.idle.iter().position(|idle| idle.conn.id == id)?;
                Some(host.idle.remove(i))
            })
        };
        // Dropped outside the lock: the slot takes it.
        if let Some(idle) = gone {
            idle.timer.abort();
        }
    }

    /// Take one of the host's places, or refuse when all are taken.
    fn reserve(&self, target: &RelayTarget) -> Result<Slot, String> {
        let mut hosts = self.0.hosts.lock().unwrap();
        let host = hosts.entry(target.clone()).or_default();
        if host.total >= MAX_PER_HOST {
            return Err(format!(
                "relay: all {MAX_PER_HOST} pooled connections to {} are in use",
                target.host
            ));
        }
        host.total += 1;
        Ok(Slot {
            pool: Arc::downgrade(&self.0),
            target: target.clone(),
        })
    }

    /// Open a new connection in `slot` and say hello.
    async fn open(&self, slot: Slot) -> io::Result<Lent> {
        let Opened {
            mut reader,
            mut writer,
            tunnel,
        } = (self.0.open)(slot.target.clone()).await?;
        let hello = hello(&mut reader, &mut writer);
        let version = match &tunnel {
            Some(tunnel) => tokio::select! {
                version = hello => version?,
                () = tunnel.gave_up() => {
                    let stderr = tunnel.stderr_so_far();
                    let line = stderr.lines().rev().map(str::trim).find(|l| !l.is_empty());
                    return Err(io::Error::other(format!("ssh: {}", line.unwrap_or("failed"))));
                }
            },
            None => hello.await?,
        };
        let id = self.0.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, from_remote) = mpsc::channel(FROM_REMOTE_FRAMES);
        let link = Arc::new(Link::default());
        link.set(Some(tx));
        let reader = tokio::spawn(read_remote(
            reader,
            link.clone(),
            Arc::downgrade(&self.0),
            slot.target.clone(),
            id,
        ));
        Ok(Lent {
            conn: Conn {
                id,
                version,
                writer,
                link,
                reader,
                _tunnel: tunnel,
                slot,
            },
            from_remote,
        })
    }

    #[cfg(test)]
    fn counts(&self, target: &RelayTarget) -> (usize, usize) {
        let hosts = self.0.hosts.lock().unwrap();
        hosts
            .get(target)
            .map_or((0, 0), |host| (host.total, host.idle.len()))
    }
}

/// Say hello to the remote server as a `__control__` client (no session,
/// no effect on its idle shutdown) and return its packed version.
async fn hello(reader: &mut BoxRead, writer: &mut BoxWrite) -> io::Result<u32> {
    let hello = codec::ClientHello {
        session_name: "__control__".to_string(),
        width: 1024,
        height: 768,
        cell_width: 8.0,
        cell_height: 16.0,
    };
    codec::write_client_hello(writer, &hello).await?;
    let (_compat, version) = codec::read_server_hello_version(reader).await?;
    Ok(version)
}

/// Ping an idle connection; lend it if the `Pong` comes in time. Frames
/// before the `Pong` were sent while it was idle and are dropped.
async fn ping(mut conn: Conn) -> Option<Lent> {
    if conn.reader.is_finished() {
        // The remote hung up just now.
        return None;
    }
    let (tx, mut from_remote) = mpsc::channel(FROM_REMOTE_FRAMES);
    conn.link.set(Some(tx));
    let ping = ClientMessage::Ping {
        seq: conn.id,
        client_time_us: 0,
    };
    let answered = tokio::time::timeout(PING_LIMIT, async {
        codec::encode_client_msg(&mut conn.writer, &ping).await?;
        conn.writer.flush().await?;
        while let Some(frame) = from_remote.recv().await {
            if is_message(&frame, codec::TAG_SERVER_MSG, "Pong") {
                return Ok(true);
            }
        }
        io::Result::Ok(false)
    })
    .await;
    match answered {
        Ok(Ok(true)) => Some(Lent { conn, from_remote }),
        _ => None,
    }
}

/// Whether a raw frame is the message `name` (with frame tag `tag`).
fn is_message(frame: &[u8], tag: u8, name: &str) -> bool {
    frame.first() == Some(&tag) && codec::variant_name(&frame[5..]) == Some(name)
}

/// The life of a connection's reading side: each frame from the remote
/// goes to the borrower, or is dropped while idle. When the remote hangs
/// up the borrower's channel closes and an idle connection leaves the
/// pool.
async fn read_remote(
    mut reader: BoxRead,
    link: Arc<Link>,
    pool: Weak<Shared>,
    target: RelayTarget,
    id: u64,
) {
    while let Ok(frame) = codec::read_raw_frame(&mut reader).await {
        let sink = link.sink.lock().unwrap().clone();
        if let Some(sink) = sink {
            // A borrower that left just now drops it.
            let _ = sink.send(Bytes::from(frame)).await;
        }
    }
    link.set(None);
    if let Some(shared) = pool.upgrade() {
        Pool(shared).close_idle(&target, id);
    }
}

/// The frames that go back to the local client: its connection's send
/// channel, counted like every other frame on it.
pub(crate) struct ClientSink {
    pub tx: mpsc::Sender<Bytes>,
    pub flow: FlowCounters,
}

impl ClientSink {
    async fn send(&self, frame: Bytes) -> bool {
        // Reserve first: counted only once it is surely queued.
        let Ok(permit) = self.tx.reserve().await else {
            return false;
        };
        self.flow.queued.fetch_add(frame.len(), Ordering::SeqCst);
        permit.send(frame);
        true
    }

    async fn send_msg(&self, msg: &ServerMessage) -> bool {
        match codec::frame_server_msg(msg) {
            Some(frame) => self.send(Bytes::from(frame)).await,
            None => false,
        }
    }
}

/// Serve a `RelayOpen` from a local client: borrow a connection, answer
/// `RelayReady` (or `Error`), then pass frames through until the client
/// sends `RelayClose`, goes away, or the remote does. `client` is the rest
/// of the client's connection, right after the `RelayOpen` frame.
pub(crate) async fn serve<R: AsyncRead + Unpin>(
    pool: &Pool,
    target: RelayTarget,
    client: &mut R,
    sink: ClientSink,
) {
    if let Err(e) = loom_ssh::validate::validate_fields(&target.host, target.port, target.ssh_port)
    {
        let message = format!("relay: invalid host {:?}: {e}", target.host);
        sink.send_msg(&ServerMessage::Error { message }).await;
        return;
    }
    let mut lent = match pool.lend(&target).await {
        Ok(lent) => lent,
        Err(message) => {
            log::info!("{message}");
            sink.send_msg(&ServerMessage::Error { message }).await;
            return;
        }
    };
    let ready = ServerMessage::RelayReady {
        version: lent.conn.version,
    };
    if !sink.send_msg(&ready).await {
        return;
    }
    let Lent { conn, from_remote } = &mut lent;
    let upstream = async {
        loop {
            let Ok(frame) = codec::read_raw_frame(client).await else {
                return false;
            };
            if is_message(&frame, codec::TAG_CLIENT_MSG, "RelayClose") {
                return true;
            }
            if conn.writer.write_all(&frame).await.is_err() || conn.writer.flush().await.is_err() {
                return false;
            }
        }
    };
    let downstream = async {
        while let Some(frame) = from_remote.recv().await {
            if !sink.send(frame).await {
                return;
            }
        }
    };
    // `upstream` may be cut off halfway through a frame only when the
    // relay ends anyway; `downstream` stops between frames.
    let closed = tokio::select! {
        closed = upstream => closed,
        () = downstream => false,
    };
    if closed {
        pool.give_back(lent);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use tokio::io::AsyncReadExt;

    const VERSION: u32 = codec::pack_version(0, 4, 0);

    /// What the fake remote servers saw and how they behave.
    #[derive(Default)]
    struct Remotes {
        opened: AtomicUsize,
        /// Connections whose client side has closed.
        closed: AtomicUsize,
        pings: AtomicUsize,
        /// Stop answering pings.
        silent: AtomicBool,
        /// Refuse new connections.
        refuse: AtomicBool,
        /// Makes every open remote hang up.
        hang_up: tokio::sync::Notify,
    }

    fn target() -> RelayTarget {
        RelayTarget {
            host: "me@build.example".into(),
            port: 7890,
            ssh_port: 22,
        }
    }

    /// An opener whose remotes answer `Ping` with `Pong` (unless silent)
    /// and echo every other frame back unchanged.
    fn fake(remotes: &Arc<Remotes>) -> Opener {
        let remotes = remotes.clone();
        Arc::new(move |_t| {
            let remotes = remotes.clone();
            Box::pin(async move {
                if remotes.refuse.load(Ordering::SeqCst) {
                    return Err(io::Error::other("connection refused"));
                }
                remotes.opened.fetch_add(1, Ordering::SeqCst);
                let (near, far) = tokio::io::duplex(1 << 16);
                tokio::spawn(fake_remote(far, remotes));
                let (r, w) = tokio::io::split(near);
                Ok(Opened {
                    reader: Box::new(r),
                    writer: Box::new(w),
                    tunnel: None,
                })
            })
        })
    }

    async fn fake_remote(stream: tokio::io::DuplexStream, remotes: Arc<Remotes>) {
        let (mut r, mut w) = tokio::io::split(stream);
        let (_, hello) = codec::read_client_hello(&mut r).await.unwrap();
        assert_eq!(hello.session_name, "__control__");
        let mut server_hello = Vec::from(*b"LOOM");
        server_hello.extend_from_slice(&VERSION.to_le_bytes());
        w.write_all(&server_hello).await.unwrap();
        loop {
            let frame = tokio::select! {
                frame = codec::read_raw_frame(&mut r) => frame,
                () = remotes.hang_up.notified() => break,
            };
            let Ok(frame) = frame else {
                break;
            };
            if is_message(&frame, codec::TAG_CLIENT_MSG, "Ping") {
                remotes.pings.fetch_add(1, Ordering::SeqCst);
                if remotes.silent.load(Ordering::SeqCst) {
                    continue;
                }
                let pong = ServerMessage::Pong {
                    seq: 0,
                    client_time_us: 0,
                };
                codec::encode_server_msg(&mut w, &pong).await.unwrap();
            } else if w.write_all(&frame).await.is_err() {
                break;
            }
        }
        remotes.closed.fetch_add(1, Ordering::SeqCst);
    }

    /// Wait (up to a second) for `done`.
    async fn eventually(done: impl Fn() -> bool) {
        for _ in 0..200 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("still not done after a second");
    }

    /// Let spawned tasks run.
    async fn settle() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    async fn frame(msg: &ClientMessage) -> Vec<u8> {
        let mut frame = Vec::new();
        codec::encode_client_msg(&mut frame, msg).await.unwrap();
        frame
    }

    /// A local client of [`serve`]: returns its write side, the frames
    /// sent back to it, the flow counters and the serving task.
    fn client(
        pool: &Pool,
    ) -> (
        tokio::io::WriteHalf<tokio::io::DuplexStream>,
        mpsc::Receiver<Bytes>,
        FlowCounters,
        JoinHandle<()>,
    ) {
        let (near, far) = tokio::io::duplex(1 << 16);
        let (mut far_r, _far_w) = tokio::io::split(far);
        let (_near_r, near_w) = tokio::io::split(near);
        let (tx, rx) = mpsc::channel(256);
        let flow = FlowCounters::default();
        let sink = ClientSink {
            tx,
            flow: flow.clone(),
        };
        let pool = pool.clone();
        let task = tokio::spawn(async move {
            serve(&pool, target(), &mut far_r, sink).await;
        });
        (near_w, rx, flow, task)
    }

    async fn next_message(rx: &mut mpsc::Receiver<Bytes>) -> ServerMessage {
        let frame = rx.recv().await.expect("a frame");
        match codec::read_frame(&mut &frame[..]).await.unwrap() {
            codec::Frame::ServerMsg(m) => m,
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn frames_pass_through_unchanged_and_relay_close_returns_the_connection() {
        let remotes = Arc::new(Remotes::default());
        let pool = Pool::new(fake(&remotes));
        let (mut w, mut rx, flow, task) = client(&pool);
        let ready = next_message(&mut rx).await;
        assert!(matches!(ready, ServerMessage::RelayReady { version } if version == VERSION));

        // A request, a data frame with bytes that are not UTF-8, and a
        // message no version knows: all arrive as they were sent.
        let mut sent = frame(&ClientMessage::RunStop { id: "x".into() }).await;
        sent.extend(codec::TAG_CELL_DELTA.to_le_bytes());
        sent.extend(4u32.to_le_bytes());
        sent.extend([0xff, 0x00, 0xfe, 0x80]);
        let future =
            rmp_serde::to_vec(&std::collections::BTreeMap::from([("Future", 1u8)])).unwrap();
        sent.push(codec::TAG_CLIENT_MSG);
        sent.extend((future.len() as u32).to_le_bytes());
        sent.extend(&future);
        w.write_all(&sent).await.unwrap();
        let mut echoed = Vec::new();
        while echoed.len() < sent.len() {
            echoed.extend_from_slice(&rx.recv().await.unwrap());
        }
        assert_eq!(echoed, sent);

        w.write_all(&frame(&ClientMessage::RelayClose).await)
            .await
            .unwrap();
        task.await.unwrap();
        assert_eq!(pool.counts(&target()), (1, 1));
        // Everything sent to the client was counted.
        let ready_len = codec::frame_server_msg(&ready).unwrap().len();
        assert_eq!(flow.queued.load(Ordering::SeqCst), ready_len + sent.len());

        // The next client gets the same connection, after a ping.
        let (_w, mut rx, _flow, _task) = client(&pool);
        assert!(matches!(
            next_message(&mut rx).await,
            ServerMessage::RelayReady { .. }
        ));
        assert_eq!(remotes.opened.load(Ordering::SeqCst), 1);
        assert_eq!(remotes.pings.load(Ordering::SeqCst), 1);
        assert_eq!(pool.counts(&target()), (1, 0));
    }

    #[tokio::test]
    async fn a_client_that_leaves_without_relay_close_closes_its_connection() {
        let remotes = Arc::new(Remotes::default());
        let pool = Pool::new(fake(&remotes));
        let (w, mut rx, _flow, task) = client(&pool);
        next_message(&mut rx).await;
        drop(w);
        task.await.unwrap();
        assert_eq!(pool.counts(&target()), (0, 0));
        eventually(|| remotes.closed.load(Ordering::SeqCst) == 1).await;
    }

    #[tokio::test]
    async fn a_remote_that_hangs_up_ends_the_relay_and_leaves_the_pool() {
        let remotes = Arc::new(Remotes::default());
        let pool = Pool::new(fake(&remotes));
        // While lent: the relay ends and the client's channel closes.
        let (_w, mut rx, _flow, task) = client(&pool);
        next_message(&mut rx).await;
        remotes.hang_up.notify_waiters();
        task.await.unwrap();
        settle().await;
        assert_eq!(pool.counts(&target()), (0, 0));

        // While idle: it leaves the pool.
        let lent = pool.lend(&target()).await.unwrap();
        pool.give_back(lent);
        assert_eq!(pool.counts(&target()), (1, 1));
        settle().await;
        remotes.hang_up.notify_waiters();
        eventually(|| pool.counts(&target()) == (0, 0)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_connection_that_does_not_answer_the_ping_is_replaced() {
        let remotes = Arc::new(Remotes::default());
        let pool = Pool::new(fake(&remotes));
        let lent = pool.lend(&target()).await.unwrap();
        pool.give_back(lent);
        remotes.silent.store(true, Ordering::SeqCst);
        let lent = pool.lend(&target()).await.unwrap();
        assert_eq!(remotes.pings.load(Ordering::SeqCst), 1);
        assert_eq!(remotes.opened.load(Ordering::SeqCst), 2);
        assert_eq!(pool.counts(&target()), (1, 0));
        eventually(|| remotes.closed.load(Ordering::SeqCst) == 1).await;
        drop(lent);
    }

    #[tokio::test(start_paused = true)]
    async fn one_dead_idle_connection_closes_the_others_without_a_ping() {
        let remotes = Arc::new(Remotes::default());
        let pool = Pool::new(fake(&remotes));
        let lent: Vec<_> = vec![
            pool.lend(&target()).await.unwrap(),
            pool.lend(&target()).await.unwrap(),
            pool.lend(&target()).await.unwrap(),
        ];
        for l in lent {
            pool.give_back(l);
        }
        assert_eq!(pool.counts(&target()), (3, 3));
        remotes.silent.store(true, Ordering::SeqCst);
        let started = tokio::time::Instant::now();
        let lent = pool.lend(&target()).await.unwrap();
        let waited = started.elapsed();
        assert!(
            waited >= PING_LIMIT && waited < PING_LIMIT * 2,
            "{waited:?}"
        );
        assert_eq!(remotes.pings.load(Ordering::SeqCst), 1);
        assert_eq!(remotes.opened.load(Ordering::SeqCst), 4);
        assert_eq!(pool.counts(&target()), (1, 0));
        eventually(|| remotes.closed.load(Ordering::SeqCst) == 3).await;
        drop(lent);
    }

    #[tokio::test(start_paused = true)]
    async fn an_idle_connection_closes_after_ten_minutes() {
        let remotes = Arc::new(Remotes::default());
        let pool = Pool::new(fake(&remotes));
        let lent = pool.lend(&target()).await.unwrap();
        pool.give_back(lent);
        tokio::time::advance(IDLE_CLOSE - Duration::from_secs(1)).await;
        settle().await;
        assert_eq!(pool.counts(&target()), (1, 1));
        tokio::time::advance(Duration::from_secs(2)).await;
        settle().await;
        assert_eq!(pool.counts(&target()), (0, 0));
        eventually(|| remotes.closed.load(Ordering::SeqCst) == 1).await;
    }

    #[tokio::test(start_paused = true)]
    async fn lending_again_restarts_the_idle_timer() {
        let remotes = Arc::new(Remotes::default());
        let pool = Pool::new(fake(&remotes));
        let lent = pool.lend(&target()).await.unwrap();
        pool.give_back(lent);
        tokio::time::advance(IDLE_CLOSE - Duration::from_secs(60)).await;
        let lent = pool.lend(&target()).await.unwrap();
        pool.give_back(lent);
        // The first timer would fire now; it was cancelled.
        tokio::time::advance(Duration::from_secs(120)).await;
        settle().await;
        assert_eq!(pool.counts(&target()), (1, 1));
        assert_eq!(remotes.opened.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn at_most_eight_connections_per_host() {
        let remotes = Arc::new(Remotes::default());
        let pool = Pool::new(fake(&remotes));
        let mut lent = Vec::new();
        for _ in 0..MAX_PER_HOST {
            lent.push(pool.lend(&target()).await.unwrap());
        }
        let err = pool.lend(&target()).await.err().unwrap();
        assert!(err.contains("all 8 pooled connections"), "{err}");
        // The refused client is answered with an Error.
        let (_w, mut rx, _flow, task) = client(&pool);
        assert!(matches!(
            next_message(&mut rx).await,
            ServerMessage::Error { message } if message.contains("in use")
        ));
        task.await.unwrap();
        // Another host is not limited by this one.
        let other = RelayTarget {
            host: "other".into(),
            ..target()
        };
        drop(pool.lend(&other).await.unwrap());
        drop(lent.pop());
        settle().await;
        assert!(pool.lend(&target()).await.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_open_is_an_error_and_frees_its_place() {
        let remotes = Arc::new(Remotes::default());
        remotes.refuse.store(true, Ordering::SeqCst);
        let pool = Pool::new(fake(&remotes));
        let err = pool.lend(&target()).await.err().unwrap();
        assert!(err.contains("connection refused"), "{err}");
        assert_eq!(pool.counts(&target()), (0, 0));

        // A remote that never says hello.
        let silent: Opener = Arc::new(|_t| {
            Box::pin(async {
                let (near, far) = tokio::io::duplex(64);
                tokio::spawn(async move {
                    let (mut r, _w) = tokio::io::split(far);
                    let mut sink = Vec::new();
                    let _ = r.read_to_end(&mut sink).await;
                });
                let (r, w) = tokio::io::split(near);
                Ok(Opened {
                    reader: Box::new(r),
                    writer: Box::new(w),
                    tunnel: None,
                })
            })
        });
        let pool = Pool::new(silent);
        let err = pool.lend(&target()).await.err().unwrap();
        assert!(err.contains("no answer"), "{err}");
        assert_eq!(pool.counts(&target()), (0, 0));
    }

    #[tokio::test]
    async fn an_invalid_host_is_refused_before_any_connection() {
        let remotes = Arc::new(Remotes::default());
        let pool = Pool::new(fake(&remotes));
        let (tx, mut rx) = mpsc::channel(4);
        let sink = ClientSink {
            tx,
            flow: FlowCounters::default(),
        };
        let bad = RelayTarget {
            host: "-oProxyCommand=x".into(),
            ..target()
        };
        serve(&pool, bad, &mut tokio::io::empty(), sink).await;
        assert!(matches!(
            next_message(&mut rx).await,
            ServerMessage::Error { message } if message.contains("invalid host")
        ));
        assert_eq!(remotes.opened.load(Ordering::SeqCst), 0);
    }

    /// A `__control__` client of `handle_local_client` (with `pool`) or of
    /// `handle_client` (without), past the hello.
    async fn control_client(
        pool: Option<&Pool>,
    ) -> (
        tokio::io::ReadHalf<tokio::io::DuplexStream>,
        tokio::io::WriteHalf<tokio::io::DuplexStream>,
        JoinHandle<()>,
    ) {
        use super::super::connection::{handle_client, handle_local_client};
        use super::super::server::Server;
        use tokio::sync::Notify;
        let state = Arc::new(tokio::sync::Mutex::new(Server::new(
            "",
            8.0,
            loom_term::pane::TerminalColors::default(),
        )));
        let (near, far) = tokio::io::duplex(1 << 16);
        let (sr, sw) = tokio::io::split(far);
        let (shutdown, notify) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let handle = match pool {
            Some(pool) => tokio::spawn(handle_local_client(
                sr,
                sw,
                state,
                shutdown,
                notify,
                pool.clone(),
            )),
            None => tokio::spawn(handle_client(sr, sw, state, shutdown, notify)),
        };
        let (mut cr, mut cw) = tokio::io::split(near);
        let hello = codec::ClientHello {
            session_name: "__control__".to_string(),
            width: 1024,
            height: 768,
            cell_width: 8.0,
            cell_height: 16.0,
        };
        codec::write_client_hello(&mut cw, &hello).await.unwrap();
        codec::read_server_hello(&mut cr).await.unwrap();
        (cr, cw, handle)
    }

    async fn read_message<R: AsyncRead + Unpin>(r: &mut R) -> ServerMessage {
        match codec::read_frame(r).await.unwrap() {
            codec::Frame::ServerMsg(m) => m,
            other => panic!("unexpected {other:?}"),
        }
    }

    fn relay_open() -> ClientMessage {
        let t = target();
        ClientMessage::RelayOpen {
            host: t.host,
            port: t.port,
            ssh_port: t.ssh_port,
        }
    }

    #[tokio::test]
    async fn a_local_control_client_relays_through_the_pool() {
        let remotes = Arc::new(Remotes::default());
        let pool = Pool::new(fake(&remotes));
        let (mut cr, mut cw, handle) = control_client(Some(&pool)).await;
        cw.write_all(&frame(&relay_open()).await).await.unwrap();
        assert!(matches!(
            read_message(&mut cr).await,
            ServerMessage::RelayReady { version } if version == VERSION
        ));
        let request = frame(&ClientMessage::RunStop { id: "x".into() }).await;
        cw.write_all(&request).await.unwrap();
        assert_eq!(codec::read_raw_frame(&mut cr).await.unwrap(), request);
        cw.write_all(&frame(&ClientMessage::RelayClose).await)
            .await
            .unwrap();
        // The local connection ends with the relay.
        let mut rest = Vec::new();
        cr.read_to_end(&mut rest).await.unwrap();
        assert!(rest.is_empty());
        handle.await.unwrap();
        assert_eq!(pool.counts(&target()), (1, 1));
    }

    #[tokio::test]
    async fn other_connections_cannot_borrow() {
        let (mut cr, mut cw, _handle) = control_client(None).await;
        cw.write_all(&frame(&relay_open()).await).await.unwrap();
        assert!(matches!(
            read_message(&mut cr).await,
            ServerMessage::Error { message } if message.contains("only control clients")
        ));
    }
}
