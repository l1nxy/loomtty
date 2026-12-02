use bytes::Bytes;
use loom_protocol::codec;
use loom_protocol::message::*;
use loom_protocol::transport;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::io::{AsyncWriteExt, BufWriter};
use tokio::sync::{Mutex, mpsc};
use tokio::time::Instant;

use super::client::{CLIENT_CHANNEL_FRAMES, ClientState, FlowCounters, StallTracker};
use super::damage::DamageAccumulator;
use super::relay;
use super::server::{Server, ServerResponse};

const CONTROL_SESSION: &str = "__control__";
/// Handshake sentinel: "attach me to whatever session makes sense"
/// (most-recently-attached, else a fresh one). Resolved server-side so
/// clients that can't run the desktop's pre-handshake session-picking
/// (notably the browser) still get bare-`loomtty` behavior. The real
/// name is reported back via `SessionSwitched` once resolved.
const AUTO_SESSION: &str = "__auto__";
/// How long the frames a relay left queued get to reach the client.
const RELAY_DRAIN: std::time::Duration = std::time::Duration::from_secs(5);

/// Perform graceful shutdown: save all sessions, notify all clients, remove socket.
/// Idempotent — safe to call multiple times (second call is a no-op).
pub(crate) async fn graceful_shutdown(state: &Arc<Mutex<Server>>) {
    let mut s = state.lock().await;
    if s.shut_down {
        return;
    }
    s.shut_down = true;
    // Active runs end here: their logs are flushed and their records
    // finished, so nothing is left for the next start to repair.
    s.shutdown_runs();
    // Detect agents and save all sessions
    let restore_agents = s.session_config.restore_agents;
    for session in s.sessions.values_mut() {
        if session.ephemeral {
            continue;
        }
        if restore_agents {
            session.detect_agents();
        }
        let _ = session.save_session();
    }
    log::info!("shutting down gracefully");

    // Send shutdown to all clients
    if let Some(frame) = codec::frame_server_msg(&ServerMessage::ServerShutdown) {
        let frame = Bytes::from(frame);
        for client in s.clients.values() {
            if client.try_send_frame(frame.clone()).is_err() {
                log::warn!("failed to send shutdown to client {}", client.id);
            }
        }
    }
    let hub = s.kcp_hub.clone();
    drop(s);
    // KCP sessions get a short flush window for the ServerShutdown frame,
    // then an explicit CLOSE so clients do not wait for the liveness timeout.
    if let Some(hub) = hub {
        hub.close_all(std::time::Duration::from_millis(1200)).await;
    }
    let _ = std::fs::remove_file(transport::server_socket_path());
}

/// Ensures client is removed from server state. Safe to call multiple times.
pub(crate) async fn cleanup_client(state: &Arc<Mutex<Server>>, client_id: u64) {
    let mut s = state.lock().await;
    if s.remove_client(client_id) {
        log::info!("client {client_id} disconnected");
    }
    // Drop any `run-command --wait` registrations this client owned, so a
    // never-exiting command doesn't leak a pending entry forever.
    s.pending_pane_waits
        .retain(|_, &mut waiter| waiter != client_id);
}

/// Result of an `LKCP` upgrade request on a remote stream.
enum UpgradeOutcome {
    /// The client selected the UDP path: serve it over this KCP stream.
    Kcp(loom_kcp::KcpStream),
    /// Continue on the same stream; a ClientHello follows.
    Stream,
    /// Protocol error or timeout: close the connection.
    Close,
}

/// Handle a connection accepted on the remote (SSH-tunnel) TCP listener.
///
/// The first four bytes decide the path: `LOOM` is an ordinary ClientHello
/// (chained back in front of the stream for `handle_client`), `LKCP` is a
/// request to move the data path to UDP. Only this listener accepts
/// upgrades; the local socket/pipe and the web gateway never do.
pub(crate) async fn handle_remote_stream<R, W>(
    mut reader: R,
    mut writer: W,
    hub: Option<Arc<loom_kcp::UdpHub>>,
    state: Arc<Mutex<Server>>,
    client_shutdown: Arc<tokio::sync::Notify>,
    input_notify: Arc<tokio::sync::Notify>,
) where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    use tokio::io::AsyncReadExt;
    let mut magic = [0u8; 4];
    match tokio::time::timeout(loom_kcp::HANDSHAKE_GRACE, reader.read_exact(&mut magic)).await {
        Ok(Ok(_)) => {}
        _ => return,
    }
    if magic == loom_kcp::bootstrap::MAGIC {
        match serve_upgrade(&mut reader, &mut writer, hub.as_ref()).await {
            UpgradeOutcome::Kcp(stream) => {
                // The SSH tunnel carries nothing further; the client closes it.
                drop(reader);
                drop(writer);
                let (r, w) = tokio::io::split(stream.io);
                handle_client(r, w, state, client_shutdown, input_notify).await;
            }
            UpgradeOutcome::Stream => {
                handle_client(reader, writer, state, client_shutdown, input_notify).await;
            }
            UpgradeOutcome::Close => {}
        }
        return;
    }
    let chained = std::io::Cursor::new(magic).chain(reader);
    handle_client(chained, writer, state, client_shutdown, input_notify).await;
}

/// Serve one upgrade request (its magic already consumed). Any refusal is
/// answered and the stream continues with the normal handshake.
async fn serve_upgrade<R, W>(
    reader: &mut R,
    writer: &mut W,
    hub: Option<&Arc<loom_kcp::UdpHub>>,
) -> UpgradeOutcome
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    use loom_kcp::bootstrap::{self, RequestRead, SELECT_KCP, SELECT_STREAM};
    use loom_kcp::{Status, UpgradeReply};
    use tokio::io::AsyncReadExt;

    let request = match tokio::time::timeout(
        loom_kcp::HANDSHAKE_GRACE,
        bootstrap::read_request_after_magic(reader),
    )
    .await
    {
        Ok(Ok(RequestRead::Request(r))) => r,
        Ok(Ok(RequestRead::UnsupportedVersion(v))) => {
            log::info!("kcp upgrade: unsupported request version {v}, staying on stream");
            let refused = UpgradeReply::Refused(Status::UnsupportedVersion);
            return match bootstrap::write_reply(writer, &refused).await {
                Ok(()) => UpgradeOutcome::Stream,
                Err(_) => UpgradeOutcome::Close,
            };
        }
        Ok(Err(e)) => {
            log::debug!("kcp upgrade: bad request: {e}");
            return UpgradeOutcome::Close;
        }
        Err(_) => return UpgradeOutcome::Close,
    };
    let Some(hub) = hub else {
        log::info!("kcp upgrade requested but [remote.kcp] is disabled; staying on stream");
        return refuse(writer, Status::Disabled).await;
    };
    let pending = match hub.create_session(&request.candidates) {
        Ok(p) => p,
        Err(status) => {
            log::warn!("kcp upgrade refused: {status:?}");
            return refuse(writer, status).await;
        }
    };
    if bootstrap::write_reply(writer, &pending.reply())
        .await
        .is_err()
    {
        return UpgradeOutcome::Close;
    }
    let mut select = [0u8; 1];
    match tokio::time::timeout(loom_kcp::HANDSHAKE_GRACE, reader.read_exact(&mut select)).await {
        Ok(Ok(_)) if select[0] == SELECT_KCP => {
            log::info!(
                "kcp session {:016x}: client selected UDP",
                pending.session_id()
            );
            UpgradeOutcome::Kcp(pending.activate())
        }
        Ok(Ok(_)) if select[0] == SELECT_STREAM => {
            log::info!(
                "kcp session {:016x}: client stayed on the SSH stream",
                pending.session_id()
            );
            pending.discard();
            UpgradeOutcome::Stream
        }
        _ => {
            log::info!(
                "kcp session {:016x}: no valid Select, closing",
                pending.session_id()
            );
            pending.discard();
            UpgradeOutcome::Close
        }
    }
}

/// Answer an upgrade request with a refusal; the stream then continues
/// with the normal handshake.
async fn refuse<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    status: loom_kcp::Status,
) -> UpgradeOutcome {
    let reply = loom_kcp::UpgradeReply::Refused(status);
    match loom_kcp::bootstrap::write_reply(writer, &reply).await {
        Ok(()) => UpgradeOutcome::Stream,
        Err(_) => UpgradeOutcome::Close,
    }
}

/// Handle a single client connection (handshake, reader loop, writer task).
pub(crate) async fn handle_client<R, W>(
    reader: R,
    writer: W,
    state: Arc<Mutex<Server>>,
    client_shutdown: Arc<tokio::sync::Notify>,
    input_notify: Arc<tokio::sync::Notify>,
) where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    serve_client(reader, writer, state, client_shutdown, input_notify, None).await;
}

/// [`handle_client`] for the local socket / pipe, whose control clients
/// may borrow a connection from `pool` (`RelayOpen`).
pub(crate) async fn handle_local_client<R, W>(
    reader: R,
    writer: W,
    state: Arc<Mutex<Server>>,
    client_shutdown: Arc<tokio::sync::Notify>,
    input_notify: Arc<tokio::sync::Notify>,
    pool: relay::Pool,
) where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    serve_client(
        reader,
        writer,
        state,
        client_shutdown,
        input_notify,
        Some(pool),
    )
    .await;
}

async fn serve_client<R, W>(
    reader: R,
    writer: W,
    state: Arc<Mutex<Server>>,
    client_shutdown: Arc<tokio::sync::Notify>,
    input_notify: Arc<tokio::sync::Notify>,
    pool: Option<relay::Pool>,
) where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let mut reader = tokio::io::BufReader::new(reader);
    let mut writer = BufWriter::new(writer);

    // Read ClientHello (version + viewport + session name)
    let (hello, peer_version) = match codec::read_client_hello_version(&mut reader).await {
        Ok((codec::VersionCompat::Exact(v), h, version)) => {
            log::info!("client handshake ok (v{v}), session={}", h.session_name);
            (h, version)
        }
        Ok((codec::VersionCompat::PatchMismatch { peer, local }, h, version)) => {
            log::warn!("client version {peer} differs from server {local} (patch mismatch)");
            (h, version)
        }
        Ok((codec::VersionCompat::MinorMismatch { peer, local }, h, version)) => {
            log::warn!(
                "client version {peer} differs from server {local} (minor mismatch, may be unstable)"
            );
            (h, version)
        }
        Err(e) => {
            log::debug!("client hello rejected: {e}");
            return;
        }
    };

    let mut requested_session = hello.session_name.clone();
    log::info!("client requested session: {}", requested_session);

    // Validate session name (allow __control__ for CLI commands, and the
    // __auto__ sentinel which is resolved to a real name below). Both are
    // `__`-prefixed and would otherwise be rejected by `validate_name`.
    let is_control = requested_session == CONTROL_SESSION;
    let is_auto = requested_session == AUTO_SESSION;
    if !is_control && !is_auto && loom_session::names::validate_name(&requested_session).is_err() {
        log::error!("invalid session name from client: {:?}", requested_session);
        return;
    }

    let client_viewport_w = hello.width as f32;
    let client_viewport_h = hello.height as f32;
    let client_cell_w = hello.cell_width;
    let client_cell_h = hello.cell_height;

    // Send ServerHello
    if let Err(e) = codec::write_server_hello(&mut writer).await {
        log::error!("failed to send server hello: {e}");
        return;
    }

    // Register client and get/create session
    let (tx, mut rx) = mpsc::channel::<Bytes>(CLIENT_CHANNEL_FRAMES);
    let flow = FlowCounters::default();
    let client_id;
    let initial_frames: Vec<Vec<u8>>;
    {
        let mut s = state.lock().await;
        client_id = s.next_client_id;
        s.next_client_id += 1;

        // Resolve the __auto__ sentinel to a concrete session before it's
        // used as a key anywhere below. The client is told the real name
        // via the SessionSwitched frame prepended to the initial sync.
        if is_auto {
            requested_session = s.resolve_auto_session();
            log::info!("auto-attach resolved to session: {}", requested_session);
        }

        // Register client with session affinity
        s.clients.insert(
            client_id,
            ClientState {
                id: client_id,
                tx: tx.clone(),
                damage: HashMap::new(),
                last_acked_generation: 0,
                max_input_seq: HashMap::new(),
                received_input_seq: HashMap::new(),
                history_sent: HashMap::new(),
                send_failures: 0,
                cell_width: client_cell_w,
                cell_height: client_cell_h,
                viewport_width: client_viewport_w,
                viewport_height: client_viewport_h,
                session_name: requested_session.clone(),
                last_sent_cursor: HashMap::new(),
                flow: flow.clone(),
                stall: StallTracker::default(),
                flow_acked: None,
                peer_version,
            },
        );

        // Cancel any pending idle shutdown (real clients only — control/probe
        // clients should not prevent the server from winding down).
        if !is_control {
            s.idle_deadline = None;
        }

        // Skip session creation for control clients (CLI commands)
        if !is_control {
            let session = s.get_or_create_session(&requested_session);
            session.last_attached = Instant::now();
        }

        // Temporarily remove session to avoid borrow conflicts
        let session_opt = s.sessions.remove(&requested_session);

        if let Some(ref session) = session_opt {
            // Mark all session panes for full sync for this client
            let pane_keys: Vec<u64> = session.panes.keys().copied().collect();
            if let Some(client) = s.clients.get_mut(&client_id) {
                for pane_id in &pane_keys {
                    let mut acc = DamageAccumulator::default();
                    acc.mark_full();
                    client.damage.insert(*pane_id, acc);
                }
            }
        }

        // Recompute effective viewport and build initial sync frames
        let mut frames = Vec::new();
        if let Some(mut session) = session_opt {
            session.resize_all_panes(&mut s.clients);

            log::info!(
                "client {client_id} connected to session '{}'",
                requested_session
            );

            // For auto-attach, tell the client the real session name up
            // front (before any pane paints) so it can pin its replay
            // ClientHello and update its URL. SessionSwitched is the same
            // message the live `SwitchSession` path uses, so the client
            // already knows how to handle it.
            if is_auto
                && let Some(frame) = codec::frame_server_msg(&ServerMessage::SessionSwitched {
                    session_name: requested_session.clone(),
                })
            {
                frames.push(frame);
            }

            let (sync_msg, pane_syncs, image_events) = session.build_state_sync();
            if let Some(frame) = codec::frame_server_msg(&sync_msg) {
                frames.push(frame);
            }
            for sync in &pane_syncs {
                if let Some(frame) = codec::frame_prepared_pane_sync(sync) {
                    frames.push(frame);
                }
            }
            for msg in &image_events {
                if let Some(frame) = codec::frame_server_msg(msg) {
                    frames.push(frame);
                }
            }

            let pane_histories: Vec<(u64, usize)> = session
                .panes
                .iter()
                .map(|(&pid, pane)| {
                    (
                        pid,
                        super::server::Server::history_sent_after_full_sync(pane),
                    )
                })
                .collect();

            if let Some(client) = s.clients.get_mut(&client_id) {
                for acc in client.damage.values_mut() {
                    *acc = DamageAccumulator::default();
                }
                for (pane_id, history) in pane_histories {
                    client.history_sent.insert(pane_id, history);
                }
            }

            s.sessions.insert(requested_session.clone(), session);
        } else {
            log::info!("control client {client_id} connected (no session)");
        }

        initial_frames = frames;
    } // lock dropped here

    // Flush ServerHello (still buffered in BufWriter) before handing off to writer task.
    // Without this, control clients (no initial frames) never receive the hello.
    if let Err(e) = writer.flush().await {
        log::error!("failed to flush server hello: {e}");
        cleanup_client(&state, client_id).await;
        return;
    }

    // Send frames without holding the lock
    for frame in initial_frames {
        // Counted like every other frame so the writer's accounting balances.
        flow.queued
            .fetch_add(frame.len(), std::sync::atomic::Ordering::AcqRel);
        let len = frame.len();
        if tx.send(Bytes::from(frame)).await.is_err() {
            flow.queued
                .fetch_sub(len, std::sync::atomic::Ordering::AcqRel);
        }
    }
    // Drop original sender — only the clone in ClientState should keep the
    // channel alive.  When the tick loop removes this client from s.clients,
    // the last sender is dropped, rx.recv() returns None, the writer exits,
    // and the socket closes so the client-side reader detects EOF.
    drop(tx);

    // Spawn writer task — batch multiple pending frames before flushing
    // to reduce syscall overhead on high-throughput output. Every flushed
    // batch is accounted in `flow`; when a congested client drains below
    // the low-water mark the tick loop is woken to send the coalesced state.
    let writer_flow = flow.clone();
    let writer_notify = input_notify.clone();
    let mut write_handle = tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            let mut batch = frame.len();
            if writer.write_all(&frame).await.is_err() {
                break;
            }
            // Drain any additional frames that are already queued
            while let Ok(frame) = rx.try_recv() {
                batch += frame.len();
                if writer.write_all(&frame).await.is_err() {
                    return;
                }
            }
            // Single flush for the entire batch
            if writer.flush().await.is_err() {
                break;
            }
            if writer_flow.on_flushed(batch) {
                writer_notify.notify_one();
            }
        }
    });

    // Reader loop with guaranteed cleanup on panic or error. It returns
    // true after a relay, whose last frames may still be queued.
    let relayed = std::panic::AssertUnwindSafe(async {
        loop {
            match codec::read_frame(&mut reader).await {
                Ok(codec::Frame::ClientMsg(ClientMessage::RelayOpen {
                    host,
                    port,
                    ssh_port,
                })) if is_control && pool.is_some() => {
                    let sink = {
                        let s = state.lock().await;
                        let Some(client) = s.clients.get(&client_id) else {
                            return false;
                        };
                        relay::ClientSink {
                            tx: client.tx.clone(),
                            flow: client.flow.clone(),
                        }
                    };
                    let target = relay::RelayTarget {
                        host,
                        port,
                        ssh_port,
                    };
                    let pool = pool.as_ref().expect("checked");
                    relay::serve(pool, target, &mut reader, sink).await;
                    // The connection was only for the relay.
                    return true;
                }
                Ok(codec::Frame::ClientMsg(ClientMessage::FlowAck { received })) => {
                    let mut s = state.lock().await;
                    if let Some(client) = s.clients.get_mut(&client_id) {
                        client.flow_acked = Some(client.flow_acked.unwrap_or(0).max(received));
                        if !client.is_congested()
                            && client
                                .flow
                                .resume_wanted
                                .swap(false, std::sync::atomic::Ordering::SeqCst)
                        {
                            input_notify.notify_one();
                        }
                    }
                }
                Ok(codec::Frame::ClientMsg(msg)) => {
                    let is_input = matches!(msg, ClientMessage::Input { .. });
                    let mut s = state.lock().await;
                    let responses = s.handle_message(msg, client_id);
                    if is_input {
                        input_notify.notify_one();
                    }

                    for resp in responses {
                        match resp {
                            ServerResponse::BroadcastToSession(session_name, server_msg) => {
                                s.broadcast_to_session(&session_name, &server_msg);
                            }
                            ServerResponse::SendToClient(cid, server_msg) => {
                                s.send_to_client(cid, &server_msg);
                            }
                            ServerResponse::SendFullPaneSync(cid, sync) => {
                                s.send_full_pane_sync(cid, &sync);
                            }
                            ServerResponse::RemoveClient(cid) => {
                                s.remove_client(cid);
                                log::info!("client {cid} detached");
                                if cid == client_id {
                                    return false;
                                }
                            }
                            ServerResponse::StartPeerWaitTimer {
                                name,
                                token,
                                deadline,
                            } => {
                                super::server::spawn_peer_wait_timer(&state, name, token, deadline);
                            }
                            ServerResponse::ShutdownServer => {
                                drop(s);
                                graceful_shutdown(&state).await;
                                client_shutdown.notify_one();
                                return false;
                            }
                        }
                    }
                    if is_input {
                        input_notify.notify_one();
                    }
                }
                Ok(_) => {
                    log::warn!("unexpected frame type from client {client_id}");
                }
                Err(e) => {
                    if e.kind() != std::io::ErrorKind::UnexpectedEof {
                        log::warn!("client {client_id} read error: {e}");
                    }
                    break false;
                }
            }
        }
    })
    .await;

    // Cleanup always runs
    cleanup_client(&state, client_id).await;
    if relayed {
        // Every sender is gone now: the writer ends once the relayed frames
        // still queued are written.
        let _ = tokio::time::timeout(RELAY_DRAIN, &mut write_handle).await;
    }
    write_handle.abort();
}
