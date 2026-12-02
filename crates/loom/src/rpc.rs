//! The control connection `loomtty peer` and `loomtty run` / `runs` use:
//! a `__control__` client of the local server (Unix socket / Windows named
//! pipe) or of a saved remote host through `ssh -W 127.0.0.1:<port>`.
//!
//! Deliberately separate from `control.rs`: these commands need the
//! server's numeric version (to refuse servers too old for the feature),
//! retry a busy Windows pipe, and must tell "the connection dropped before
//! the reply" apart from a server error.
//!
//! A [`Protocol`] names the minimum server version and the replies that
//! belong to the feature. [`request`] is one request and one reply; a
//! [`Conversation`] keeps the connection open for several requests and
//! replies (`RunStart` -> `RunStarted` -> `RunFinished` -> `RunLogRead` ->
//! `RunLogChunk` ...).
//!
//! A remote host is reached through the local server's connection pool
//! when it can (`RelayOpen`, see [`Conversation::connect`]), else with a
//! new ssh connection.

use crate::connection::classify_ssh_stderr;
use loom_protocol::codec;
use loom_protocol::message::{ClientMessage, ServerMessage};
use loom_ssh::SshTunnel;
use std::future::Future;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// How long to keep retrying a busy local pipe (Windows) before giving up.
#[cfg(windows)]
const PIPE_BUSY_RETRY: Duration = Duration::from_secs(1);

/// How long the local server gets to lend a pooled connection (from
/// `RelayOpen` to `RelayReady`) before the command connects directly. A
/// new one takes an ssh connect (at most 10 s, see `loom_ssh::SSH_OPTS`)
/// and the remote's hello; the server gives up on those after 20 s.
const RELAY_OPEN_LIMIT: Duration = Duration::from_secs(25);

/// How long connecting to the local server and its hello may take before
/// the pool is skipped: a healthy server answers in milliseconds, so a
/// stuck one costs this, not [`RELAY_OPEN_LIMIT`].
const LOCAL_HELLO_LIMIT: Duration = Duration::from_secs(2);

/// How long `RelayClose` gets to reach the local server.
const RELAY_CLOSE_LIMIT: Duration = Duration::from_secs(1);

/// `[run] pool`: whether [`Conversation::connect`] tries the local
/// server's connection pool for a remote host.
static USE_POOL: AtomicBool = AtomicBool::new(true);

/// Set `[run] pool` for this process (`run`, `runs` and `peer` do, from
/// the config they load).
pub(crate) fn use_pool(on: bool) {
    USE_POOL.store(on, Ordering::Relaxed);
}

/// What a feature needs from the connection.
#[derive(Debug)]
pub(crate) struct Protocol {
    /// The command name used in "... needs x.y.z or newer".
    pub feature: &'static str,
    /// Oldest server version that understands the feature's requests.
    pub min_version: u32,
    /// Wire names of the server messages that count as a reply. Any other
    /// server message is skipped; a reply that does not decode is an
    /// error (skipping it would wait forever for a reply that came).
    pub replies: &'static [&'static str],
}

/// `loomtty peer`.
pub(crate) const PEER: Protocol = Protocol {
    feature: "peer",
    min_version: codec::MIN_PEER_VERSION,
    replies: &[
        "PeerSendResult",
        "PeerMessages",
        "PeerListReply",
        "PeerLogReply",
        "Error",
    ],
};

const RUN_REPLIES: &[&str] = &[
    "RunStarted",
    "RunFinished",
    "RunList",
    "RunLogChunk",
    "RunStopReply",
    "Error",
    "RunPipeChunk",
];

/// `loomtty run` / `loomtty runs`.
pub(crate) const RUN: Protocol = Protocol {
    feature: "run",
    min_version: codec::MIN_RUN_VERSION,
    replies: RUN_REPLIES,
};

/// `loomtty runs wait` (`RunWait`, then the log reads of `run`).
pub(crate) const RUN_WAIT: Protocol = Protocol {
    feature: "runs wait",
    min_version: codec::VERSION_0_5_0,
    replies: RUN_REPLIES,
};

/// `loomtty run --pipe`.
pub(crate) const RUN_PIPE: Protocol = Protocol {
    feature: "--pipe",
    min_version: codec::VERSION_0_5_0,
    replies: RUN_REPLIES,
};

/// `RelayOpen` to the local server.
const RELAY: Protocol = Protocol {
    feature: "the connection pool",
    min_version: codec::VERSION_0_5_0,
    replies: &["RelayReady", "Error"],
};

/// Where a request goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Target {
    /// The loomtty-server on this machine.
    Local,
    /// A saved `[[remote.hosts]]` entry, reached through ssh.
    Ssh(SshTarget),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SshTarget {
    /// The `[[remote.hosts]]` name the user addressed.
    pub name: String,
    /// The ssh destination (`[user@]host`).
    pub host: String,
    /// The remote server's `[remote] port`.
    pub port: u16,
    pub ssh_port: u16,
}

impl Target {
    /// "on this machine" / "at build (me@host)", for error messages.
    pub(crate) fn describe(&self) -> String {
        match self {
            Target::Local => "on this machine".to_string(),
            Target::Ssh(t) => format!("at {} ({})", t.name, t.host),
        }
    }
}

/// Why an exchange ended without a reply.
#[derive(Debug)]
pub(crate) enum ExchangeError {
    /// The handshake failed: nothing (or not a loomtty-server) answered.
    Handshake(io::Error),
    /// The server is older than the protocol's minimum (its packed version).
    TooOld(u32),
    /// The connection closed after a good handshake, before the reply.
    ClosedBeforeReply,
    /// Any other I/O failure after the handshake.
    Io(io::Error),
    /// No reply within the given time.
    TimedOut(Duration),
    /// ssh reported a fatal error on stderr (see [`loom_ssh::ssh_gave_up`]).
    SshGaveUp,
}

/// Send `msg` to `target` and return the server's reply: one of
/// `proto.replies`. `deadline` bounds the whole exchange (`None` = wait as
/// long as it takes, for `recv --wait`).
pub(crate) fn request(
    target: &Target,
    proto: &'static Protocol,
    msg: &ClientMessage,
    deadline: Option<Duration>,
) -> Result<ServerMessage, String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("cannot start the I/O runtime: {e}"))?;
    rt.block_on(request_async(target, proto, msg, deadline))
}

/// [`request`] inside an existing runtime.
pub(crate) async fn request_async(
    target: &Target,
    proto: &'static Protocol,
    msg: &ClientMessage,
    deadline: Option<Duration>,
) -> Result<ServerMessage, String> {
    let mut conv = Conversation::connect(target, proto).await?;
    let outcome = within(deadline, async {
        conv.handshake().await?;
        conv.send(msg).await?;
        conv.recv().await
    })
    .await;
    match outcome {
        Ok(reply) => {
            // The reply is fully read, so killing ssh loses nothing.
            conv.close().await;
            Ok(reply)
        }
        Err(e) => Err(conv.fail(e).await),
    }
}

/// `fut`, bounded by `deadline` when one is given.
pub(crate) async fn within<T>(
    deadline: Option<Duration>,
    fut: impl Future<Output = Result<T, ExchangeError>>,
) -> Result<T, ExchangeError> {
    match deadline {
        Some(limit) => tokio::time::timeout(limit, fut)
            .await
            .unwrap_or(Err(ExchangeError::TimedOut(limit))),
        None => fut.await,
    }
}

type BoxRead = Box<dyn AsyncRead + Unpin + Send>;
type BoxWrite = Box<dyn AsyncWrite + Unpin + Send>;

/// One control connection that carries several requests and replies.
///
/// Errors come back as [`ExchangeError`]; turn one into a message with
/// [`Conversation::fail`], which also ends the connection (for ssh it
/// needs ssh's whole stderr, so it stops ssh first).
pub(crate) struct Conversation {
    reader: tokio::io::BufReader<BoxRead>,
    writer: tokio::io::BufWriter<BoxWrite>,
    proto: &'static Protocol,
    target: Target,
    tunnel: Option<SshTunnel>,
    /// Through the local server's connection pool: the remote server's
    /// version from `RelayReady`.
    relayed: Option<u32>,
}

impl Conversation {
    /// Open the transport to `target` (local socket or ssh). The
    /// handshake is a separate step ([`Conversation::handshake`]) so a
    /// caller can bound it with its own deadline.
    ///
    /// A remote host goes through the local server's connection pool when
    /// `[run] pool` is on (see [`use_pool`]) and a local server of 0.5.0 or newer is running
    /// (it is not started for this). If that fails in any way the command
    /// connects with its own ssh, as without the pool, and errors (ssh's
    /// included) come from that connection. The pool attempt has its own
    /// limits, outside the caller's deadline: [`LOCAL_HELLO_LIMIT`] for a
    /// local server that does not answer, [`RELAY_OPEN_LIMIT`] for the
    /// connection it lends.
    pub(crate) async fn connect(
        target: &Target,
        proto: &'static Protocol,
    ) -> Result<Conversation, String> {
        match target {
            Target::Local => {
                let stream = connect_local().await?;
                let (reader, writer) = tokio::io::split(stream);
                Ok(Self::over(
                    Box::new(reader),
                    Box::new(writer),
                    proto,
                    target.clone(),
                    None,
                ))
            }
            Target::Ssh(t) => {
                crate::remote_validate::validate_fields(&t.host, t.port, t.ssh_port)
                    .map_err(|e| format!("invalid [[remote.hosts]] entry {:?}: {e}", t.name))?;
                if USE_POOL.load(Ordering::Relaxed)
                    && let Some(conv) = Self::through_pool(t, proto).await
                {
                    return Ok(conv);
                }
                let mut tunnel = SshTunnel::spawn(&t.host, t.port, t.ssh_port, loom_ssh::SSH_OPTS)
                    .await
                    .map_err(|e| {
                        if e.kind() == io::ErrorKind::NotFound {
                            "ssh binary not found in PATH".to_string()
                        } else {
                            format!("failed to launch ssh: {e}")
                        }
                    })?;
                let (stdin, stdout) = tunnel.take_stdio();
                Ok(Self::over(
                    Box::new(stdout),
                    Box::new(stdin),
                    proto,
                    target.clone(),
                    Some(tunnel),
                ))
            }
        }
    }

    /// Borrow a connection to `t` from the local server's pool; `None`
    /// when that does not work out.
    async fn through_pool(t: &SshTarget, proto: &'static Protocol) -> Option<Conversation> {
        let stream = tokio::time::timeout(LOCAL_HELLO_LIMIT, connect_local())
            .await
            .ok()?
            .ok()?;
        let (reader, writer) = tokio::io::split(stream);
        Self::relay(Box::new(reader), Box::new(writer), t, proto).await
    }

    /// Hello to the local server over `reader` / `writer`, then
    /// `RelayOpen` for `t`. `None` for a server older than 0.5.0, an
    /// `Error` reply, a failed connection, or no answer in time
    /// ([`LOCAL_HELLO_LIMIT`] for the hello, [`RELAY_OPEN_LIMIT`] for
    /// `RelayReady`).
    async fn relay(
        reader: BoxRead,
        writer: BoxWrite,
        t: &SshTarget,
        proto: &'static Protocol,
    ) -> Option<Conversation> {
        let mut conv = Self::over(reader, writer, proto, Target::Ssh(t.clone()), None);
        within(
            Some(LOCAL_HELLO_LIMIT),
            handshake(&mut conv.reader, &mut conv.writer, &RELAY),
        )
        .await
        .ok()?;
        let open = ClientMessage::RelayOpen {
            host: t.host.clone(),
            port: t.port,
            ssh_port: t.ssh_port,
        };
        let opened = within(Some(RELAY_OPEN_LIMIT), async {
            send_msg(&mut conv.writer, &open).await?;
            read_reply(&mut conv.reader, &RELAY).await
        })
        .await;
        match opened.ok()? {
            ServerMessage::RelayReady { version } => {
                conv.relayed = Some(version);
                Some(conv)
            }
            _ => None,
        }
    }

    /// A conversation over any byte stream (tests use in-memory pipes).
    pub(crate) fn over(
        reader: BoxRead,
        writer: BoxWrite,
        proto: &'static Protocol,
        target: Target,
        tunnel: Option<SshTunnel>,
    ) -> Conversation {
        Conversation {
            reader: tokio::io::BufReader::new(reader),
            writer: tokio::io::BufWriter::new(writer),
            proto,
            target,
            tunnel,
            relayed: None,
        }
    }

    /// Hello, and check the server is new enough for the protocol. Through
    /// the pool the hello is done already: only the version is checked.
    pub(crate) async fn handshake(&mut self) -> Result<(), ExchangeError> {
        if let Some(version) = self.relayed {
            if version < self.proto.min_version {
                return Err(ExchangeError::TooOld(version));
            }
            return Ok(());
        }
        let Conversation {
            reader,
            writer,
            proto,
            tunnel,
            ..
        } = self;
        guard(tunnel.as_ref(), handshake(reader, writer, proto)).await
    }

    /// Send one request.
    pub(crate) async fn send(&mut self, msg: &ClientMessage) -> Result<(), ExchangeError> {
        let Conversation { writer, tunnel, .. } = self;
        guard(tunnel.as_ref(), send_msg(writer, msg)).await
    }

    /// Wait for the next reply (one of the protocol's replies).
    pub(crate) async fn recv(&mut self) -> Result<ServerMessage, ExchangeError> {
        let Conversation {
            reader,
            proto,
            tunnel,
            ..
        } = self;
        guard(tunnel.as_ref(), read_reply(reader, proto)).await
    }

    /// End a healthy conversation: no request may be waiting for a reply.
    /// A pooled connection goes back to the pool.
    pub(crate) async fn close(self) {
        let Conversation {
            reader,
            mut writer,
            tunnel,
            relayed,
            ..
        } = self;
        if relayed.is_some() {
            let _ = within(
                Some(RELAY_CLOSE_LIMIT),
                send_msg(&mut writer, &ClientMessage::RelayClose),
            )
            .await;
        }
        drop(reader);
        drop(writer);
        if let Some(tunnel) = tunnel {
            let _ = tunnel.shutdown().await;
        }
    }

    /// End the conversation after `e` and describe what went wrong. A
    /// pooled connection is not given back (the local server closes it).
    pub(crate) async fn fail(self, e: ExchangeError) -> String {
        let Conversation {
            reader,
            writer,
            proto,
            target,
            tunnel,
            ..
        } = self;
        drop(reader);
        drop(writer);
        match (target, tunnel) {
            (Target::Ssh(t), Some(tunnel)) => {
                let (_status, stderr) = tunnel.shutdown().await;
                describe_ssh_error(&e, &t, &stderr, proto)
            }
            (Target::Ssh(t), None) => describe_ssh_error(&e, &t, "", proto),
            (Target::Local, _) => describe_local_error(&e, proto),
        }
    }
}

/// `fut`, cut short when ssh gives up (see [`SshTunnel::gave_up`]).
async fn guard<T>(
    tunnel: Option<&SshTunnel>,
    fut: impl Future<Output = Result<T, ExchangeError>>,
) -> Result<T, ExchangeError> {
    match tunnel {
        None => fut.await,
        Some(tunnel) => tokio::select! {
            result = fut => result,
            () = tunnel.gave_up() => Err(ExchangeError::SshGaveUp),
        },
    }
}

/// Open the local server connection. On Windows a busy pipe (another
/// client is mid-connect) is retried for up to [`PIPE_BUSY_RETRY`]; only a
/// missing pipe means the server is not running.
#[cfg(windows)]
async fn connect_local() -> Result<tokio::net::windows::named_pipe::NamedPipeClient, String> {
    const ERROR_PIPE_BUSY: i32 = 231;
    let name = loom_protocol::transport::server_pipe_name();
    let started = std::time::Instant::now();
    loop {
        match tokio::net::windows::named_pipe::ClientOptions::new().open(&name) {
            Ok(client) => return Ok(client),
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                if started.elapsed() >= PIPE_BUSY_RETRY {
                    return Err(format!(
                        "the local loomtty-server stayed busy for {} s; try again",
                        PIPE_BUSY_RETRY.as_secs()
                    ));
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(server_not_running());
            }
            Err(e) => return Err(format!("cannot connect to the local loomtty-server: {e}")),
        }
    }
}

#[cfg(unix)]
async fn connect_local() -> Result<tokio::net::UnixStream, String> {
    let path = loom_protocol::transport::server_socket_path();
    match tokio::net::UnixStream::connect(&path).await {
        Ok(stream) => Ok(stream),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            Err(server_not_running())
        }
        Err(e) => Err(format!(
            "cannot connect to the local loomtty-server ({}): {e}",
            path.display()
        )),
    }
}

fn server_not_running() -> String {
    "server is not running (start loomtty, or loomtty-server --headless)".to_string()
}

/// [`exchange`] bounded by `deadline` when one is given.
#[cfg(test)]
async fn exchange_within<R, W>(
    reader: &mut R,
    writer: &mut W,
    proto: &Protocol,
    msg: &ClientMessage,
    deadline: Option<Duration>,
) -> Result<ServerMessage, ExchangeError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    within(deadline, exchange(reader, writer, proto, msg)).await
}

/// Handshake, send `msg` and wait for its reply.
#[cfg(test)]
pub(crate) async fn exchange<R, W>(
    reader: &mut R,
    writer: &mut W,
    proto: &Protocol,
    msg: &ClientMessage,
) -> Result<ServerMessage, ExchangeError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    handshake(reader, writer, proto).await?;
    send_msg(writer, msg).await?;
    read_reply(reader, proto).await
}

/// Hello as a `__control__` client and check the server is new enough
/// for `proto`. A too-old server gets nothing beyond the hello.
async fn handshake<R, W>(
    reader: &mut R,
    writer: &mut W,
    proto: &Protocol,
) -> Result<(), ExchangeError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let hello = codec::ClientHello {
        // The server's CLI sentinel: creates no session and does not
        // reset the idle-shutdown timer.
        session_name: "__control__".to_string(),
        width: 1024,
        height: 768,
        cell_width: 8.0,
        cell_height: 16.0,
    };
    codec::write_client_hello(writer, &hello)
        .await
        .map_err(ExchangeError::Handshake)?;
    let (_compat, version) = codec::read_server_hello_version(reader)
        .await
        .map_err(ExchangeError::Handshake)?;
    if version < proto.min_version {
        return Err(ExchangeError::TooOld(version));
    }
    Ok(())
}

async fn send_msg<W: AsyncWrite + Unpin>(
    writer: &mut W,
    msg: &ClientMessage,
) -> Result<(), ExchangeError> {
    codec::encode_client_msg(writer, msg)
        .await
        .map_err(after_handshake)?;
    writer.flush().await.map_err(after_handshake)
}

/// Wait for the next message that is one of `proto.replies`. Frames that
/// are not a reply (data frames, unrelated or undecodable control
/// messages) are skipped.
async fn read_reply<R: AsyncRead + Unpin>(
    reader: &mut R,
    proto: &Protocol,
) -> Result<ServerMessage, ExchangeError> {
    loop {
        match read_server_msg(reader, proto).await {
            Ok(Some(reply)) => return Ok(reply),
            Ok(None) => continue,
            Err(e) => return Err(after_handshake(e)),
        }
    }
}

/// Read one frame. Returns `None` for frames that are not a server
/// message and for server messages that are not one of `proto.replies`
/// (decodable or not: a message type added by a newer server, which may
/// send it to every client): its payload was read in full, so the stream
/// stays in sync and the wait goes on. A bad header or an I/O error is
/// returned, and so is a reply that does not decode: skipping it would
/// leave a wait running forever for a reply that already came.
async fn read_server_msg<R: AsyncRead + Unpin>(
    reader: &mut R,
    proto: &Protocol,
) -> io::Result<Option<ServerMessage>> {
    let mut header = [0u8; 5];
    reader.read_exact(&mut header).await?;
    let tag = header[0];
    let len = u32::from_le_bytes([header[1], header[2], header[3], header[4]]);
    let limit = match tag {
        codec::TAG_CLIENT_MSG | codec::TAG_SERVER_MSG => codec::MAX_CONTROL_FRAME_LEN,
        codec::TAG_CELL_DELTA
        | codec::TAG_FULL_PANE_SYNC
        | codec::TAG_CELL_DELTA_LZ4
        | codec::TAG_FULL_PANE_SYNC_LZ4 => codec::MAX_DATA_FRAME_LEN,
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unknown frame tag: 0x{tag:02x}"),
            ));
        }
    };
    if len > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame too large: tag=0x{tag:02x}, len={len}, limit={limit}"),
        ));
    }
    let mut payload = vec![0u8; len as usize];
    reader.read_exact(&mut payload).await?;
    if tag != codec::TAG_SERVER_MSG {
        return Ok(None);
    }
    match codec::variant_name(&payload) {
        Some(name) if proto.replies.contains(&name) => match rmp_serde::from_slice(&payload) {
            Ok(msg) => Ok(Some(msg)),
            Err(e) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "cannot decode the server's {name} reply ({e}); \
                     the server is probably a newer loomtty version"
                ),
            )),
        },
        _ => Ok(None),
    }
}

fn after_handshake(e: io::Error) -> ExchangeError {
    match e.kind() {
        io::ErrorKind::UnexpectedEof
        | io::ErrorKind::BrokenPipe
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::ConnectionAborted => ExchangeError::ClosedBeforeReply,
        _ => ExchangeError::Io(e),
    }
}

const CLOSED_BEFORE_REPLY: &str =
    "connection closed before the server replied (server restart or network drop)";

fn too_old(target: &Target, version: u32, proto: &Protocol) -> String {
    format!(
        "the server {} is loomtty {}; {} needs {} or newer",
        target.describe(),
        codec::unpack_version(version),
        proto.feature,
        codec::unpack_version(proto.min_version)
    )
}

pub(crate) fn describe_local_error(e: &ExchangeError, proto: &Protocol) -> String {
    match e {
        ExchangeError::Handshake(e) => {
            format!("handshake with the local loomtty-server failed: {e}")
        }
        ExchangeError::TooOld(v) => too_old(&Target::Local, *v, proto),
        ExchangeError::ClosedBeforeReply => CLOSED_BEFORE_REPLY.to_string(),
        ExchangeError::Io(e) => format!("connection to the local loomtty-server failed: {e}"),
        ExchangeError::TimedOut(limit) => format!(
            "the local loomtty-server did not reply within {} s (it may be unresponsive)",
            limit.as_secs()
        ),
        // Only ssh exchanges produce it.
        ExchangeError::SshGaveUp => "ssh failed".to_string(),
    }
}

/// Turn a failed ssh exchange into one message, letting ssh's own stderr
/// explain transport failures.
pub(crate) fn describe_ssh_error(
    e: &ExchangeError,
    target: &SshTarget,
    stderr: &str,
    proto: &Protocol,
) -> String {
    let where_ = Target::Ssh(target.clone()).describe();
    let ssh_reason = classify_forward_ssh_stderr(stderr, target, proto);
    let last_line = stderr.lines().rev().map(str::trim).find(|l| !l.is_empty());
    match e {
        ExchangeError::TooOld(v) => too_old(&Target::Ssh(target.clone()), *v, proto),
        ExchangeError::Handshake(io_err) => match (ssh_reason, last_line) {
            (Some(reason), _) => reason,
            (None, Some(line)) => format!("ssh to {} failed: {line}", target.name),
            // A silent ssh that closes the forward before the hello: ssh
            // logged in, but the remote port refused it. Win32-OpenSSH's
            // sshd reports this by closing the channel, without the
            // "open failed" line other sshd builds send.
            (None, None) if io_err.kind() == io::ErrorKind::UnexpectedEof => {
                nothing_listens(target)
            }
            (None, None) => format!("no loomtty-server answered {where_}: {io_err}"),
        },
        ExchangeError::ClosedBeforeReply => match (ssh_reason, last_line) {
            (Some(reason), _) => format!("{CLOSED_BEFORE_REPLY}: {reason}"),
            (None, Some(line)) => format!("{CLOSED_BEFORE_REPLY}; ssh: {line}"),
            (None, None) => CLOSED_BEFORE_REPLY.to_string(),
        },
        ExchangeError::SshGaveUp => match (ssh_reason, last_line) {
            (Some(reason), _) => reason,
            (None, Some(line)) => format!("ssh to {} failed: {line}", target.name),
            (None, None) => format!("ssh to {} failed", target.name),
        },
        ExchangeError::Io(io_err) => match ssh_reason {
            Some(reason) => reason,
            None => format!("connection to the server {where_} failed: {io_err}"),
        },
        ExchangeError::TimedOut(limit) => format!(
            "no reply from the server {where_} within {} s (slow link or unresponsive server)",
            limit.as_secs()
        ),
    }
}

/// Classify ssh's stderr for a control connection. On top of the shared
/// classification this recognises the two ways the `-W` forward itself
/// fails after ssh logged in: nothing listens on the remote port, or sshd
/// forbids forwarding.
pub(crate) fn classify_forward_ssh_stderr(
    stderr: &str,
    target: &SshTarget,
    proto: &Protocol,
) -> Option<String> {
    if stderr.trim().is_empty() {
        return None;
    }
    let lower = stderr.to_ascii_lowercase();
    // Checked before the shared classifier: "open failed: connect failed:
    // Connection refused" is about the remote port, not the ssh port.
    if lower.contains("administratively prohibited") {
        return Some(format!(
            "sshd on {} refuses port forwarding (administratively prohibited); \
             allow it (AllowTcpForwarding) for {} to reach that machine",
            target.name, proto.feature
        ));
    }
    if lower.contains("open failed") || lower.contains("stdio forwarding failed") {
        return Some(nothing_listens(target));
    }
    classify_ssh_stderr(stderr).map(|reason| format!("ssh to {} failed: {reason}", target.name))
}

fn nothing_listens(target: &SshTarget) -> String {
    format!(
        "ssh reached {} but nothing listens on its 127.0.0.1:{}: the remote \
         loomtty-server is not running, or [remote] enabled = true is not set there",
        target.name, target.port
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use loom_protocol::codec::Frame;
    use loom_protocol::message::{PeerDelivery, PeerInfo, PeerRecvReason, SessionInfo};

    fn ssh_target() -> SshTarget {
        SshTarget {
            name: "build".into(),
            host: "me@build.example".into(),
            port: 7890,
            ssh_port: 22,
        }
    }

    /// What the fake server should do after reading the request.
    enum Script {
        /// Reply with these messages, in order.
        Reply(Vec<ServerMessage>),
        /// Write these raw bytes, then reply with these messages.
        RawThenReply(Vec<u8>, Vec<ServerMessage>),
        /// Close the connection without replying.
        Hangup,
    }

    /// Write the server hello announcing `version`.
    pub(crate) async fn write_server_hello<W: AsyncWrite + Unpin>(w: &mut W, version: u32) {
        let mut server_hello = Vec::from(*b"LOOM");
        server_hello.extend_from_slice(&version.to_le_bytes());
        w.write_all(&server_hello).await.unwrap();
        w.flush().await.unwrap();
    }

    /// Run `exchange` against an in-memory fake server announcing
    /// `server_version`. Returns the client's result and the request the
    /// server read (None if the client sent nothing after the hello).
    async fn run_fake(
        server_version: u32,
        script: Script,
        msg: ClientMessage,
    ) -> (Result<ServerMessage, ExchangeError>, Option<ClientMessage>) {
        let (client, server) = tokio::io::duplex(1 << 20);
        let server_task = tokio::spawn(async move {
            let (mut sr, mut sw) = tokio::io::split(server);
            let (_compat, hello) = codec::read_client_hello(&mut sr).await.unwrap();
            assert_eq!(hello.session_name, "__control__");
            write_server_hello(&mut sw, server_version).await;
            let request = match codec::read_frame(&mut sr).await {
                Ok(Frame::ClientMsg(m)) => Some(m),
                _ => None,
            };
            let replies = match script {
                Script::Reply(replies) => Some(replies),
                Script::RawThenReply(raw, replies) => {
                    sw.write_all(&raw).await.unwrap();
                    Some(replies)
                }
                Script::Hangup => None,
            };
            if let Some(replies) = replies {
                for reply in replies {
                    codec::encode_server_msg(&mut sw, &reply).await.unwrap();
                }
                sw.flush().await.unwrap();
                // Keep the connection open until the client is done.
                let _ = codec::read_frame(&mut sr).await;
            }
            request
        });
        let (mut cr, mut cw) = tokio::io::split(client);
        let result = exchange(&mut cr, &mut cw, &PEER, &msg).await;
        drop(cr);
        drop(cw);
        let request = server_task.await.unwrap();
        (result, request)
    }

    pub(crate) fn current_version() -> u32 {
        let mut parts = env!("CARGO_PKG_VERSION").split('.');
        let major = parts.next().unwrap().parse().unwrap();
        let minor = parts.next().unwrap().parse().unwrap();
        let patch = parts.next().unwrap().parse().unwrap();
        codec::pack_version(major, minor, patch)
    }

    #[tokio::test]
    async fn exchange_returns_the_peer_reply_and_skips_other_frames() {
        let reply = ServerMessage::PeerListReply {
            host: "build".into(),
            peers: vec![PeerInfo {
                name: "main".into(),
                waiting: true,
                unread: 0,
                last_seen_ms: Some(1),
            }],
        };
        let unrelated = ServerMessage::SessionList {
            sessions: Vec::<SessionInfo>::new(),
        };
        let (result, request) = run_fake(
            current_version(),
            Script::Reply(vec![unrelated, reply.clone()]),
            ClientMessage::PeerList,
        )
        .await;
        assert!(matches!(request, Some(ClientMessage::PeerList)));
        match result.unwrap() {
            ServerMessage::PeerListReply { host, peers } => {
                assert_eq!(host, "build");
                assert_eq!(peers.len(), 1);
            }
            other => panic!("unexpected reply {other:?}"),
        }
    }

    pub(crate) fn raw_frame(tag: u8, payload: &[u8]) -> Vec<u8> {
        let mut frame = vec![tag];
        frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        frame.extend_from_slice(payload);
        frame
    }

    #[tokio::test]
    async fn exchange_skips_a_server_message_it_cannot_decode() {
        // What a newer server's broadcast of a message type added later
        // looks like to this build.
        let payload = rmp_serde::to_vec(&std::collections::BTreeMap::from([(
            "SomeFutureNotice",
            "hello",
        )]))
        .unwrap();
        assert!(rmp_serde::from_slice::<ServerMessage>(&payload).is_err());
        let mut raw = raw_frame(codec::TAG_SERVER_MSG, &payload);
        raw.extend(raw_frame(codec::TAG_CELL_DELTA, b"not decoded either"));
        let reply = ServerMessage::PeerMessages {
            messages: vec![],
            remaining: 0,
            reason: PeerRecvReason::Timeout,
        };
        let (result, _) = run_fake(
            current_version(),
            Script::RawThenReply(raw, vec![reply.clone()]),
            ClientMessage::PeerRecv {
                name: "main".into(),
                wait: true,
                timeout_ms: Some(1),
            },
        )
        .await;
        assert!(
            matches!(
                result,
                Ok(ServerMessage::PeerMessages {
                    reason: PeerRecvReason::Timeout,
                    ..
                })
            ),
            "{result:?}"
        );

        // A broken frame header is still fatal.
        let (result, _) = run_fake(
            current_version(),
            Script::RawThenReply(raw_frame(0x7f, b"x"), vec![reply]),
            ClientMessage::PeerList,
        )
        .await;
        assert!(matches!(result, Err(ExchangeError::Io(_))), "{result:?}");
    }

    #[tokio::test]
    async fn exchange_fails_on_a_peer_reply_it_cannot_decode() {
        let reply = ServerMessage::PeerMessages {
            messages: vec![],
            remaining: 0,
            reason: PeerRecvReason::Timeout,
        };
        let recv = || ClientMessage::PeerRecv {
            name: "main".into(),
            wait: true,
            timeout_ms: None,
        };
        // A newer server changed the reply's shape: the reply came, but
        // this build cannot read it. Waiting on would wait forever.
        let changed = rmp_serde::to_vec(&std::collections::BTreeMap::from([(
            "PeerMessages",
            "garbage",
        )]))
        .unwrap();
        assert!(rmp_serde::from_slice::<ServerMessage>(&changed).is_err());
        let (result, _) = run_fake(
            current_version(),
            Script::RawThenReply(
                raw_frame(codec::TAG_SERVER_MSG, &changed),
                vec![reply.clone()],
            ),
            recv(),
        )
        .await;
        match result {
            Err(ExchangeError::Io(e)) => {
                assert_eq!(e.kind(), io::ErrorKind::InvalidData);
                let text = e.to_string();
                assert!(text.contains("cannot decode the server's PeerMessages reply"));
                assert!(text.contains("probably a newer loomtty version"), "{text}");
            }
            other => panic!("expected an InvalidData error, got {other:?}"),
        }

        // Other undecodable messages are still skipped, including ones
        // whose name cannot be read at all.
        let future = rmp_serde::to_vec(&std::collections::BTreeMap::from([(
            "SomeFutureBroadcast",
            std::collections::BTreeMap::from([("field", 1u8)]),
        )]))
        .unwrap();
        assert!(rmp_serde::from_slice::<ServerMessage>(&future).is_err());
        let mut raw = raw_frame(codec::TAG_SERVER_MSG, &future);
        raw.extend(raw_frame(codec::TAG_SERVER_MSG, &[0xc1, 0x00]));
        raw.extend(raw_frame(codec::TAG_SERVER_MSG, &[0x82, 0xa1, b'a']));
        let (result, _) = run_fake(
            current_version(),
            Script::RawThenReply(raw, vec![reply]),
            recv(),
        )
        .await;
        assert!(
            matches!(
                result,
                Ok(ServerMessage::PeerMessages {
                    reason: PeerRecvReason::Timeout,
                    ..
                })
            ),
            "{result:?}"
        );
    }

    #[test]
    fn variant_names_are_read_from_the_encoding() {
        // rmp-serde: a variant with data is a one-entry map keyed by its
        // name, a unit variant is its bare name.
        let error = rmp_serde::to_vec(&ServerMessage::Error {
            message: "x".into(),
        })
        .unwrap();
        assert_eq!(error[..7], [0x81, 0xa5, b'E', b'r', b'r', b'o', b'r']);
        let shutdown = rmp_serde::to_vec(&ServerMessage::ServerShutdown).unwrap();
        assert_eq!(shutdown[0], 0xa0 | 14);
        assert_eq!(codec::variant_name(&shutdown), Some("ServerShutdown"));

        let replies = [
            ServerMessage::PeerSendResult {
                id: "aaaaaa-bbbbbb".into(),
                thread: "aaaaaa".into(),
                status: PeerDelivery::Delivered,
            },
            ServerMessage::PeerMessages {
                messages: vec![],
                remaining: 0,
                reason: PeerRecvReason::Empty,
            },
            ServerMessage::PeerListReply {
                host: String::new(),
                peers: vec![],
            },
            ServerMessage::PeerLogReply { entries: vec![] },
            ServerMessage::Error {
                message: String::new(),
            },
        ];
        let names: Vec<&str> = replies
            .iter()
            .map(|r| {
                let bytes = rmp_serde::to_vec(r).unwrap();
                PEER.replies
                    .iter()
                    .copied()
                    .find(|&n| codec::variant_name(&bytes) == Some(n))
                    .unwrap_or_else(|| panic!("no name read from {r:?}"))
            })
            .collect();
        assert_eq!(names, PEER.replies);

        // str8 / str16 names and map16 / map32 headers.
        assert_eq!(codec::variant_name(&[0xd9, 2, b'h', b'i']), Some("hi"));
        assert_eq!(
            codec::variant_name(&[0xde, 0, 1, 0xda, 0, 2, b'h', b'i']),
            Some("hi")
        );
        assert_eq!(
            codec::variant_name(&[0xdf, 0, 0, 0, 1, 0xdb, 0, 0, 0, 2, b'h', b'i']),
            Some("hi")
        );
        // Truncated, not a map of one, not a string.
        assert_eq!(codec::variant_name(&[0x81, 0xa5, b'E']), None);
        assert_eq!(codec::variant_name(&[0x82, 0xa1, b'a']), None);
        assert_eq!(codec::variant_name(&[0xde, 0]), None);
        assert_eq!(codec::variant_name(&[0x93]), None);
        assert_eq!(codec::variant_name(&[]), None);
    }

    #[test]
    fn run_reply_names_match_the_encoding() {
        use loom_protocol::message::{RunInfo, RunState};
        let info = RunInfo {
            id: String::new(),
            state: RunState::Finished,
            reason: None,
            exit_code: None,
            command: String::new(),
            cwd: String::new(),
            session: String::new(),
            started_ms: 0,
            duration_ms: None,
            output_bytes: 0,
            output_lines: 0,
            truncated: false,
            message: String::new(),
            streams: None,
        };
        let replies = [
            ServerMessage::RunStarted { id: String::new() },
            ServerMessage::RunFinished {
                info: info.clone(),
                changed_files: vec![],
            },
            ServerMessage::RunList { runs: vec![info] },
            ServerMessage::RunLogChunk {
                id: String::new(),
                offset: 0,
                next_offset: 0,
                data: String::new(),
                eof: true,
                running: false,
            },
            ServerMessage::RunStopReply {
                id: String::new(),
                stopped: false,
            },
            ServerMessage::Error {
                message: String::new(),
            },
            ServerMessage::RunPipeChunk {
                id: String::new(),
                stream: loom_protocol::message::RunStream::Stdout,
                offset: 0,
                data: vec![],
                eof: true,
            },
        ];
        let names: Vec<String> = replies
            .iter()
            .map(|r| {
                codec::variant_name(&rmp_serde::to_vec(r).unwrap())
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert_eq!(names, RUN.replies);
    }

    #[tokio::test]
    async fn a_peer_reply_is_not_a_run_reply() {
        // The reply set is per protocol: a run conversation skips a peer
        // reply and waits for its own.
        let (client, server) = tokio::io::duplex(1 << 16);
        let (_sr, mut sw) = tokio::io::split(server);
        let peer = ServerMessage::PeerLogReply { entries: vec![] };
        let run = ServerMessage::RunStopReply {
            id: "aaaaaaaaaaaa".into(),
            stopped: true,
        };
        codec::encode_server_msg(&mut sw, &peer).await.unwrap();
        codec::encode_server_msg(&mut sw, &run).await.unwrap();
        sw.flush().await.unwrap();
        let (mut cr, _cw) = tokio::io::split(client);
        let reply = read_reply(&mut cr, &RUN).await.unwrap();
        assert!(matches!(
            reply,
            ServerMessage::RunStopReply { stopped: true, .. }
        ));
    }

    #[tokio::test]
    async fn exchange_passes_server_errors_through() {
        let (result, _) = run_fake(
            current_version(),
            Script::Reply(vec![ServerMessage::Error {
                message: "invalid mailbox name".into(),
            }]),
            ClientMessage::PeerRecv {
                name: "main".into(),
                wait: false,
                timeout_ms: None,
            },
        )
        .await;
        assert!(matches!(
            result.unwrap(),
            ServerMessage::Error { message } if message == "invalid mailbox name"
        ));
    }

    #[tokio::test]
    async fn exchange_refuses_an_old_server_without_sending_the_request() {
        let (result, request) = run_fake(
            codec::pack_version(0, 2, 1),
            Script::Hangup,
            ClientMessage::PeerList,
        )
        .await;
        match result {
            Err(ExchangeError::TooOld(v)) => assert_eq!(v, codec::pack_version(0, 2, 1)),
            other => panic!("expected TooOld, got {other:?}"),
        }
        assert!(request.is_none(), "nothing may follow the hello");
        assert_eq!(
            describe_local_error(&ExchangeError::TooOld(codec::pack_version(0, 2, 1)), &PEER),
            "the server on this machine is loomtty 0.2.1; peer needs 0.3.0 or newer"
        );
        assert_eq!(
            describe_local_error(&ExchangeError::TooOld(codec::pack_version(0, 3, 0)), &RUN),
            "the server on this machine is loomtty 0.3.0; run needs 0.4.0 or newer"
        );
    }

    #[tokio::test]
    async fn exchange_reports_a_drop_after_the_handshake() {
        let (result, request) = run_fake(
            current_version(),
            Script::Hangup,
            ClientMessage::PeerRecv {
                name: "main".into(),
                wait: true,
                timeout_ms: None,
            },
        )
        .await;
        assert!(request.is_some());
        assert!(matches!(result, Err(ExchangeError::ClosedBeforeReply)));
    }

    #[tokio::test]
    async fn exchange_reports_a_handshake_failure() {
        let (client, server) = tokio::io::duplex(1024);
        drop(server);
        let (mut cr, mut cw) = tokio::io::split(client);
        let result = exchange(&mut cr, &mut cw, &PEER, &ClientMessage::PeerList).await;
        assert!(matches!(result, Err(ExchangeError::Handshake(_))));
    }

    #[tokio::test]
    async fn deadline_turns_a_silent_server_into_a_timeout() {
        let (client, _server) = tokio::io::duplex(1024);
        let (mut cr, mut cw) = tokio::io::split(client);
        let result = exchange_within(
            &mut cr,
            &mut cw,
            &PEER,
            &ClientMessage::PeerList,
            Some(Duration::from_millis(50)),
        )
        .await;
        assert!(matches!(result, Err(ExchangeError::TimedOut(_))));
    }

    #[tokio::test]
    async fn a_conversation_carries_several_requests() {
        let (client, server) = tokio::io::duplex(1 << 16);
        let server_task = tokio::spawn(async move {
            let (mut sr, mut sw) = tokio::io::split(server);
            codec::read_client_hello(&mut sr).await.unwrap();
            write_server_hello(&mut sw, current_version()).await;
            let mut seen = Vec::new();
            for n in 0..2u8 {
                match codec::read_frame(&mut sr).await {
                    Ok(Frame::ClientMsg(m)) => seen.push(m),
                    other => panic!("unexpected {other:?}"),
                }
                let reply = ServerMessage::RunStopReply {
                    id: format!("{n}"),
                    stopped: n == 1,
                };
                codec::encode_server_msg(&mut sw, &reply).await.unwrap();
                sw.flush().await.unwrap();
            }
            seen
        });
        let (cr, cw) = tokio::io::split(client);
        let mut conv = Conversation::over(Box::new(cr), Box::new(cw), &RUN, Target::Local, None);
        conv.handshake().await.unwrap();
        for n in 0..2 {
            conv.send(&ClientMessage::RunStop { id: format!("{n}") })
                .await
                .unwrap();
            match conv.recv().await.unwrap() {
                ServerMessage::RunStopReply { id, .. } => assert_eq!(id, format!("{n}")),
                other => panic!("unexpected {other:?}"),
            }
        }
        conv.close().await;
        assert_eq!(server_task.await.unwrap().len(), 2);
    }

    #[test]
    fn ssh_forward_failures_are_recognised() {
        let t = ssh_target();
        let refused = "channel 0: open failed: connect failed: Connection refused\r\n\
                       stdio forwarding failed\r\n";
        let msg = classify_forward_ssh_stderr(refused, &t, &PEER).unwrap();
        assert!(
            msg.contains("nothing listens on its 127.0.0.1:7890"),
            "{msg}"
        );
        assert!(msg.contains("[remote] enabled = true"), "{msg}");

        let prohibited = "channel 0: open failed: administratively prohibited: open failed\n\
                          stdio forwarding failed\n";
        let msg = classify_forward_ssh_stderr(prohibited, &t, &PEER).unwrap();
        assert!(msg.contains("refuses port forwarding"), "{msg}");
        assert!(msg.contains("for peer to reach"), "{msg}");
        let msg = classify_forward_ssh_stderr(prohibited, &t, &RUN).unwrap();
        assert!(msg.contains("for run to reach"), "{msg}");

        let auth = "me@build.example: Permission denied (publickey).\n";
        let msg = classify_forward_ssh_stderr(auth, &t, &PEER).unwrap();
        assert!(
            msg.starts_with("ssh to build failed: permission denied"),
            "{msg}"
        );

        assert!(classify_forward_ssh_stderr("", &t, &PEER).is_none());
        assert!(classify_forward_ssh_stderr("some banner\n", &t, &PEER).is_none());
    }

    #[test]
    fn a_fatal_ssh_error_is_described_by_ssh() {
        assert!(
            describe_ssh_error(
                &ExchangeError::SshGaveUp,
                &ssh_target(),
                "banner exchange: Connection to UNKNOWN port -1: Connection refused",
                &PEER
            )
            .starts_with("ssh to build failed: connection refused")
        );
    }

    #[test]
    fn ssh_errors_fall_back_to_the_last_stderr_line() {
        let t = ssh_target();
        let e = ExchangeError::Handshake(io::ErrorKind::UnexpectedEof.into());
        assert_eq!(
            describe_ssh_error(
                &e,
                &t,
                "debug noise\nkex_exchange_identification: read: reset\n",
                &PEER
            ),
            "ssh to build failed: kex_exchange_identification: read: reset"
        );
        // Win32-OpenSSH's sshd closes a refused forward without a word:
        // a silent EOF before the hello means nothing listens there.
        let msg = describe_ssh_error(&e, &t, "", &PEER);
        assert!(
            msg.contains("ssh reached build but nothing listens on its 127.0.0.1:7890"),
            "{msg}"
        );
        let garbled = ExchangeError::Handshake(io::Error::new(
            io::ErrorKind::InvalidData,
            "bad server hello",
        ));
        assert!(
            describe_ssh_error(&garbled, &t, "", &PEER)
                .starts_with("no loomtty-server answered at build")
        );
        assert_eq!(
            describe_ssh_error(&ExchangeError::ClosedBeforeReply, &t, "", &PEER),
            CLOSED_BEFORE_REPLY
        );
        assert_eq!(
            describe_ssh_error(
                &ExchangeError::TooOld(codec::pack_version(0, 2, 0)),
                &t,
                "",
                &PEER
            ),
            "the server at build (me@build.example) is loomtty 0.2.0; peer needs 0.3.0 or newer"
        );
        assert_eq!(
            describe_ssh_error(
                &ExchangeError::TooOld(codec::pack_version(0, 3, 0)),
                &t,
                "",
                &RUN
            ),
            "the server at build (me@build.example) is loomtty 0.3.0; run needs 0.4.0 or newer"
        );
        assert_eq!(
            describe_ssh_error(
                &ExchangeError::TooOld(codec::pack_version(0, 4, 0)),
                &t,
                "",
                &RUN_WAIT
            ),
            "the server at build (me@build.example) is loomtty 0.4.0; runs wait needs 0.5.0 or newer"
        );
        assert_eq!(
            describe_ssh_error(
                &ExchangeError::TooOld(codec::pack_version(0, 4, 0)),
                &t,
                "",
                &RUN_PIPE
            ),
            "the server at build (me@build.example) is loomtty 0.4.0; --pipe needs 0.5.0 or newer"
        );
    }

    /// A fake local server for `Conversation::relay`: announces
    /// `local_version`, then answers the `RelayOpen` with `reply` (if any)
    /// and records every later client message.
    async fn relay_fake(
        local_version: u32,
        reply: Option<ServerMessage>,
        proto: &'static Protocol,
    ) -> (
        Option<Conversation>,
        tokio::task::JoinHandle<Vec<ClientMessage>>,
    ) {
        relay_fake_with(Some(local_version), reply, proto).await
    }

    /// [`relay_fake`]; a `local_version` of `None` never answers the hello.
    async fn relay_fake_with(
        local_version: Option<u32>,
        reply: Option<ServerMessage>,
        proto: &'static Protocol,
    ) -> (
        Option<Conversation>,
        tokio::task::JoinHandle<Vec<ClientMessage>>,
    ) {
        let (client, server) = tokio::io::duplex(1 << 16);
        let server = tokio::spawn(async move {
            let (mut sr, mut sw) = tokio::io::split(server);
            codec::read_client_hello(&mut sr).await.unwrap();
            let Some(local_version) = local_version else {
                // Hold the connection until the client gives up.
                let mut rest = Vec::new();
                let _ = sr.read_to_end(&mut rest).await;
                return Vec::new();
            };
            write_server_hello(&mut sw, local_version).await;
            let mut seen = Vec::new();
            while let Ok(Frame::ClientMsg(m)) = codec::read_frame(&mut sr).await {
                let opened = matches!(m, ClientMessage::RelayOpen { .. });
                seen.push(m);
                if opened && let Some(reply) = &reply {
                    codec::encode_server_msg(&mut sw, reply).await.unwrap();
                    sw.flush().await.unwrap();
                }
                if let Some(ClientMessage::RunStop { id }) = seen.last() {
                    let reply = ServerMessage::RunStopReply {
                        id: id.clone(),
                        stopped: true,
                    };
                    codec::encode_server_msg(&mut sw, &reply).await.unwrap();
                    sw.flush().await.unwrap();
                }
            }
            seen
        });
        let (cr, cw) = tokio::io::split(client);
        let conv = Conversation::relay(Box::new(cr), Box::new(cw), &ssh_target(), proto).await;
        (conv, server)
    }

    #[tokio::test]
    async fn a_pooled_conversation_skips_the_hello_and_gives_the_connection_back() {
        let ready = ServerMessage::RelayReady {
            version: codec::pack_version(0, 4, 0),
        };
        let (conv, server) = relay_fake(current_version(), Some(ready), &RUN).await;
        let mut conv = conv.expect("relayed");
        conv.handshake().await.unwrap();
        conv.send(&ClientMessage::RunStop { id: "x".into() })
            .await
            .unwrap();
        assert!(matches!(
            conv.recv().await.unwrap(),
            ServerMessage::RunStopReply { stopped: true, .. }
        ));
        conv.close().await;
        let seen = server.await.unwrap();
        assert!(matches!(
            &seen[..],
            [
                ClientMessage::RelayOpen { host, port: 7890, ssh_port: 22 },
                ClientMessage::RunStop { .. },
                ClientMessage::RelayClose,
            ] if host == "me@build.example"
        ));
    }

    #[tokio::test]
    async fn a_failed_pooled_conversation_does_not_give_the_connection_back() {
        let ready = ServerMessage::RelayReady {
            version: codec::pack_version(0, 4, 0),
        };
        let (conv, server) = relay_fake(current_version(), Some(ready), &RUN_WAIT).await;
        let mut conv = conv.expect("relayed");
        // The remote server's version decides, as over ssh.
        let e = conv.handshake().await.unwrap_err();
        assert!(matches!(e, ExchangeError::TooOld(_)));
        let message = conv.fail(e).await;
        assert_eq!(
            message,
            "the server at build (me@build.example) is loomtty 0.4.0; runs wait needs 0.5.0 or newer"
        );
        let seen = server.await.unwrap();
        assert!(matches!(&seen[..], [ClientMessage::RelayOpen { .. }]));
    }

    #[tokio::test]
    async fn the_pool_is_skipped_for_an_old_local_server_or_an_error() {
        // 0.4.0 does not know RelayOpen: nothing is sent after the hello.
        let (conv, server) = relay_fake(codec::pack_version(0, 4, 0), None, &RUN).await;
        assert!(conv.is_none());
        assert!(server.await.unwrap().is_empty());

        let refused = ServerMessage::Error {
            message: "relay: all 8 pooled connections to me@build.example are in use".into(),
        };
        let (conv, server) = relay_fake(current_version(), Some(refused), &RUN).await;
        assert!(conv.is_none());
        assert_eq!(server.await.unwrap().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_local_server_that_does_not_answer_is_given_up_on() {
        // No hello: given up after the short limit.
        let started = tokio::time::Instant::now();
        let (conv, server) = relay_fake_with(None, None, &RUN).await;
        assert!(conv.is_none());
        let waited = started.elapsed();
        assert!(
            waited >= LOCAL_HELLO_LIMIT && waited < Duration::from_secs(3),
            "{waited:?}"
        );
        assert!(server.await.unwrap().is_empty());

        // A hello but no answer to RelayOpen: the long limit.
        let started = tokio::time::Instant::now();
        let (conv, server) = relay_fake(current_version(), None, &RUN).await;
        assert!(conv.is_none());
        let waited = started.elapsed();
        assert!(
            waited >= RELAY_OPEN_LIMIT && waited < Duration::from_secs(26),
            "{waited:?}"
        );
        assert!(matches!(
            &server.await.unwrap()[..],
            [ClientMessage::RelayOpen { .. }]
        ));
    }
}
