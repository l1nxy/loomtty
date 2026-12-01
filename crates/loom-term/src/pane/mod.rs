pub mod capture;
pub mod cell;
pub mod colors;
mod notify;
mod run;
mod snapshot;
pub mod types;

pub use cell::{pack_cell, pack_color};
pub use colors::TerminalColors;
pub use run::{RUN_DRAIN_CAP, RUN_FEED_SLICE, RunOutput, RunPaneStatus};
pub use types::{ImagePlacement, PaneId, PromptMark, PromptMarkRing, SemanticZone, ShellState};

use alacritty_terminal::event::{Event, WindowSize};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::term::Config as TermConfig;
use alacritty_terminal::term::Term;
use alacritty_terminal::term::color::COUNT as COLOR_COUNT;
use alacritty_terminal::vte::ansi::{CursorShape, Handler, Processor};
use anyhow::Result;
use loom_protocol::message::*;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc;

use crate::event::PtyEventListener;
use crate::image_store::ImageStore;
use crate::parser_suite::ParserSuite;
use crate::pending_events::PendingEvents;
use crate::pty::Pty;
use crate::shell_integration::Osc133Event;
use cell::round_cell_size;
use colors::default_color;

struct TermSize {
    cols: usize,
    rows: usize,
}

const DEFAULT_CELL_WIDTH: u16 = 8;
const DEFAULT_CELL_HEIGHT: u16 = 16;

impl Dimensions for TermSize {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

/// Process-wide default cursor shape used when an app hasn't explicitly set one
/// via DECSCUSR. Stored as a `u8` matching `CURSOR_BLOCK`/`CURSOR_BEAM`/etc;
/// `CURSOR_BLOCK` (the alacritty default) means "no override".
static DEFAULT_CURSOR_SHAPE: AtomicU8 = AtomicU8::new(CURSOR_BLOCK);

/// Override the process-wide default cursor shape. Call at startup, before any
/// `Pane` is created. Apps that send DECSCUSR still win — this only affects the
/// fallback shape `alacritty_terminal` returns when no app override is active.
pub fn set_default_cursor_shape(shape: u8) {
    DEFAULT_CURSOR_SHAPE.store(shape, Ordering::Relaxed);
}

fn default_cursor_shape() -> CursorShape {
    match DEFAULT_CURSOR_SHAPE.load(Ordering::Relaxed) {
        CURSOR_BEAM => CursorShape::Beam,
        CURSOR_UNDERLINE => CursorShape::Underline,
        CURSOR_HOLLOW_BLOCK => CursorShape::HollowBlock,
        // CURSOR_HIDDEN is not a sensible default; fall back to Block.
        _ => CursorShape::Block,
    }
}

fn cursor_shape_to_u8(shape: CursorShape) -> u8 {
    match shape {
        CursorShape::Block => CURSOR_BLOCK,
        CursorShape::Underline => CURSOR_UNDERLINE,
        CursorShape::Beam => CURSOR_BEAM,
        CursorShape::HollowBlock => CURSOR_HOLLOW_BLOCK,
        CursorShape::Hidden => CURSOR_HIDDEN,
    }
}

#[derive(Debug, Clone, Copy)]
struct SnapshotScrollback {
    rows: usize,
}

impl SnapshotScrollback {
    fn full(history_size: usize) -> Self {
        Self { rows: history_size }
    }

    fn incremental(current_history: usize, history_sent: usize) -> Self {
        let retained_history = history_sent.min(current_history);
        Self {
            rows: current_history - retained_history,
        }
    }
}

pub struct Pane {
    pub id: PaneId,
    pub title: String,
    pub shell_state: ShellState,
    /// History of OSC 133 prompt boundaries — see [`PromptMark`]. Bounded
    /// ring; oldest entries fall off when full or when their prompt row is
    /// evicted from the grid's scrollback.
    pub prompt_marks: PromptMarkRing,

    term: Term<PtyEventListener>,
    // Rows packed during fingerprinting, reused by every client encoder.
    // Empty rows are invalid; capacities survive PTY batches.
    packed_rows: Vec<Vec<PackedCell>>,
    processor: Processor,
    event_rx: mpsc::Receiver<Event>,
    pty: Pty,

    cols: u16,
    rows: u16,
    cell_width: u16,
    cell_height: u16,

    dirty: bool,
    exited: bool,
    /// The spawned process's own exit code, captured from the PTY child when it
    /// exits. Distinct from `shell_state.last_exit_code` (OSC 133); this answers
    /// `run-command --wait` for non-interactive `sh -c` panes that lack shell
    /// integration.
    process_exit_code: Option<i32>,

    parsers: ParserSuite,
    images: ImageStore,
    events: PendingEvents,
    notifications_pending: Vec<(String, String)>,
    last_notification_time: Option<std::time::Instant>,
    password_input: bool,
    /// Run-pane state (`loomtty run`); `None` for ordinary panes.
    run: Option<run::RunPane>,
}

impl Pane {
    pub fn new(id: PaneId, cols: u16, rows: u16, shell: &str) -> Result<Self> {
        Self::new_with_opts(id, cols, rows, shell, None, None)
    }

    pub fn new_with_cwd(
        id: PaneId,
        cols: u16,
        rows: u16,
        shell: &str,
        cwd: Option<&std::path::Path>,
    ) -> Result<Self> {
        Self::new_with_opts(id, cols, rows, shell, None, cwd)
    }

    pub fn new_with_opts(
        id: PaneId,
        cols: u16,
        rows: u16,
        shell: &str,
        command: Option<&str>,
        cwd: Option<&std::path::Path>,
    ) -> Result<Self> {
        Self::new_with_notify(id, cols, rows, shell, command, cwd, None)
    }

    pub fn new_with_notify(
        id: PaneId,
        cols: u16,
        rows: u16,
        shell: &str,
        command: Option<&str>,
        cwd: Option<&std::path::Path>,
        output_notify: Option<crate::pty::PtyOutputNotify>,
    ) -> Result<Self> {
        let pty = match output_notify {
            Some(notify) => Pty::spawn_with_notify(cols, rows, shell, command, cwd, notify)?,
            None => Pty::spawn_with_opts(cols, rows, shell, command, cwd)?,
        };
        Ok(Self::from_pty(id, cols, rows, pty))
    }

    fn from_pty(id: PaneId, cols: u16, rows: u16, pty: Pty) -> Self {
        let size = TermSize {
            cols: cols as usize,
            rows: rows as usize,
        };
        let mut config = TermConfig {
            kitty_keyboard: true,
            ..TermConfig::default()
        };
        config.default_cursor_style.shape = default_cursor_shape();
        let (event_listener, event_rx) = PtyEventListener::new();
        let term = Term::new(config, &size, event_listener);

        Pane {
            id,
            title: String::new(),
            notifications_pending: Vec::new(),
            last_notification_time: None,
            password_input: false,
            shell_state: ShellState {
                zone: SemanticZone::Prompt,
                last_exit_code: None,
                prompt_line: None,
                output_line: None,
                command_start: None,
            },
            prompt_marks: PromptMarkRing::new(),
            term,
            packed_rows: Vec::new(),
            processor: Processor::new(),
            event_rx,
            pty,
            cols,
            rows,
            cell_width: DEFAULT_CELL_WIDTH,
            cell_height: DEFAULT_CELL_HEIGHT,
            dirty: true,
            exited: false,
            process_exit_code: None,
            parsers: ParserSuite::new(),
            images: ImageStore::new(),
            events: PendingEvents::new(),
            run: None,
        }
    }

    pub fn init_colors(&mut self, colors: &TerminalColors) {
        use alacritty_terminal::vte::ansi::NamedColor;
        for (i, &color) in colors.ansi.iter().enumerate() {
            self.term.set_color(i, color);
        }
        self.term
            .set_color(NamedColor::Foreground as usize, colors.foreground);
        self.term
            .set_color(NamedColor::Background as usize, colors.background);
        self.term
            .set_color(NamedColor::Cursor as usize, colors.cursor);
    }

    // ── PTY I/O ──────────────────────────────────────────────────────

    pub fn process_pty_output(&mut self) -> bool {
        if self.exited {
            return false;
        }

        let data_processed = self.drain_and_parse_pty();
        self.process_terminal_events();
        if self.run.is_some() {
            self.advance_run_phase();
        } else {
            self.check_pty_exit();
        }

        if data_processed {
            self.dirty = true;
        }

        let pw = self.pty.is_password_input();
        if pw != self.password_input {
            self.password_input = pw;
            self.dirty = true;
        }

        data_processed
    }

    fn drain_and_parse_pty(&mut self) -> bool {
        let chunks = self.pty.drain_output();
        if chunks.is_empty() {
            return false;
        }
        self.process_chunks(&chunks);
        true
    }

    /// Apply a drained batch of PTY chunks to the terminal, in order. Each
    /// chunk's OSC 133 events must be stamped against the cursor row as of
    /// the moment *that* chunk starts — which means we have to interleave
    /// `scan_control` / `processor.advance` per chunk rather than running
    /// them as two separate passes. With separate passes, every chunk in
    /// the batch sees the pre-batch cursor and `list-prompts` reports
    /// identical rows for events that actually straddled new output.
    pub(super) fn process_chunks(&mut self, chunks: &[Vec<u8>]) {
        if !chunks.is_empty() {
            // Output may scroll, erase, or switch screens, not just append.
            // Invalidate before any terminal mutation, even during DEC 2026.
            for row in &mut self.packed_rows {
                row.clear();
            }
        }
        for chunk in chunks {
            self.feed_chunk(chunk);
        }

        self.images.cap_active();
    }

    /// Apply one PTY chunk (or, for run panes, one piece of it) to the
    /// parsers and the terminal.
    fn process_one_chunk(&mut self, chunk: &[u8]) {
        let abs_line_at_chunk_start = self.current_abs_line();
        let osc133_events = self.parsers.scan_control(chunk);
        for event in osc133_events {
            self.apply_osc133_event(event, abs_line_at_chunk_start);
        }
        self.scan_osc_notifications(chunk);

        self.processor.advance(&mut self.term, chunk);
        let cursor = self.term.grid().cursor.point;
        let cursor_col = cursor.column.0 as u16;
        let cursor_row = cursor.line.0.max(0) as u16;

        let (kitty_result, sixel_placements) =
            self.parsers
                .scan_images(chunk, cursor_col, cursor_row, self.images.active_mut());
        if kitty_result.deleted {
            self.images.clear_on_delete();
        }
        self.images.add_placements(kitty_result.placements);
        self.images.add_placements(sixel_placements);
    }

    /// Absolute grid line of the current cursor position. "Absolute" here
    /// means `scrollback_total + cursor.line` — a monotonically non-decreasing
    /// row counter on the primary screen that stays stable as rows scroll
    /// into history. See [`PromptMark`] for why this matters.
    fn current_abs_line(&self) -> u64 {
        let cursor_line = self.term.grid().cursor.point.line.0 as i64;
        let base = self.scrollback_total() as i64;
        (base + cursor_line).max(0) as u64
    }

    fn apply_osc133_event(&mut self, event: Osc133Event, abs_line: u64) {
        match event {
            Osc133Event::PromptStart => {
                self.shell_state.zone = SemanticZone::Prompt;
                // `prompt_line.is_some()` is the long-standing "shell
                // integration is active" sentinel checked by
                // `mode_flags_from_term`. The actual per-command line
                // numbers live in `prompt_marks`.
                self.shell_state.prompt_line = Some(0);
                self.shell_state.command_start = None;
                self.prompt_marks.begin_prompt(abs_line);
            }
            Osc133Event::CommandInput => {
                self.shell_state.zone = SemanticZone::Input;
            }
            Osc133Event::CommandOutput => {
                self.shell_state.zone = SemanticZone::Output;
                self.shell_state.output_line = Some(0);
                self.shell_state.command_start = Some(std::time::Instant::now());
                self.prompt_marks.mark_output(abs_line);
            }
            Osc133Event::Done { exit_code } => {
                self.shell_state.zone = SemanticZone::Prompt;
                self.shell_state.last_exit_code = exit_code;
                let duration = self.shell_state.command_start.take().map(|s| s.elapsed());
                if let Some(d) = duration {
                    self.events.command_completion = Some(d);
                }
                self.prompt_marks.mark_done(abs_line, exit_code, duration);
                // Prune only on `Done` (not on every event): the ring's
                // fixed capacity bounds memory regardless, and `Done` is
                // the natural cadence — one prune per completed command,
                // matching when fresh entries actually become candidates
                // for eviction. A pane that runs a never-completing
                // process won't prune until the user kills it and the
                // shell sends `Done`, which is fine (the ring caps at
                // 1024 entries by default).
                let history_cap = self.term.grid().history_size() as u64;
                let scrollback_total = self.scrollback_total() as u64;
                let min_reachable = scrollback_total.saturating_sub(history_cap);
                self.prompt_marks.prune_below(min_reachable);
            }
        }
    }

    fn process_terminal_events(&mut self) {
        while let Ok(event) = self.event_rx.try_recv() {
            match event {
                Event::PtyWrite(text) => self.write_to_pty(text.as_bytes()),
                Event::Title(t) => self.title = t,
                Event::ResetTitle => self.title.clear(),
                Event::ClipboardStore(_, text) => self.events.clipboard.push(text),
                Event::ClipboardLoad(_, formatter) => {
                    let response = formatter("");
                    self.write_to_pty(response.as_bytes());
                }
                Event::TextAreaSizeRequest(formatter) => {
                    let response = formatter(self.window_size());
                    self.write_to_pty(response.as_bytes());
                }
                Event::ColorRequest(index, formatter) => {
                    if index < COLOR_COUNT {
                        let color =
                            self.term.colors()[index].unwrap_or_else(|| default_color(index));
                        let response = formatter(color);
                        self.write_to_pty(response.as_bytes());
                    }
                }
                Event::Bell => self.events.bell = true,
                // Run panes finish through `advance_run_phase` only, after
                // their output was drained.
                Event::Exit | Event::ChildExit(_) if self.run.is_none() => self.exited = true,
                _ => {}
            }
        }
    }

    fn check_pty_exit(&mut self) {
        if self.exited {
            return;
        }
        // Prefer try_wait: it reaps the child and yields the exit code.
        if let Some(code) = self.pty.try_wait() {
            self.exited = true;
            self.process_exit_code = Some(code);
        } else if self.pty.reader_eof() {
            // PTY closed but the child isn't reapable yet; mark exited now and
            // capture the code later (at cleanup) via `take_process_exit_code`.
            self.exited = true;
        }
    }

    // ── Drain methods ────────────────────────────────────────────────

    pub fn drain_clipboard(&mut self) -> Vec<String> {
        self.events.drain_clipboard()
    }

    pub fn drain_bell(&mut self) -> bool {
        self.events.drain_bell()
    }

    pub fn drain_command_completion(&mut self) -> Option<std::time::Duration> {
        self.events.drain_command_completion()
    }

    pub fn drain_notifications(&mut self) -> Vec<(String, String)> {
        let mut all = std::mem::take(&mut self.notifications_pending);
        all.truncate(5);
        all
    }

    pub fn drain_images(&mut self) -> Vec<ImagePlacement> {
        self.images.drain_pending()
    }

    pub fn drain_image_deletes(&mut self) -> bool {
        self.images.drain_deleted()
    }

    pub fn test_mark_image_deleted(&mut self) {
        self.images.clear_on_delete();
    }

    pub fn test_add_active_image(&mut self, image: ImagePlacement) {
        self.images.active_mut().push(image);
    }

    pub fn active_images(&self) -> &[ImagePlacement] {
        self.images.active()
    }

    // ── Shell integration ────────────────────────────────────────────

    pub fn shell_zone(&self) -> SemanticZone {
        self.shell_state.zone
    }

    pub fn last_exit_code(&self) -> Option<i32> {
        self.shell_state.last_exit_code
    }

    /// The spawned process's own exit code, reaping the child if it just
    /// exited. Unlike [`last_exit_code`](Self::last_exit_code) (OSC 133 shell
    /// integration), this works for non-interactive `sh -c` panes. Returns
    /// `None` if the child can't be reaped yet.
    pub fn take_process_exit_code(&mut self) -> Option<i32> {
        if self.process_exit_code.is_none() {
            self.process_exit_code = self.pty.try_wait();
        }
        self.process_exit_code
    }

    pub fn cwd(&self) -> Option<&str> {
        self.parsers.osc7.cwd()
    }

    pub fn child_pid(&self) -> Option<u32> {
        self.pty.child_pid()
    }

    #[cfg(unix)]
    pub fn master_raw_fd(&self) -> Option<std::os::unix::io::RawFd> {
        self.pty.master_raw_fd()
    }

    // ── PTY write ────────────────────────────────────────────────────

    pub fn write_to_pty(&mut self, data: &[u8]) {
        if self.exited || self.run.as_ref().is_some_and(|run| !run.accepts_input()) {
            return;
        }
        if let Err(e) = self.pty.write(data) {
            log::warn!("pty write failed (pane {}): {e}", self.id);
        }
    }

    pub fn is_password_input(&self) -> bool {
        self.password_input
    }

    // ── Mouse ────────────────────────────────────────────────────────

    pub fn has_mouse_mode(&self) -> bool {
        self.mode_flags_from_term(&self.term) & MODE_MOUSE_REPORT != 0
    }

    pub fn send_mouse_input(
        &mut self,
        button: u8,
        col: u16,
        row: u16,
        pressed: bool,
        modifiers: u8,
    ) {
        let btn_with_mods = button as u32 | ((modifiers as u32) << 2);
        let suffix = if pressed { b'M' } else { b'm' };
        let mut buf = [0u8; 32];
        let len = {
            use std::io::Write;
            let mut cursor = std::io::Cursor::new(&mut buf[..]);
            write!(
                cursor,
                "\x1b[<{};{};{}{}",
                btn_with_mods,
                col + 1,
                row + 1,
                suffix as char
            )
            .unwrap();
            cursor.position() as usize
        };
        self.write_to_pty(&buf[..len]);
    }

    // ── Resize & grid ────────────────────────────────────────────────

    pub fn resize(&mut self, cols: u16, rows: u16) {
        if cols == self.cols && rows == self.rows {
            return;
        }
        self.run_before_resize(rows);
        self.cols = cols;
        self.rows = rows;
        self.pty.resize(cols, rows);
        self.packed_rows.clear();
        self.term.resize(TermSize {
            cols: cols as usize,
            rows: rows as usize,
        });
        self.run_after_resize();
        self.dirty = true;
    }

    pub fn set_cell_size(&mut self, cell_width: f32, cell_height: f32) {
        if let Some(cell_width) = round_cell_size(cell_width) {
            self.cell_width = cell_width;
        }
        if let Some(cell_height) = round_cell_size(cell_height) {
            self.cell_height = cell_height;
        }
    }

    pub fn grid_cols(&self) -> u16 {
        self.cols
    }
    pub fn grid_rows(&self) -> u16 {
        self.rows
    }

    fn window_size(&self) -> WindowSize {
        WindowSize {
            num_lines: self.rows,
            num_cols: self.cols,
            cell_width: self.cell_width,
            cell_height: self.cell_height,
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }
    pub fn is_exited(&self) -> bool {
        self.exited
    }
    pub fn set_dirty(&mut self, dirty: bool) {
        self.dirty = dirty;
    }

    // ── Damage & cursor ──────────────────────────────────────────────

    pub fn cursor_info(&self) -> (i16, u16, u8, u16) {
        let content = self.term.renderable_content();
        let cursor_line = content.cursor.point.line.0 as i16;
        let cursor_col = content.cursor.point.column.0 as u16;
        let cursor_shape = cursor_shape_to_u8(content.cursor.shape);
        let mode_flags = self.mode_flags_from_term(&self.term);
        (cursor_line, cursor_col, cursor_shape, mode_flags)
    }

    pub fn history_size(&self) -> usize {
        self.term.grid().history_size()
    }

    /// Snapshot the recorded OSC 133 marks in wire-protocol shape (oldest
    /// first). The output is independent of the internal storage layout
    /// of [`PromptMark`] — see [`PromptMarkInfo`] for the wire contract.
    pub fn prompt_marks_for_ipc(&self) -> Vec<PromptMarkInfo> {
        self.prompt_marks
            .iter()
            .map(|m| PromptMarkInfo {
                prompt_line: m.prompt_line,
                output_line: m.output_line,
                done_line: m.done_line,
                exit_code: m.exit_code,
                duration_ms: m.duration().map(|d| d.as_millis() as u64),
            })
            .collect()
    }

    /// Count of rows currently represented by the primary screen's scrollback
    /// history: current `history_size` + rows evicted by ring-buffer
    /// saturation (`scrolled_past_limit`), read from the primary grid even
    /// while alt-screen is active.
    ///
    /// This increases with new primary-screen output, but can decrease when a
    /// resize reabsorbs rows from history back into the viewport.
    pub fn scrollback_total(&self) -> usize {
        self.term.primary_scrollback_total()
    }

    /// Resolve a `JumpToPrompt` request to a concrete client `scroll_offset`.
    ///
    /// `client_scrollback_total` is the absolute-line counter the requesting
    /// client last received — typically `client.history_sent[pane_id]`. We
    /// reason in **that** coordinate system, not the pane's current
    /// `scrollback_total()`, because the server may have processed rows that
    /// haven't been synced to this client yet. Using the live total during a
    /// burst of output would pick a prompt the client cannot see, and the
    /// returned offset would land above the intended boundary until the
    /// pending sync catches up.
    ///
    /// `from_offset` is the requesting client's current scroll position (0 =
    /// live tail). `direction` is `-1` for the previous (older) prompt and
    /// `+1` for the next (newer) one.
    ///
    /// The returned offset is clamped to `[0, history_size]`. The client
    /// further clamps against its own `max_scroll_offset`, so a mark that
    /// was evicted from the grid still lands the user at the oldest
    /// reachable row instead of an impossible position. `None` means there
    /// is no mark in the requested direction — the caller should send
    /// nothing back.
    pub fn jump_to_prompt(
        &self,
        client_scrollback_total: u64,
        from_offset: u32,
        direction: i8,
    ) -> Option<u32> {
        self.prompt_marks.jump_offset(
            client_scrollback_total,
            self.history_size() as u64,
            from_offset,
            direction,
        )
    }

    pub fn is_alt_screen(&self) -> bool {
        use alacritty_terminal::term::TermMode;
        self.term.mode().contains(TermMode::ALT_SCREEN)
    }

    // ── Mode flags ───────────────────────────────────────────────────

    pub(crate) fn mode_flags_from_term(&self, term: &Term<PtyEventListener>) -> u16 {
        use alacritty_terminal::term::TermMode;
        use loom_protocol::message::{
            MODE_KITTY_REPORT_ALL, MODE_KITTY_REPORT_ALTERNATES, MODE_KITTY_REPORT_EVENTS,
            MODE_KITTY_REPORT_TEXT,
        };
        let mode = term.mode();
        let mut flags = 0u16;
        if mode.contains(TermMode::MOUSE_REPORT_CLICK)
            || mode.contains(TermMode::MOUSE_DRAG)
            || mode.contains(TermMode::MOUSE_MOTION)
        {
            flags |= MODE_MOUSE_REPORT;
        }
        if mode.contains(TermMode::ALT_SCREEN) {
            flags |= MODE_ALT_SCREEN;
        }
        if self.shell_state.prompt_line.is_some() {
            flags |= MODE_SHELL_INTEGRATION;
        }
        if mode.contains(TermMode::DISAMBIGUATE_ESC_CODES) {
            flags |= MODE_KITTY_KEYBOARD;
        }
        if mode.contains(TermMode::REPORT_EVENT_TYPES) {
            flags |= MODE_KITTY_REPORT_EVENTS;
        }
        if mode.contains(TermMode::REPORT_ALTERNATE_KEYS) {
            flags |= MODE_KITTY_REPORT_ALTERNATES;
        }
        if mode.contains(TermMode::REPORT_ALL_KEYS_AS_ESC) {
            flags |= MODE_KITTY_REPORT_ALL;
        }
        if mode.contains(TermMode::REPORT_ASSOCIATED_TEXT) {
            flags |= MODE_KITTY_REPORT_TEXT;
        }
        if mode.contains(TermMode::BRACKETED_PASTE) {
            flags |= MODE_BRACKETED_PASTE;
        }
        if mode.contains(TermMode::APP_CURSOR) {
            flags |= MODE_APP_CURSOR;
        }
        if mode.contains(TermMode::APP_KEYPAD) {
            flags |= MODE_APP_KEYPAD;
        }
        if mode.contains(TermMode::ALTERNATE_SCROLL) {
            flags |= MODE_ALTERNATE_SCROLL;
        }
        if self.parsers.dec_mode.focus_event_mode {
            flags |= MODE_FOCUS_EVENT;
        }
        if self.parsers.dec_mode.sync_output_mode {
            flags |= MODE_SYNCHRONIZED_OUTPUT;
        }
        if self.password_input {
            flags |= MODE_PASSWORD_INPUT;
        }
        flags
    }

    pub fn write_focus_event(&mut self, focused: bool) {
        if self.parsers.dec_mode.focus_event_mode {
            let seq = if focused { b"\x1b[I" } else { b"\x1b[O" };
            self.write_to_pty(seq);
        }
    }

    pub fn has_focus_event_mode(&self) -> bool {
        self.parsers.dec_mode.focus_event_mode
    }

    pub fn is_sync_output(&self) -> bool {
        self.parsers.dec_mode.sync_output_mode
    }
}

#[cfg(test)]
mod run_tests;
#[cfg(test)]
mod tests;
