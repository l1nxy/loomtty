mod animation;
mod input_helpers;
mod modal_state;
mod overview;
mod palette;
mod sync;
mod types;

pub use modal_state::{ContextMenuParent, ModalField, ModalKind, kept_set};
pub use types::*;

use crossbeam_channel::{Receiver, Sender};
use loom_config::config::LoomConfig;
use loom_input::leader::InputHandler;
use loom_layout::geometry::ViewSize;
use loom_layout::workspace_set::WorkspaceSet;
use loom_protocol::message::ClientMessage;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, Instant};

use loom_anim::manager::AnimationManager;

use crate::grid::ClientPaneGrid;
use crate::prediction::PredictionEngine;

// ---------------------------------------------------------------------------
// AppModel — all pure-logic application state
// ---------------------------------------------------------------------------

pub struct AppModel {
    pub config: LoomConfig,
    pub session_name: String,
    /// Auxiliary windows can opt out of the normal-launch session preference.
    pub remembers_last_session: bool,
    pub pending_session_name: Option<String>,
    pub frame_interval: Duration,

    pub workspaces: WorkspaceSet,
    pub pane_grids: HashMap<u64, ClientPaneGrid>,
    pub expected_pane_ids: HashSet<u64>,

    pub server_tx: Option<Sender<ClientMessage>>,
    pub server_rx: Option<Receiver<ServerEvent>>,

    pub connected: bool,
    pub reconnect_state: Option<ReconnectState>,
    /// Why the most recent connection ended. Drives banner text and the
    /// decision to short-circuit reconnect for permanent failures.
    pub last_disconnect_reason: Option<DisconnectReason>,

    pub input: InputHandler,
    pub anim_mgr: AnimationManager,

    pub overview: OverviewState,
    pub search_state: Option<SearchState>,
    pub command_palette: Option<CommandPaletteState>,
    pub context_menu: ContextMenu,
    /// Vertical scroll offset (in rows) for the open context menu.
    /// Lives outside `ContextMenu` so the existing model-construction
    /// sites don't need to thread it through; the open-menu sites
    /// reset it to 0 themselves (see `App::reset_context_menu_scroll`).
    pub context_menu_scroll_offset: usize,
    /// Settings panel visibility. Simple bool for v1; will grow into a
    /// struct when the panel needs internal state (open dropdowns,
    /// scroll position, focused row).
    pub settings_panel_visible: bool,
    /// Which sidebar category the panel is currently showing. Defaults
    /// to `Appearance` on first open and persists across open/close so
    /// reopening the panel returns to the user's last view.
    pub settings_category: SettingsCategory,
    /// Vertical scroll offset (in rows) for the settings-panel body.
    /// A category can list more fields than fit the panel height; the
    /// body windows its rows the same way the context menu does. Reset
    /// to 0 whenever the panel opens or the active category changes so
    /// each view starts at the top.
    pub settings_scroll_offset: usize,
    /// Keybindings help overlay visibility. Read-only cheat-sheet that
    /// lists the live keymap; toggled by `Action::ToggleHelp` and
    /// dismissed by any key / click. Simple bool — it owns no internal
    /// state (no scroll, no selection).
    pub help_visible: bool,
    pub ime: ImeState,

    pub selection: Option<Selection>,
    pub pending_paste: Option<PendingPaste>,
    pub broadcast_mode: bool,
    pub should_exit: bool,

    pub workspace_last_pane_ids: HashMap<usize, u64>,
    pub last_left_click: Option<LastLeftClick>,
    pub hovered_link: Option<HoveredLink>,

    pub background_slots: HashMap<String, ConnectionSlot>,
    pub active_slot_id: String,
    /// Local session to offer after restoring a remote tab, until first attach.
    pub local_session_hint: Option<String>,

    pub remote_config: Option<RemoteConnectionConfig>,
    pub remote_query_rx: Option<Receiver<RemoteQueryResult>>,
    /// Set when a `DirectConnect` palette row or text-prompt host has fired
    /// an async session query and the result handler should auto-pick a
    /// session and connect, rather than presenting the session list to the
    /// user. `None` for queries triggered by `RemoteHost` palette rows
    /// (those still go through the user-selection flow).
    pub pending_auto_connect: Option<PendingAutoConnect>,

    pub image_placements: HashMap<u64, Vec<ClientImagePlacement>>,
    pub prediction: PredictionEngine,

    /// Events buffered from a restored slot's `pending_events`.
    /// Drained before reading `server_rx` in `process_server_events`.
    pub buffered_events: std::collections::VecDeque<ServerEvent>,
    /// Slot IDs with in-flight `ListSessions` requests for the session palette.
    pub slot_session_pending: std::collections::HashSet<String>,
    /// When the current batch of slot session queries was started.
    pub slot_session_query_start: Option<Instant>,

    /// Cached local sessions from the most recent SessionList response.
    pub cached_local_sessions: Vec<loom_protocol::message::SessionInfo>,
    /// Cached per-slot sessions from background slot queries.
    /// BTreeMap ensures deterministic iteration order by slot ID.
    pub cached_slot_sessions: BTreeMap<String, Vec<loom_protocol::message::SessionInfo>>,
    /// Cached remote host probe results, keyed by host address.
    pub cached_remote_probes: BTreeMap<String, RemoteProbeResult>,
    /// Hosts the user has previously connected to. Loaded once at startup,
    /// updated on successful remote connect, persisted by the platform layer.
    pub recent_hosts: Vec<RecentHost>,
}

impl AppModel {
    pub fn new(config: LoomConfig, session_name: impl Into<String>) -> Self {
        let prediction = PredictionEngine::new(
            config.prediction.mode,
            config.prediction.threshold_ms,
            config.prediction.show_underline,
        );
        let frame_interval = Duration::from_millis(config.render.frame_interval_ms);
        let initial_view = ViewSize {
            width: config.window.width as f32,
            height: config.window.height as f32,
        };
        let session_name = session_name.into();
        let mut input = InputHandler::new(
            Duration::from_millis(config.input.leader_timeout_ms),
            Duration::from_millis(config.input.double_tap_window_ms),
        );
        input.reload_bindings(
            &config.keys.leader,
            match config.input.mode {
                loom_config::config::InputMode::Prefix => "prefix",
                loom_config::config::InputMode::Sticky => "sticky",
            },
            &config.keys.bindings,
            &config.keys.modes,
            &config.keys.direct_bindings,
        );
        {
            use loom_input::keybind::{BindingSet, KeybindMap};
            input.set_binding_set(BindingSet::from_legacy(
                &input.keybinds,
                &input.direct_keybinds,
                &input.mode_keybinds,
                &KeybindMap::from_overview_config(&config.keys.overview_bindings),
                &config.keys.search_bindings,
                &config.keys.palette_bindings,
                &config.keys.paste_confirm_bindings,
            ));
        }
        let column_gap = config.appearance.column_gap;

        AppModel {
            config,
            session_name,
            remembers_last_session: true,
            pending_session_name: None,
            frame_interval,
            workspaces: WorkspaceSet::new_with_gaps(initial_view, column_gap, column_gap),
            pane_grids: HashMap::new(),
            expected_pane_ids: HashSet::new(),
            server_tx: None,
            server_rx: None,
            connected: false,
            reconnect_state: None,
            last_disconnect_reason: None,
            input,
            anim_mgr: AnimationManager::new(),
            overview: OverviewState {
                active: false,
                dragging: false,
                drag_last_pos: None,
            },
            search_state: None,
            command_palette: None,
            context_menu: ContextMenu::default(),
            context_menu_scroll_offset: 0,
            settings_panel_visible: false,
            settings_category: SettingsCategory::default(),
            settings_scroll_offset: 0,
            help_visible: false,
            ime: ImeState::default(),
            selection: None,
            pending_paste: None,
            broadcast_mode: false,
            should_exit: false,
            workspace_last_pane_ids: HashMap::new(),
            last_left_click: None,
            hovered_link: None,
            background_slots: HashMap::new(),
            active_slot_id: "local".to_string(),
            local_session_hint: None,
            remote_config: None,
            remote_query_rx: None,
            pending_auto_connect: None,
            image_placements: HashMap::new(),
            prediction,
            buffered_events: std::collections::VecDeque::new(),
            slot_session_pending: std::collections::HashSet::new(),
            slot_session_query_start: None,
            cached_local_sessions: Vec::new(),
            cached_slot_sessions: BTreeMap::new(),
            cached_remote_probes: BTreeMap::new(),
            recent_hosts: Vec::new(),
        }
    }

    /// Send a message to the server.
    pub fn send(&self, msg: ClientMessage) {
        if let Some(tx) = &self.server_tx
            && let Err(e) = tx.send(msg)
        {
            log::warn!("server channel closed: {e}");
        }
    }

    /// Send a non-critical message (drops if queue full).
    /// Used for: Ack, MouseInput.
    pub fn send_lossy(&self, msg: ClientMessage) {
        if let Some(tx) = &self.server_tx
            && let Err(e) = tx.try_send(msg)
        {
            log::debug!("dropped non-critical message: {e}");
        }
    }

    pub fn total_inset(&self) -> f32 {
        (self.config.appearance.padding + self.config.appearance.border_width) * 2.0
    }

    /// Convert config preset_widths to layout ColumnWidth values.
    pub fn preset_widths(&self) -> Vec<loom_layout::column::ColumnWidth> {
        use loom_config::config::PresetWidth;
        use loom_layout::column::ColumnWidth;
        self.config
            .layout
            .preset_widths
            .iter()
            .map(|pw| match pw {
                PresetWidth::Proportion { proportion } => ColumnWidth::Proportion(*proportion),
                PresetWidth::Fixed { fixed } => ColumnWidth::Fixed(*fixed),
            })
            .collect()
    }

    pub fn remember_workspace_pane(&mut self, workspace_idx: usize, pane_id: u64) {
        self.workspace_last_pane_ids.insert(workspace_idx, pane_id);
    }

    pub fn focus_workspace_pane_local(&mut self, workspace_idx: usize, pane_id: u64) -> bool {
        let Some(ws) = self.workspaces.workspaces.get_mut(workspace_idx) else {
            return false;
        };
        for (col_idx, col) in ws.columns.iter_mut().enumerate() {
            if let Some(tile_idx) = col.tiles.iter().position(|t| t.pane_id == pane_id) {
                ws.active_column_idx = col_idx;
                col.active_tile_idx = tile_idx;
                return true;
            }
        }
        false
    }

    pub fn sync_workspace_pane_memory(&mut self) {
        self.workspace_last_pane_ids.clear();
        for (ws_idx, ws) in self.workspaces.workspaces.iter().enumerate() {
            if let Some(pane_id) = ws.active_pane_id() {
                self.workspace_last_pane_ids.insert(ws_idx, pane_id);
            }
        }
    }

    pub fn write_last_session(&self) {
        if !self.remembers_last_session {
            return;
        }
        let path = Self::last_session_path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(path, &self.session_name);
    }

    /// A tab can start on a remote without ever opening a local connection.
    pub fn set_connection_target(&mut self, remote: Option<RemoteConnectionConfig>) {
        self.active_slot_id = remote
            .as_ref()
            .map_or_else(|| "local".into(), RemoteConnectionConfig::slot_id);
        self.remote_config = remote;
    }

    pub fn mark_disconnected_for_reconnect(&mut self, reason: DisconnectReason) {
        log::warn!("disconnected: {reason}");
        self.connected = false;
        self.cached_local_sessions.clear();
        self.cached_slot_sessions.clear();
        self.cached_remote_probes.clear();
        for grid in self.pane_grids.values_mut() {
            grid.dirty = true;
        }
        self.server_tx = None;
        self.server_rx = None;
        let permanent = reason.is_permanent();
        self.last_disconnect_reason = Some(reason);
        if permanent {
            // Short-circuit the backoff loop. `prepare_reconnect_plan` will
            // see `reconnect_state = None` + permanent reason and give up,
            // so the user gets a banner instead of 10 doomed retries.
            self.reconnect_state = None;
        } else {
            self.reconnect_state = Some(ReconnectState {
                attempt: 0,
                max_attempts: 10,
                next_retry: Instant::now() + Duration::from_millis(500),
                backoff: Duration::from_millis(500),
            });
        }
    }

    pub fn prepare_reconnect_plan(&self) -> Option<ReconnectPlanDecision> {
        if self.connected || self.server_rx.is_some() {
            return None;
        }

        // Permanent failure → halted: no further action, just keep the event
        // loop alive so the banner stays visible until the user dismisses it.
        // `is_halted()` drives both the UI and the event loop's shouldn't-
        // exit decision.
        if self.is_halted() {
            return None;
        }

        let gave_up = self
            .reconnect_state
            .as_ref()
            .is_some_and(|state| state.attempt >= state.max_attempts);
        if gave_up {
            log::error!("max reconnect attempts reached");
            return Some(ReconnectPlanDecision::GaveUp);
        }

        let should_try = self
            .reconnect_state
            .as_ref()
            .is_some_and(|state| Instant::now() >= state.next_retry);
        if !should_try {
            return None;
        }

        Some(ReconnectPlanDecision::Try)
    }

    /// True when the connection ended with a permanent failure and we're
    /// parked waiting for the user to dismiss the banner. In this state the
    /// event loop must keep rendering (for the banner) and must not exit.
    pub fn is_halted(&self) -> bool {
        !self.connected
            && self.server_rx.is_none()
            && self.reconnect_state.is_none()
            && self
                .last_disconnect_reason
                .as_ref()
                .is_some_and(|r| r.is_permanent())
    }

    pub fn bump_reconnect_attempt(&mut self) {
        if let Some(state) = &mut self.reconnect_state {
            state.attempt += 1;
        }
    }

    pub fn finish_reconnect_ok(&mut self, tx: Sender<ClientMessage>, rx: Receiver<ServerEvent>) {
        log::info!("reconnected to session '{}'", self.session_name);
        self.server_tx = Some(tx);
        self.server_rx = Some(rx);
        self.reconnect_state = None;
        // Don't let a successful reconnect keep the old failure banner around.
        self.last_disconnect_reason = None;
    }

    pub fn finish_reconnect_err(&mut self) {
        if let Some(state) = &mut self.reconnect_state {
            state.backoff = (state.backoff * 2).min(Duration::from_secs(10));
            state.next_retry = Instant::now() + state.backoff;
        }
    }

    pub fn invalidate_pane_grid(&mut self, pane_id: u64) {
        // Mark grid as dirty — cache invalidation is a shell concern.
        if let Some(grid) = self.pane_grids.get_mut(&pane_id) {
            grid.dirty = true;
        }
    }

    pub fn last_session_path() -> std::path::PathBuf {
        loom_protocol::transport::state_dir().join("last-session")
    }
}
