//! The connection `loomtty peer` uses: one request, one reply, to the
//! local server (Unix socket / Windows named pipe) or to a saved remote
//! host through `ssh -W 127.0.0.1:<port>`.
//!
//! Deliberately separate from `control.rs`: peer needs the server's
//! numeric version (to refuse servers older than 0.3.0), retries a busy
//! Windows pipe, and must tell "the connection dropped before the reply"
//! apart from a server error.

use crate::connection::{SshTunnel, classify_ssh_stderr};
use loom_protocol::codec;
use loom_protocol::message::{ClientMessage, ServerMessage};
use std::io;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// How long to keep retrying a busy local pipe (Windows) before giving up.
#[cfg(windows)]
const PIPE_BUSY_RETRY: Duration = Duration::from_secs(1);

/// ssh options for a peer request: never prompt (an agent cannot answer),
/// fail fast on an unreachable host, and accept a first-seen host key the
/// same way `loomtty remote`'s probe does.
const SSH_OPTS: &[&str] = &[
    "-o",
    "BatchMode=yes",
    "-o",
    "ConnectTimeout=10",
    "-o",
    "StrictHostKeyChecking=accept-new",
];

/// Where a peer request goes.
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
    /// The server is older than `MIN_PEER_VERSION` (its packed version).
    TooOld(u32),
    /// The connection closed after a good handshake, before the reply.
    ClosedBeforeReply,
    /// Any other I/O failure after the handshake.
    Io(io::Error),
    /// No reply within the given time.
    TimedOut(Duration),
    /// ssh reported a fatal error on stderr (see [`ssh_gave_up`]).
    SshGaveUp,
}

/// Send `msg` to `target` and return the server's reply: a `Peer*` reply
/// or `ServerMessage::Error`. `deadline` bounds the whole exchange
/// (`None` = wait as long as it takes, for `recv --wait`).
pub(crate) fn request(
    target: &Target,
    msg: &ClientMessage,
    deadline: Option<Duration>,
) -> Result<ServerMessage, String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("cannot start the I/O runtime: {e}"))?;
    rt.block_on(async {
        match target {
            Target::Local => request_local(msg, deadline).await,
            Target::Ssh(t) => request_ssh(t, msg, deadline).await,
        }
    })
}

async fn request_local(
    msg: &ClientMessage,
    deadline: Option<Duration>,
) -> Result<ServerMessage, String> {
    let stream = connect_local().await?;
    let (reader, writer) = tokio::io::split(stream);
    let mut reader = tokio::io::BufReader::new(reader);
    let mut writer = tokio::io::BufWriter::new(writer);
    exchange_within(&mut reader, &mut writer, msg, deadline)
        .await
        .map_err(|e| describe_local_error(&e))
}

async fn request_ssh(
    target: &SshTarget,
    msg: &ClientMessage,
    deadline: Option<Duration>,
) -> Result<ServerMessage, String> {
    crate::remote_validate::validate_fields(&target.host, target.port, target.ssh_port)
        .map_err(|e| format!("invalid [[remote.hosts]] entry {:?}: {e}", target.name))?;
    let mut tunnel = SshTunnel::spawn(&target.host, target.port, target.ssh_port, SSH_OPTS)
        .await
        .map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                "ssh binary not found in PATH".to_string()
            } else {
                format!("failed to launch ssh: {e}")
            }
        })?;
    let (stdin, stdout) = tunnel.take_stdio();
    let mut reader = tokio::io::BufReader::new(stdout);
    let mut writer = tokio::io::BufWriter::new(stdin);
    let outcome = tokio::select! {
        result = exchange_within(&mut reader, &mut writer, msg, deadline) => result,
        () = wait_for_ssh_to_give_up(&tunnel) => Err(ExchangeError::SshGaveUp),
    };
    drop(reader);
    drop(writer);
    // The reply (if any) is fully read, so killing ssh loses nothing.
    let (_status, stderr) = tunnel.shutdown().await;
    outcome.map_err(|e| describe_ssh_error(&e, target, &stderr))
}

/// Resolve once ssh's stderr shows a fatal error. Win32-OpenSSH's ssh.exe
/// does not exit after one while its stdin pipe is open, so its stdout
/// never reaches EOF and the exchange alone would wait for the deadline.
async fn wait_for_ssh_to_give_up(tunnel: &SshTunnel) {
    loop {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if ssh_gave_up(&tunnel.stderr_so_far()) {
            // Let the rest of the error (ssh writes it line by line) arrive.
            tokio::time::sleep(Duration::from_millis(200)).await;
            return;
        }
    }
}

/// Whether ssh's stderr contains a line ssh prints only when it gives up.
/// Warnings that ssh survives (e.g. `Load key "...": Permission denied`)
/// do not count.
pub(crate) fn ssh_gave_up(stderr: &str) -> bool {
    stderr.lines().any(|line| {
        let l = line.trim().to_ascii_lowercase();
        l.contains("stdio forwarding failed")
            || l.contains("administratively prohibited")
            || l.contains(": permission denied (")
            || l.contains("could not resolve hostname")
            || l.contains("host key verification failed")
            || l.starts_with("ssh: connect to host")
            || l.starts_with("banner exchange:")
            || l.starts_with("kex_exchange_identification:")
            || l.starts_with("connection closed by")
            || l.starts_with("connection reset by")
    })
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
async fn exchange_within<R, W>(
    reader: &mut R,
    writer: &mut W,
    msg: &ClientMessage,
    deadline: Option<Duration>,
) -> Result<ServerMessage, ExchangeError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    match deadline {
        Some(limit) => tokio::time::timeout(limit, exchange(reader, writer, msg))
            .await
            .unwrap_or(Err(ExchangeError::TimedOut(limit))),
        None => exchange(reader, writer, msg).await,
    }
}

/// Handshake as a `__control__` client, check the server is new enough,
/// send `msg` and wait for its reply. Frames that are not a peer reply
/// (data frames, unrelated or undecodable control messages) are skipped;
/// a peer reply that does not decode is an error. A too-old server gets
/// nothing beyond the hello.
pub(crate) async fn exchange<R, W>(
    reader: &mut R,
    writer: &mut W,
    msg: &ClientMessage,
) -> Result<ServerMessage, ExchangeError>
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
    if version < codec::MIN_PEER_VERSION {
        return Err(ExchangeError::TooOld(version));
    }
    codec::encode_client_msg(writer, msg)
        .await
        .map_err(after_handshake)?;
    writer.flush().await.map_err(after_handshake)?;
    loop {
        match read_server_msg(reader).await {
            Ok(Some(reply)) if is_peer_reply(&reply) => return Ok(reply),
            Ok(_) => continue,
            Err(e) => return Err(after_handshake(e)),
        }
    }
}

/// Read one frame. Returns `None` for frames that are not a server
/// message and for a server message this build cannot decode (a message
/// type added by a newer server, which may send it to every client): its
/// payload was read in full, so the stream stays in sync and the wait
/// goes on. A bad header or an I/O error is returned, and so is a peer
/// reply that does not decode: skipping it would leave `recv --wait`
/// waiting forever for a reply that already came.
async fn read_server_msg<R: AsyncRead + Unpin>(
    reader: &mut R,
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
    match rmp_serde::from_slice(&payload) {
        Ok(msg) => Ok(Some(msg)),
        Err(e) => match variant_name(&payload) {
            Some(name) if PEER_REPLY_NAMES.contains(&name) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "cannot decode the server's {name} reply ({e}); \
                     the server is probably a newer loomtty version"
                ),
            )),
            _ => Ok(None),
        },
    }
}

/// The wire names of the messages [`is_peer_reply`] accepts.
const PEER_REPLY_NAMES: &[&str] = &[
    "PeerSendResult",
    "PeerMessages",
    "PeerListReply",
    "PeerLogReply",
    "Error",
];

/// The variant name of an encoded `ServerMessage`, without decoding the
/// rest. rmp-serde writes a unit variant as its name (a string) and any
/// other variant as a one-entry map keyed by its name.
fn variant_name(payload: &[u8]) -> Option<&str> {
    let (&marker, rest) = payload.split_first()?;
    let rest = match marker {
        // fixmap with one entry
        0x81 => rest,
        // map16 / map32 with one entry
        0xde if rest.get(..2)? == [0, 1] => &rest[2..],
        0xdf if rest.get(..4)? == [0, 0, 0, 1] => &rest[4..],
        _ => payload,
    };
    msgpack_str(rest)
}

/// A MessagePack string (fixstr / str8 / str16 / str32) at the start of
/// `bytes`.
fn msgpack_str(bytes: &[u8]) -> Option<&str> {
    let (&marker, rest) = bytes.split_first()?;
    let (len, rest) = match marker {
        0xa0..=0xbf => (usize::from(marker & 0x1f), rest),
        0xd9 => (usize::from(*rest.first()?), &rest[1..]),
        0xda => {
            let len = u16::from_be_bytes(rest.get(..2)?.try_into().ok()?);
            (usize::from(len), &rest[2..])
        }
        0xdb => {
            let len = u32::from_be_bytes(rest.get(..4)?.try_into().ok()?);
            (usize::try_from(len).ok()?, &rest[4..])
        }
        _ => return None,
    };
    std::str::from_utf8(rest.get(..len)?).ok()
}

fn is_peer_reply(msg: &ServerMessage) -> bool {
    matches!(
        msg,
        ServerMessage::PeerSendResult { .. }
            | ServerMessage::PeerMessages { .. }
            | ServerMessage::PeerListReply { .. }
            | ServerMessage::PeerLogReply { .. }
            | ServerMessage::Error { .. }
    )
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

fn too_old(target: &Target, version: u32) -> String {
    format!(
        "the server {} is loomtty {}; peer needs {} or newer",
        target.describe(),
        codec::unpack_version(version),
        codec::unpack_version(codec::MIN_PEER_VERSION)
    )
}

pub(crate) fn describe_local_error(e: &ExchangeError) -> String {
    match e {
        ExchangeError::Handshake(e) => {
            format!("handshake with the local loomtty-server failed: {e}")
        }
        ExchangeError::TooOld(v) => too_old(&Target::Local, *v),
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
pub(crate) fn describe_ssh_error(e: &ExchangeError, target: &SshTarget, stderr: &str) -> String {
    let where_ = Target::Ssh(target.clone()).describe();
    let ssh_reason = classify_peer_ssh_stderr(stderr, target);
    let last_line = stderr.lines().rev().map(str::trim).find(|l| !l.is_empty());
    match e {
        ExchangeError::TooOld(v) => too_old(&Target::Ssh(target.clone()), *v),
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

/// Classify ssh's stderr for a peer request. On top of the shared
/// classification this recognises the two ways the `-W` forward itself
/// fails after ssh logged in: nothing listens on the remote port, or sshd
/// forbids forwarding.
pub(crate) fn classify_peer_ssh_stderr(stderr: &str, target: &SshTarget) -> Option<String> {
    if stderr.trim().is_empty() {
        return None;
    }
    let lower = stderr.to_ascii_lowercase();
    // Checked before the shared classifier: "open failed: connect failed:
    // Connection refused" is about the remote port, not the ssh port.
    if lower.contains("administratively prohibited") {
        return Some(format!(
            "sshd on {} refuses port forwarding (administratively prohibited); \
             allow it (AllowTcpForwarding) for peer to reach that machine",
            target.name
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
mod tests {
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
            let mut server_hello = Vec::from(*b"LOOM");
            server_hello.extend_from_slice(&server_version.to_le_bytes());
            sw.write_all(&server_hello).await.unwrap();
            sw.flush().await.unwrap();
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
        let result = exchange(&mut cr, &mut cw, &msg).await;
        drop(cr);
        drop(cw);
        let request = server_task.await.unwrap();
        (result, request)
    }

    fn current_version() -> u32 {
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

    fn raw_frame(tag: u8, payload: &[u8]) -> Vec<u8> {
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
        assert_eq!(variant_name(&shutdown), Some("ServerShutdown"));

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
                assert!(is_peer_reply(r));
                let bytes = rmp_serde::to_vec(r).unwrap();
                PEER_REPLY_NAMES
                    .iter()
                    .copied()
                    .find(|&n| variant_name(&bytes) == Some(n))
                    .unwrap_or_else(|| panic!("no name read from {r:?}"))
            })
            .collect();
        assert_eq!(names, PEER_REPLY_NAMES);

        // str8 / str16 names and map16 / map32 headers.
        assert_eq!(variant_name(&[0xd9, 2, b'h', b'i']), Some("hi"));
        assert_eq!(
            variant_name(&[0xde, 0, 1, 0xda, 0, 2, b'h', b'i']),
            Some("hi")
        );
        assert_eq!(
            variant_name(&[0xdf, 0, 0, 0, 1, 0xdb, 0, 0, 0, 2, b'h', b'i']),
            Some("hi")
        );
        // Truncated, not a map of one, not a string.
        assert_eq!(variant_name(&[0x81, 0xa5, b'E']), None);
        assert_eq!(variant_name(&[0x82, 0xa1, b'a']), None);
        assert_eq!(variant_name(&[0xde, 0]), None);
        assert_eq!(variant_name(&[0x93]), None);
        assert_eq!(variant_name(&[]), None);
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
            describe_local_error(&ExchangeError::TooOld(codec::pack_version(0, 2, 1))),
            "the server on this machine is loomtty 0.2.1; peer needs 0.3.0 or newer"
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
        let result = exchange(&mut cr, &mut cw, &ClientMessage::PeerList).await;
        assert!(matches!(result, Err(ExchangeError::Handshake(_))));
    }

    #[tokio::test]
    async fn deadline_turns_a_silent_server_into_a_timeout() {
        let (client, _server) = tokio::io::duplex(1024);
        let (mut cr, mut cw) = tokio::io::split(client);
        let result = exchange_within(
            &mut cr,
            &mut cw,
            &ClientMessage::PeerList,
            Some(Duration::from_millis(50)),
        )
        .await;
        assert!(matches!(result, Err(ExchangeError::TimedOut(_))));
    }

    #[test]
    fn reply_filter_accepts_only_peer_replies_and_errors() {
        assert!(is_peer_reply(&ServerMessage::PeerMessages {
            messages: vec![],
            remaining: 0,
            reason: PeerRecvReason::Empty,
        }));
        assert!(is_peer_reply(&ServerMessage::Error {
            message: String::new()
        }));
        assert!(!is_peer_reply(&ServerMessage::ServerShutdown));
    }

    #[test]
    fn ssh_forward_failures_are_recognised() {
        let t = ssh_target();
        let refused = "channel 0: open failed: connect failed: Connection refused\r\n\
                       stdio forwarding failed\r\n";
        let msg = classify_peer_ssh_stderr(refused, &t).unwrap();
        assert!(
            msg.contains("nothing listens on its 127.0.0.1:7890"),
            "{msg}"
        );
        assert!(msg.contains("[remote] enabled = true"), "{msg}");

        let prohibited = "channel 0: open failed: administratively prohibited: open failed\n\
                          stdio forwarding failed\n";
        let msg = classify_peer_ssh_stderr(prohibited, &t).unwrap();
        assert!(msg.contains("refuses port forwarding"), "{msg}");

        let auth = "me@build.example: Permission denied (publickey).\n";
        let msg = classify_peer_ssh_stderr(auth, &t).unwrap();
        assert!(
            msg.starts_with("ssh to build failed: permission denied"),
            "{msg}"
        );

        assert!(classify_peer_ssh_stderr("", &t).is_none());
        assert!(classify_peer_ssh_stderr("some banner\n", &t).is_none());
    }

    #[test]
    fn fatal_ssh_errors_are_told_apart_from_warnings() {
        for fatal in [
            "banner exchange: Connection to UNKNOWN port -1: Connection refused\r\n",
            "nobody@127.0.0.1: Permission denied (publickey,password).\n",
            "ssh: connect to host build.example port 22: Connection timed out\n",
            "ssh: Could not resolve hostname nope: Name or service not known\n",
            "Host key verification failed.\n",
            "channel 0: open failed: connect failed: Connection refused\nstdio forwarding failed\n",
            "kex_exchange_identification: read: Connection reset by peer\n",
        ] {
            assert!(ssh_gave_up(fatal), "{fatal}");
        }
        for survivable in [
            "",
            "Load key \"C:\\\\Users\\\\me/.ssh/id_rsa\": Permission denied\n",
            "Warning: Permanently added 'build.example' (ED25519) to the list of known hosts.\n",
            // "open failed" alone: ssh still prints the final line next.
            "channel 0: open failed: connect failed: Connection refused\n",
        ] {
            assert!(!ssh_gave_up(survivable), "{survivable}");
        }
        assert!(
            describe_ssh_error(
                &ExchangeError::SshGaveUp,
                &ssh_target(),
                "banner exchange: Connection to UNKNOWN port -1: Connection refused"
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
                "debug noise\nkex_exchange_identification: read: reset\n"
            ),
            "ssh to build failed: kex_exchange_identification: read: reset"
        );
        // Win32-OpenSSH's sshd closes a refused forward without a word:
        // a silent EOF before the hello means nothing listens there.
        let msg = describe_ssh_error(&e, &t, "");
        assert!(
            msg.contains("ssh reached build but nothing listens on its 127.0.0.1:7890"),
            "{msg}"
        );
        let garbled = ExchangeError::Handshake(io::Error::new(
            io::ErrorKind::InvalidData,
            "bad server hello",
        ));
        assert!(
            describe_ssh_error(&garbled, &t, "").starts_with("no loomtty-server answered at build")
        );
        assert_eq!(
            describe_ssh_error(&ExchangeError::ClosedBeforeReply, &t, ""),
            CLOSED_BEFORE_REPLY
        );
        assert_eq!(
            describe_ssh_error(&ExchangeError::TooOld(codec::pack_version(0, 2, 0)), &t, ""),
            "the server at build (me@build.example) is loomtty 0.2.0; peer needs 0.3.0 or newer"
        );
    }
}
