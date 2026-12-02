use loom_protocol::codec::PreparedPaneSync;
mod input;
mod ipc;
mod layout;
mod peer;
mod restore;
mod run;
mod run_log;
mod run_pipe;
mod run_tree;
mod session_mgmt;
mod template;

use loom_config::schema::{ColumnSizing, PresetWidth};
use loom_protocol::message::*;
use loom_term::pane::Pane;
use loom_term::pane::TerminalColors;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use super::client::{ClientState, CursorDebounce};
use super::damage::DamageAccumulator;
use super::session::Session;

pub(crate) struct Server {
    pub(crate) sessions: HashMap<String, Session>,
    pub(crate) clients: HashMap<u64, ClientState>,
    pub(crate) next_client_id: u64,
    pub(crate) next_pane_id: u64,
    pub(crate) default_shell: String,
    /// New-pane sizing policy, resolved from `layout.*` config and copied
    /// into each session it spawns.
    pub(crate) column_sizing: ColumnSizing,
    pub(crate) column_gap: f32,
    pub(crate) pane_inset: f32,
    /// True once server has had at least one session. Prevents premature
    /// shutdown on startup before any client has connected.
    pub(crate) had_session: bool,
    /// When set, the server will shut down after this instant if still idle.
    pub(crate) idle_deadline: Option<Instant>,
    /// How long to wait before shutting down after all sessions/clients gone.
    pub(crate) idle_timeout: Duration,
    /// Session restore configuration.
    pub(crate) session_config: loom_config::schema::SessionConfig,
    /// Theme colors for initializing terminal palettes.
    pub(crate) terminal_colors: TerminalColors,
    /// Set to true after `graceful_shutdown` runs. Prevents double-shutdown.
    pub(crate) shut_down: bool,
    /// Callback to wake the tick loop when PTY output is available.
    pub(crate) pty_notify: Option<loom_term::pty::PtyOutputNotify>,
    /// `run-command --wait` requests: maps a spawned pane's id to the
    /// `client_id` awaiting its exit. Fulfilled (and removed) when the pane's
    /// process exits; dropped when the waiting client disconnects.
    pub(crate) pending_pane_waits: HashMap<u64, u64>,
    /// UDP hub for KCP sessions (`[remote.kcp]`), if enabled. Held here so
    /// `graceful_shutdown` can close those sessions explicitly.
    pub(crate) kcp_hub: Option<std::sync::Arc<loom_kcp::UdpHub>>,
    /// Peer mailboxes (`loomtty peer`): `[peer] host`, mail root and the
    /// `recv --wait` table.
    pub(crate) peer: peer::PeerState,
    /// `loomtty run`: active runs, the runs directory and `[run]` config.
    pub(crate) runs: run::RunRegistry,
}

pub(crate) use peer::spawn_peer_wait_timer;
pub(crate) use run::RUN_POLL_INTERVAL;

/// Sent instead of a reply that does not fit in one control frame.
const REPLY_TOO_LARGE: &str = "reply too large for one frame";

const CONTROL_SESSION: &str = "__control__";

/// Internal response type for message handling.
pub(crate) enum ServerResponse {
    BroadcastToSession(String, ServerMessage),
    SendToClient(u64, ServerMessage),
    SendFullPaneSync(u64, PreparedPaneSync),
    RemoveClient(u64),
    ShutdownServer,
    /// Arm the server-side timeout of a `peer recv --wait` registration
    /// (see [`spawn_peer_wait_timer`]). Only the connection reader loop,
    /// which owns the shared state, can act on it.
    StartPeerWaitTimer {
        name: String,
        token: u64,
        deadline: tokio::time::Instant,
    },
}

#[derive(Clone, Copy)]
pub(super) struct ResizeMessage {
    pub width: u32,
    pub height: u32,
    pub cell_width: f32,
    pub cell_height: f32,
}

impl Server {
    pub(crate) fn new(shell: &str, column_gap: f32, terminal_colors: TerminalColors) -> Self {
        Server {
            sessions: HashMap::new(),
            clients: HashMap::new(),
            next_client_id: 1,
            next_pane_id: 1,
            default_shell: shell.to_string(),
            column_sizing: ColumnSizing::Fixed(PresetWidth::Proportion { proportion: 0.5 }),
            column_gap,
            pane_inset: 12.0,
            had_session: false,
            idle_deadline: None,
            idle_timeout: Duration::from_secs(300),
            session_config: loom_config::schema::SessionConfig::default(),
            terminal_colors,
            shut_down: false,
            pty_notify: None,
            pending_pane_waits: HashMap::new(),
            kcp_hub: None,
            peer: peer::PeerState::new(loom_protocol::transport::mail_dir()),
            runs: run::RunRegistry::new(loom_protocol::transport::runs_dir()),
        }
    }

    /// Remove a client from the server, releasing every `peer recv --wait`
    /// and `run --wait` it holds (the runs themselves go on). Every path
    /// that drops a client goes through here. Returns whether the client
    /// was connected.
    pub(crate) fn remove_client(&mut self, client_id: u64) -> bool {
        let removed = self.clients.remove(&client_id).is_some();
        self.release_peer_waits(client_id);
        self.runs.release_waits(client_id);
        removed
    }

    // ── Communication helpers ────────────────────────────────────────

    /// Send a framed control message to a specific client. A reply too
    /// large for one frame is replaced by a short `Error`, so the client is
    /// never left waiting for an answer that was dropped.
    pub(crate) fn send_to_client(&self, client_id: u64, msg: &ServerMessage) {
        let Some(client) = self.clients.get(&client_id) else {
            return;
        };
        let frame = match loom_protocol::codec::frame_server_msg(msg) {
            Some(frame) => frame,
            // Never answer an unframeable Error with another Error.
            None if matches!(msg, ServerMessage::Error { .. }) => {
                log::warn!("dropped an error reply to client {client_id}: does not fit in a frame");
                return;
            }
            None => {
                log::warn!("reply to client {client_id} does not fit in a frame; sending an error");
                let error = ServerMessage::Error {
                    message: REPLY_TOO_LARGE.to_string(),
                };
                let Some(frame) = loom_protocol::codec::frame_server_msg(&error) else {
                    return;
                };
                frame
            }
        };
        if client.try_send_frame(bytes::Bytes::from(frame)).is_err() {
            log::warn!("failed to send to client {client_id}: channel full or closed");
        }
    }

    /// Send a prepared full pane sync. If the client's channel is full the
    /// sync is not lost: the pane is re-marked for a full resync (with
    /// scrollback replace, since the watermark may already have moved), so
    /// the tick loop repaints it once the client drains.
    pub(crate) fn send_full_pane_sync(&mut self, client_id: u64, sync: &PreparedPaneSync) {
        let Some(frame) = loom_protocol::codec::frame_prepared_pane_sync(sync) else {
            return;
        };
        let Some(client) = self.clients.get_mut(&client_id) else {
            return;
        };
        if client.try_send_frame(bytes::Bytes::from(frame)).is_err() {
            log::debug!(
                "full pane sync for pane {} to client {client_id} deferred (channel full)",
                sync.meta.pane_id
            );
            client
                .damage
                .entry(sync.meta.pane_id)
                .or_default()
                .mark_full_with_scrollback_replace();
            client.send_failures += 1;
        }
    }

    /// Dispatch a batch of responses directly onto client sockets. Used by
    /// callers (e.g. the tick loop) that don't live on the request/response
    /// path where `connection.rs` would normally drain them. Panics on
    /// `ShutdownServer` — that variant needs async graceful-shutdown handling
    /// and callers of this helper must not produce it.
    pub(crate) fn dispatch_responses(&mut self, responses: Vec<ServerResponse>) {
        for resp in responses {
            match resp {
                ServerResponse::BroadcastToSession(name, msg) => {
                    self.broadcast_to_session(&name, &msg);
                }
                ServerResponse::SendToClient(cid, msg) => {
                    self.send_to_client(cid, &msg);
                }
                ServerResponse::SendFullPaneSync(cid, sync) => {
                    self.send_full_pane_sync(cid, &sync);
                }
                ServerResponse::RemoveClient(cid) => {
                    self.remove_client(cid);
                }
                ServerResponse::ShutdownServer => {
                    panic!("dispatch_responses cannot handle ShutdownServer");
                }
                ServerResponse::StartPeerWaitTimer { name, .. } => {
                    // Peer requests only arrive on the connection path.
                    log::warn!("peer: wait timer for {name:?} dropped outside a connection");
                }
            }
        }
    }

    /// Broadcast a control message to all clients of a session.
    pub(crate) fn broadcast_to_session(&self, session_name: &str, msg: &ServerMessage) {
        if let Some(frame) = loom_protocol::codec::frame_server_msg(msg) {
            let frame = bytes::Bytes::from(frame);
            for client in self.clients.values() {
                if client.session_name == session_name
                    && client.try_send_frame(frame.clone()).is_err()
                {
                    log::warn!("failed to broadcast to client {}", client.id);
                }
            }
        }
    }

    // ── Borrow-checker workaround ────────────────────────────────────

    /// Temporarily remove a session from the map, call `f` with it and `&mut self.clients`,
    /// then re-insert it. Uses a drop guard to ensure re-insertion even if `f` panics.
    pub(super) fn with_session<F, R>(&mut self, name: &str, f: F) -> Option<R>
    where
        F: FnOnce(&mut Session, &mut HashMap<u64, ClientState>) -> R,
    {
        let session = self.sessions.remove(name)?;

        struct ReinsertGuard<'a> {
            sessions: &'a mut HashMap<String, Session>,
            name: String,
            session: Option<Session>,
        }
        impl<'a> Drop for ReinsertGuard<'a> {
            fn drop(&mut self) {
                if let Some(session) = self.session.take() {
                    self.sessions.insert(self.name.clone(), session);
                }
            }
        }

        let mut guard = ReinsertGuard {
            sessions: &mut self.sessions,
            name: name.to_string(),
            session: Some(session),
        };
        let result = f(guard.session.as_mut().unwrap(), &mut self.clients);
        let session = guard.session.take().unwrap();
        guard.sessions.insert(guard.name.clone(), session);
        std::mem::forget(guard);
        Some(result)
    }

    // ── Layout helpers (used by layout, ipc, template) ──────────────

    /// Common tail for handlers that mutate session layout.
    pub(super) fn layout_changed(
        session: &mut Session,
        clients: &mut HashMap<u64, ClientState>,
        session_name: &str,
        resize: bool,
        responses: &mut Vec<ServerResponse>,
    ) {
        session.mark_session_dirty();
        if resize {
            let _ = session.resize_all_panes(clients);
        }
        responses.push(ServerResponse::BroadcastToSession(
            session_name.to_string(),
            ServerMessage::LayoutUpdate {
                layout: session.layout_state(),
            },
        ));
    }

    pub(super) fn broadcast_layout_update(
        session: &Session,
        session_name: &str,
        responses: &mut Vec<ServerResponse>,
    ) {
        responses.push(ServerResponse::BroadcastToSession(
            session_name.to_string(),
            ServerMessage::LayoutUpdate {
                layout: session.layout_state(),
            },
        ));
    }

    pub(super) fn mark_layout_dirty(
        session: &mut Session,
        session_name: &str,
        responses: &mut Vec<ServerResponse>,
    ) {
        session.mark_session_dirty();
        Self::broadcast_layout_update(session, session_name, responses);
    }

    pub(super) fn history_sent_after_full_sync(pane: &Pane) -> usize {
        if pane.is_alt_screen() {
            0
        } else {
            pane.scrollback_total()
        }
    }

    pub(super) fn visible_scrollback_total(pane: &Pane, last_sent: usize) -> usize {
        if pane.is_alt_screen() {
            last_sent
        } else {
            pane.scrollback_total()
        }
    }

    /// Debounce cursor position+shape across consecutive ticks.
    ///
    /// Inline TUIs like Codex/aider spread a single frame across multiple
    /// PTY drains (async writes), so each tick samples a different
    /// "transient" cursor mid-frame. Without throttling, those transients
    /// leak to the client and the cursor flickers between unrelated
    /// positions each frame.
    ///
    /// Rule: a cursor triple only propagates after **two consecutive
    /// ticks observe the same value** — a frame in flight keeps moving
    /// the cursor and resets the pending value, so transients are
    /// squashed. Once PTY activity quiets for one tick (~16ms at
    /// frame cadence), the cursor settles and emits.
    ///
    /// Cell damage does **not** flush the cursor: Codex's frame pattern
    /// is `hide cursor → write cells → show cursor at final position`,
    /// and the mid-frame `write cells` fragment carries a transient
    /// cursor at the end of the last write. Flushing on cell damage
    /// would re-emit that exact transient.
    ///
    /// Alt-screen TUIs (Neovim, vim, htop, …) bypass the debounce — their
    /// cursor is the authoritative editing position and the cross-tick
    /// fragmentation that motivates the dwell doesn't occur there in
    /// practice. (`hjkl` in vim must remain zero-lag.)
    ///
    /// Returns `(sent_cursor, held)`. `held = true` means a fresher
    /// cursor is pending; the caller must re-mark `cursor_dirty` so the
    /// next tick revisits this pane and commits once the value confirms.
    ///
    /// **Call at most once per tick per `(client_id, pane_id)`.** The
    /// 2-tick dwell relies on consecutive *ticks*, not consecutive calls.
    /// Two same-tick invocations both observe the same cursor (same
    /// alacritty snapshot), and the second would falsely satisfy
    /// `pending == Some(actual)` — leaking a transient that was meant to
    /// be held. If multiple frames in the same tick (e.g. scrollback
    /// FullSync + viewport CellDelta) need the cursor, throttle once and
    /// reuse the returned triple in both.
    pub(super) fn throttle_cursor(
        clients: &mut HashMap<u64, ClientState>,
        client_id: u64,
        pane_id: u64,
        actual: (i16, u16, u8),
        alt_screen: bool,
    ) -> ((i16, u16, u8), bool) {
        let Some(client) = clients.get_mut(&client_id) else {
            return (actual, false);
        };
        if alt_screen {
            // Alt-screen apps re-render on every keystroke; the dwell
            // would freeze cursor/shape during continuous typing.
            client.last_sent_cursor.remove(&pane_id);
            return (actual, false);
        }
        let state = client
            .last_sent_cursor
            .entry(pane_id)
            .or_insert(CursorDebounce {
                sent: actual,
                pending: None,
            });
        if actual == state.sent {
            state.pending = None;
            return (state.sent, false);
        }
        if state.pending == Some(actual) {
            // Same value observed for two consecutive ticks — settled.
            state.sent = actual;
            state.pending = None;
            return (actual, false);
        }
        // First observation of this value (or value changed again
        // while pending). Hold and let the next tick confirm.
        state.pending = Some(actual);
        (state.sent, true)
    }

    /// Notify any `run-command --wait` client waiting on `pane_id` that the
    /// pane went away through an **external** close (user/GUI `close-pane`, or
    /// `kill-session`) rather than a natural process exit — otherwise the CLI
    /// would block forever. The exit code is unknown on this path (`None`).
    /// The natural-exit path is handled in the tick loop instead.
    pub(super) fn fulfill_wait_on_close(
        &mut self,
        pane_id: u64,
        responses: &mut Vec<ServerResponse>,
    ) {
        if let Some(cid) = self.pending_pane_waits.remove(&pane_id) {
            responses.push(ServerResponse::SendToClient(
                cid,
                ServerMessage::PaneClosed {
                    pane_id,
                    exit_code: None,
                },
            ));
        }
    }

    pub(super) fn close_pane_and_sync_layout(
        session: &mut Session,
        clients: &mut HashMap<u64, ClientState>,
        session_name: &str,
        pane_id: u64,
        responses: &mut Vec<ServerResponse>,
    ) {
        session.close_pane(pane_id, clients);
        responses.push(ServerResponse::BroadcastToSession(
            session_name.to_string(),
            ServerMessage::PaneClosed {
                pane_id,
                exit_code: None,
            },
        ));
        Self::layout_changed(session, clients, session_name, true, responses);
    }

    pub(super) fn create_pane_and_sync_layout(
        session: &mut Session,
        clients: &mut HashMap<u64, ClientState>,
        session_name: &str,
        pane_id: u64,
        responses: &mut Vec<ServerResponse>,
    ) {
        session.resize_all_panes(clients);
        session.mark_session_dirty();
        let (cols, rows) = session.pane_grid_dims(pane_id);
        responses.push(ServerResponse::BroadcastToSession(
            session_name.to_string(),
            ServerMessage::PaneCreated {
                pane_id,
                column_idx: session.workspaces.active().active_column_idx,
                cols,
                rows,
            },
        ));
        Self::layout_changed(session, clients, session_name, false, responses);
    }

    // ── Session helpers (used by session_mgmt) ──────────────────────

    fn session_is_control(session_name: &str) -> bool {
        session_name == CONTROL_SESSION
    }

    pub(super) fn refresh_session_attach_time(&mut self, session_name: &str) {
        if Self::session_is_control(session_name) {
            return;
        }
        if let Some(session) = self.sessions.get_mut(session_name) {
            session.last_attached = tokio::time::Instant::now();
        }
    }

    pub(super) fn switch_client_session_affinity(&mut self, client_id: u64, session_name: &str) {
        if let Some(client) = self.clients.get_mut(&client_id) {
            client.session_name = session_name.to_string();
            client.damage.clear();
            client.history_sent.clear();
            client.last_sent_cursor.clear();
            client.last_acked_generation = 0;
            client.send_failures = 0;
        }
    }

    pub(super) fn prepare_full_sync_for_client(
        &mut self,
        client_id: u64,
        session_name: &str,
        responses: &mut Vec<ServerResponse>,
    ) {
        self.with_session(session_name, |session, clients| {
            session.resize_all_panes(clients);

            if let Some(client) = clients.get_mut(&client_id) {
                for &pane_id in session.panes.keys() {
                    let mut acc = DamageAccumulator::default();
                    acc.mark_full();
                    client.damage.insert(pane_id, acc);
                }
            }

            let (sync_msg, pane_syncs, image_events) = session.build_state_sync();

            if let Some(client) = clients.get_mut(&client_id) {
                for (&pid, pane) in &session.panes {
                    client
                        .history_sent
                        .insert(pid, Self::history_sent_after_full_sync(pane));
                }
                for acc in client.damage.values_mut() {
                    *acc = DamageAccumulator::default();
                }
            }

            responses.push(ServerResponse::SendToClient(client_id, sync_msg));
            for sync in pane_syncs {
                responses.push(ServerResponse::SendFullPaneSync(client_id, sync));
            }
            for msg in image_events {
                responses.push(ServerResponse::SendToClient(client_id, msg));
            }
        });
    }

    fn apply_resize_for_client(
        &mut self,
        session_name: &str,
        client_id: u64,
        resize: &ResizeMessage,
        responses: &mut Vec<ServerResponse>,
    ) {
        if let Some(client) = self.clients.get_mut(&client_id) {
            client.cell_width = resize.cell_width;
            client.cell_height = resize.cell_height;
            client.viewport_width = resize.width as f32;
            client.viewport_height = resize.height as f32;
        }
        self.with_session(session_name, |session, clients| {
            if session.resize_all_panes(clients) {
                session.mark_session_dirty();
                Self::broadcast_layout_update(session, session_name, responses);
            }
        });
    }

    // ── Message dispatcher ──────────────────────────────────────────

    pub(crate) fn handle_message(
        &mut self,
        msg: ClientMessage,
        client_id: u64,
    ) -> Vec<ServerResponse> {
        let mut responses = Vec::new();

        let session_name = match self.clients.get(&client_id) {
            Some(client) => client.session_name.clone(),
            None => return responses,
        };

        match msg {
            // Input & terminal I/O
            ClientMessage::Input { .. }
            | ClientMessage::MouseInput { .. }
            | ClientMessage::FocusChange { .. } => {
                self.handle_input(msg, client_id, &session_name, &mut responses);
            }

            // Pane/layout management
            ClientMessage::CreatePane
            | ClientMessage::CreatePaneAt { .. }
            | ClientMessage::SplitDown
            | ClientMessage::NewTileBelow
            | ClientMessage::ClosePane { .. }
            | ClientMessage::FocusLeft
            | ClientMessage::FocusRight
            | ClientMessage::FocusUp
            | ClientMessage::FocusDown
            | ClientMessage::MovePaneLeft
            | ClientMessage::MovePaneRight
            | ClientMessage::MovePaneUp
            | ClientMessage::MovePaneDown
            | ClientMessage::FocusPane { .. }
            | ClientMessage::SetColumnWidth { .. }
            | ClientMessage::AdjustColumnSplit { .. }
            | ClientMessage::EqualizeColumnSplit
            | ClientMessage::SetTileWeights { .. }
            | ClientMessage::AdjustColumnSplitAt { .. }
            | ClientMessage::ConsumeIntoColumn
            | ClientMessage::ExpelFromColumn => {
                self.handle_layout(msg, client_id, &session_name, &mut responses);
            }

            // Session management
            ClientMessage::Resize { .. }
            | ClientMessage::SwitchWorkspace { .. }
            | ClientMessage::ListSessions { .. }
            | ClientMessage::KillSession { .. }
            | ClientMessage::SwitchSession { .. } => {
                self.handle_session(msg, client_id, &session_name, &mut responses);
            }

            // IPC commands (from __control__ clients)
            ClientMessage::SendKeys { .. }
            | ClientMessage::GetSessionInfo { .. }
            | ClientMessage::ListPanes { .. }
            | ClientMessage::FocusPaneById { .. }
            | ClientMessage::ClosePaneById { .. }
            | ClientMessage::CreatePaneIn { .. }
            | ClientMessage::RunCommand { .. }
            | ClientMessage::GetLayout { .. }
            | ClientMessage::CapturePane { .. }
            | ClientMessage::ListPrompts { .. }
            | ClientMessage::JumpToPrompt { .. } => {
                self.handle_ipc(msg, client_id, &mut responses);
            }

            // Peer mailboxes (from `loomtty peer` control clients)
            ClientMessage::PeerSend { .. }
            | ClientMessage::PeerRecv { .. }
            | ClientMessage::PeerList
            | ClientMessage::PeerLog { .. } => {
                self.handle_peer(msg, client_id, &mut responses);
            }

            // Runs (from `loomtty run` / `loomtty runs` control clients)
            ClientMessage::RunStart { .. }
            | ClientMessage::RunQuery { .. }
            | ClientMessage::RunLogRead { .. }
            | ClientMessage::RunStop { .. }
            | ClientMessage::RunWait { .. }
            | ClientMessage::RunPipeRead { .. } => {
                self.handle_run(msg, client_id, &mut responses);
            }

            // Templates
            ClientMessage::ListTemplates
            | ClientMessage::SaveTemplate { .. }
            | ClientMessage::ApplyTemplate { .. } => {
                self.handle_template(msg, client_id, &session_name, &mut responses);
            }

            // Lifecycle (trivial, inline)
            ClientMessage::Attach => {}
            ClientMessage::Detach => {
                responses.push(ServerResponse::RemoveClient(client_id));
            }
            ClientMessage::Ack { generation } => {
                if let Some(client) = self.clients.get_mut(&client_id) {
                    client.last_acked_generation = generation;
                }
            }
            ClientMessage::FlowAck { received } => {
                // Normally consumed by the connection reader (which can wake
                // the tick loop); kept here so every path records it.
                if let Some(client) = self.clients.get_mut(&client_id) {
                    client.flow_acked = Some(client.flow_acked.unwrap_or(0).max(received));
                }
            }
            ClientMessage::KillServer => {
                responses.push(ServerResponse::ShutdownServer);
            }
            // The local socket's control clients have these served by the
            // connection pool (`daemon::relay`) before they get here.
            ClientMessage::RelayOpen { .. } => {
                responses.push(ServerResponse::SendToClient(
                    client_id,
                    ServerMessage::Error {
                        message: "relay: only control clients of the local socket can borrow \
                                  a pooled connection"
                            .to_string(),
                    },
                ));
            }
            ClientMessage::RelayClose => {}
            ClientMessage::Ping {
                seq,
                client_time_us,
            } => {
                responses.push(ServerResponse::SendToClient(
                    client_id,
                    ServerMessage::Pong {
                        seq,
                        client_time_us,
                    },
                ));
            }
        }

        responses
    }

    // ── Tray integration ────────────────────────────────────────────

    /// Find the most recently active non-control client.
    pub(crate) fn most_recent_client(&self) -> Option<u64> {
        self.clients
            .values()
            .filter(|c| c.session_name != CONTROL_SESSION)
            .max_by_key(|c| c.id) // Higher IDs are more recently connected
            .map(|c| c.id)
    }

    /// Switch a client to a different session and dispatch all responses
    /// (SessionSwitched, StateSync, FullPaneSync) immediately.
    /// Used by the tray to switch sessions without going through IPC.
    pub(crate) fn tray_switch_client_to_session(&mut self, client_id: u64, target_session: &str) {
        if loom_session::names::validate_name(target_session).is_err() {
            log::warn!("tray: invalid session name: {target_session:?}");
            return;
        }

        let old_session = match self.clients.get(&client_id) {
            Some(c) => c.session_name.clone(),
            None => return,
        };

        // Already on the target session — no-op.
        if old_session == target_session {
            return;
        }

        self.switch_client_session_affinity(client_id, target_session);
        self.get_or_create_session(target_session);
        self.refresh_session_attach_time(target_session);

        // Build responses and apply them inline.
        let mut responses = Vec::new();
        responses.push(ServerResponse::SendToClient(
            client_id,
            ServerMessage::SessionSwitched {
                session_name: target_session.to_string(),
            },
        ));
        self.prepare_full_sync_for_client(client_id, target_session, &mut responses);

        self.apply_responses(responses);

        // Resize the old session's panes now that one client moved away.
        self.with_session(&old_session, |old_session, clients| {
            old_session.resize_all_panes(clients);
        });
    }

    /// Generate a unique new session name that doesn't collide with existing ones.
    pub(crate) fn generate_session_name(&self) -> String {
        let existing: Vec<String> = self.sessions.keys().cloned().collect();
        loom_session::names::unique_name(&existing)
    }

    /// Apply a list of ServerResponses by dispatching messages to clients.
    fn apply_responses(&mut self, responses: Vec<ServerResponse>) {
        for resp in responses {
            match resp {
                ServerResponse::BroadcastToSession(session_name, msg) => {
                    self.broadcast_to_session(&session_name, &msg);
                }
                ServerResponse::SendToClient(cid, msg) => {
                    self.send_to_client(cid, &msg);
                }
                ServerResponse::SendFullPaneSync(cid, sync) => {
                    self.send_full_pane_sync(cid, &sync);
                }
                ServerResponse::RemoveClient(cid) => {
                    self.remove_client(cid);
                }
                ServerResponse::ShutdownServer => {}
                ServerResponse::StartPeerWaitTimer { name, .. } => {
                    log::warn!("peer: wait timer for {name:?} dropped outside a connection");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
