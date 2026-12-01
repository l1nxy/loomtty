//! Run panes (`loomtty run`): a command started from an argument list whose
//! output is harvested as text from the emulator's own grid, with a
//! two-phase exit (draining) and process-tree termination.
//!
//! Ordinary panes never take any of these paths: everything here is keyed
//! on `Pane::run` being `Some`, which only [`Pane::new_run`] sets.

use std::time::{Duration, Instant};

use alacritty_terminal::grid::{Dimensions, Grid};
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::cell::{Cell, Flags as CellFlags};
use anyhow::Result;

use super::Pane;
use crate::pty::{Pty, PtyOutputNotify, TreeKillStatus};
use crate::run::RunCommand;

/// Largest piece of PTY output fed to the parser between two harvests.
/// 4 KiB holds at most 4096 line feeds, far below the default 10 000-row
/// history, so a single piece cannot scroll rows past the history unseen.
pub const RUN_FEED_SLICE: usize = 4096;

/// How long a run pane keeps draining output after its child exited before
/// it reports [`RunPaneStatus::Done`] regardless (a background process can
/// keep the terminal open forever). Unix.
#[cfg(not(windows))]
pub const RUN_DRAIN_CAP: Duration = Duration::from_millis(500);
/// Same as above for Windows, where closing the pseudoconsole flushes
/// ConPTY's rendered output first.
#[cfg(windows)]
pub const RUN_DRAIN_CAP: Duration = Duration::from_secs(2);

/// Columns between default tab stops (alacritty's `INITIAL_TABSTOPS`).
const TAB_STOP: usize = 8;

/// Escape sequences that clear the primary history or leave it (`CSI 3 J`,
/// RIS, alternate screen on). A feed piece ends right before each, so the
/// rows they would hide are harvested first.
const HARVEST_BARRIERS: [&[u8]; 5] = [
    b"\x1b[3J",
    b"\x1bc",
    b"\x1b[?1049h",
    b"\x1b[?1047h",
    b"\x1b[?47h",
];

/// Lifecycle of a run pane's process, see [`Pane::run_status`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunPaneStatus {
    /// The child is running.
    Running,
    /// The child exited with this code; remaining output is still being fed
    /// into the terminal (until the reader hits EOF, or [`RUN_DRAIN_CAP`]).
    Draining { exit_code: i32 },
    /// Output is complete. The pane now also reports
    /// [`is_exited`](Pane::is_exited); call
    /// [`finish_run_output`](Pane::finish_run_output) before removing it.
    Done { exit_code: i32 },
}

/// Text harvested from a run pane since the previous take.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunOutput {
    /// Complete lines end with `\n`. The last line may lack it while it
    /// continues on a row that has not been harvested yet (soft wrap).
    pub text: String,
    /// Rows that scrolled past the history before they could be read; each
    /// gap also appears in `text` as `--- loomtty: N lines lost ---`.
    pub lost_lines: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Running,
    Draining { exit_code: i32, since: Instant },
    Done { exit_code: i32 },
}

pub(super) struct RunPane {
    phase: Phase,
    harvest: Harvester,
}

impl RunPane {
    pub(super) fn harvesting(&self) -> bool {
        self.harvest.enabled
    }

    /// Input goes to the child only while it runs; once it exited the
    /// writer may already be closed (Windows drain).
    pub(super) fn accepts_input(&self) -> bool {
        self.phase == Phase::Running
    }
}

/// Incremental reader of rows entering the primary history.
struct Harvester {
    /// `primary_scrollback_total` already read.
    pos: usize,
    /// The last harvested row soft-wraps into a row not yet harvested.
    pending_wrap: bool,
    enabled: bool,
    out: String,
    lost: u64,
    /// Reused per-row buffer.
    row: String,
}

impl Harvester {
    fn new(pos: usize) -> Self {
        Self {
            pos,
            pending_wrap: false,
            enabled: true,
            out: String::new(),
            lost: 0,
            row: String::new(),
        }
    }

    /// A wrapped line cannot continue across a gap: close it.
    fn break_wrap(&mut self) {
        if self.pending_wrap {
            self.out.push('\n');
            self.pending_wrap = false;
        }
    }

    fn push_row(&mut self, grid: &Grid<Cell>, line: Line) {
        let wraps = row_text(grid, line, &mut self.row);
        self.out.push_str(&self.row);
        if wraps {
            self.pending_wrap = true;
        } else {
            self.out.push('\n');
            self.pending_wrap = false;
        }
    }

    fn take(&mut self) -> RunOutput {
        RunOutput {
            text: std::mem::take(&mut self.out),
            lost_lines: std::mem::take(&mut self.lost),
        }
    }
}

/// Text of one grid row into `out` (cleared first); returns whether the row
/// soft-wraps into the next one.
///
/// Wide characters appear once, zero-width marks follow their base cell,
/// the filler cells after a tab are skipped the way alacritty's own
/// `line_to_string` does (so `a<TAB>b` stays `a<TAB>b`), and trailing ASCII
/// spaces are trimmed unless the row wraps.
fn row_text(grid: &Grid<Cell>, line: Line, out: &mut String) -> bool {
    out.clear();
    let cols = grid.columns();
    if cols == 0 {
        return false;
    }
    let mut tab_mode = false;
    for col in 0..cols {
        let cell = &grid[Point::new(line, Column(col))];
        if tab_mode {
            if col % TAB_STOP == 0 || cell.c != ' ' {
                tab_mode = false;
            } else {
                continue;
            }
        }
        if cell.c == '\t' {
            tab_mode = true;
        }
        if cell
            .flags
            .intersects(CellFlags::WIDE_CHAR_SPACER | CellFlags::LEADING_WIDE_CHAR_SPACER)
        {
            continue;
        }
        out.push(cell.c);
        if let Some(marks) = cell.zerowidth() {
            out.extend(marks.iter());
        }
    }
    let wraps = grid[Point::new(line, Column(cols - 1))]
        .flags
        .contains(CellFlags::WRAPLINE);
    if !wraps {
        let trimmed = out.trim_end_matches(' ').len();
        out.truncate(trimmed);
    }
    wraps
}

/// Number of visible rows up to the last one with content (trailing blank
/// rows dropped).
fn visible_rows_with_content(grid: &Grid<Cell>, scratch: &mut String) -> usize {
    let rows = grid.screen_lines();
    (0..rows)
        .rev()
        .find(|&row| {
            let wraps = row_text(grid, Line(row as i32), scratch);
            wraps || !scratch.is_empty()
        })
        .map_or(0, |row| row + 1)
}

/// Split one PTY chunk into feed pieces: at most [`RUN_FEED_SLICE`] bytes
/// each, and every [`HARVEST_BARRIERS`] sequence a piece of its own.
/// (A barrier split across two PTY reads is not detected.)
pub(super) fn feed_pieces(chunk: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut start = 0;
    std::iter::from_fn(move || {
        if start >= chunk.len() {
            return None;
        }
        // A barrier is a piece of its own, so the rows that follow it in the
        // same chunk are harvested after the history was cleared or left.
        if let Some(barrier) = HARVEST_BARRIERS
            .iter()
            .find(|barrier| chunk[start..].starts_with(barrier))
        {
            let piece = &chunk[start..start + barrier.len()];
            start += barrier.len();
            return Some(piece);
        }
        let limit = (start + RUN_FEED_SLICE).min(chunk.len());
        let mut end = limit;
        // Barriers starting after `start` cut the piece short.
        for esc in memchr::memchr_iter(0x1b, &chunk[start + 1..limit]) {
            let at = start + 1 + esc;
            if HARVEST_BARRIERS
                .iter()
                .any(|barrier| chunk[at..].starts_with(barrier))
            {
                end = at;
                break;
            }
        }
        let piece = &chunk[start..end];
        start = end;
        Some(piece)
    })
}

impl Pane {
    /// Create a run pane: spawn `command` (validated and resolved by
    /// [`crate::run::prepare_run_command`]) with no shell in between.
    ///
    /// Unlike an ordinary pane, a run pane
    /// - feeds output to the terminal in pieces of at most
    ///   [`RUN_FEED_SLICE`] bytes and harvests every row that enters the
    ///   primary history as text (see [`take_run_output`](Self::take_run_output));
    /// - does not report [`is_exited`](Self::is_exited) as soon as its child
    ///   exits but drains the remaining output first (see
    ///   [`run_status`](Self::run_status));
    /// - can have its whole process tree terminated
    ///   ([`begin_kill_tree`](Self::begin_kill_tree)).
    pub fn new_run(
        id: super::PaneId,
        cols: u16,
        rows: u16,
        command: &RunCommand,
        output_notify: Option<PtyOutputNotify>,
    ) -> Result<Self> {
        let pty = Pty::spawn_run(cols, rows, command, output_notify)?;
        let mut pane = Self::from_pty(id, cols, rows, pty);
        let pos = pane.scrollback_total();
        pane.run = Some(RunPane {
            phase: Phase::Running,
            harvest: Harvester::new(pos),
        });
        Ok(pane)
    }

    /// Whether this pane was created by [`new_run`](Self::new_run).
    pub fn is_run_pane(&self) -> bool {
        self.run.is_some()
    }

    /// Exit state of a run pane (`None` for ordinary panes). Advanced by
    /// [`process_pty_output`](Self::process_pty_output), which the server
    /// must call at least every 100 ms while a run is active: a child that
    /// exits silently produces no output event to wake the tick.
    pub fn run_status(&self) -> Option<RunPaneStatus> {
        self.run.as_ref().map(|run| match run.phase {
            Phase::Running => RunPaneStatus::Running,
            Phase::Draining { exit_code, .. } => RunPaneStatus::Draining { exit_code },
            Phase::Done { exit_code } => RunPaneStatus::Done { exit_code },
        })
    }

    /// Take the text harvested since the previous call: rows that entered
    /// the primary-screen history, soft-wrapped rows joined, a
    /// `--- loomtty: N lines lost ---` line where rows scrolled out unread.
    /// Cheap when nothing is pending. Empty for ordinary panes.
    pub fn take_run_output(&mut self) -> RunOutput {
        match self.run.as_mut() {
            Some(run) => run.harvest.take(),
            None => RunOutput::default(),
        }
    }

    /// Final flush, once: the history rows not harvested yet, then the
    /// visible screen with trailing blank rows removed (an empty screen
    /// adds nothing), and a closing newline for a wrapped last line.
    /// Returns everything not taken so far; harvesting stops. Call it when
    /// [`run_status`](Self::run_status) is `Done`, or before removing the
    /// pane for any other reason. While the alternate screen is still
    /// active the final alternate-screen frame is used as the screen.
    pub fn finish_run_output(&mut self) -> RunOutput {
        if self.run.as_ref().is_some_and(|run| run.harvest.enabled) {
            self.harvest_history();
            let grid = self.term.grid();
            if let Some(run) = self.run.as_mut() {
                let harvest = &mut run.harvest;
                let mut scratch = std::mem::take(&mut harvest.row);
                let rows = visible_rows_with_content(grid, &mut scratch);
                harvest.row = scratch;
                if self
                    .term
                    .mode()
                    .contains(alacritty_terminal::term::TermMode::ALT_SCREEN)
                {
                    harvest.break_wrap();
                }
                for row in 0..rows {
                    harvest.push_row(grid, Line(row as i32));
                }
                harvest.break_wrap();
                harvest.enabled = false;
            }
        }
        self.take_run_output()
    }

    /// Stop harvesting (for example once the log reached its size limit).
    /// Text already harvested can still be taken.
    pub fn stop_run_harvest(&mut self) {
        if let Some(run) = self.run.as_mut() {
            run.harvest.enabled = false;
        }
    }

    /// The visible screen as text, trailing blank rows removed, soft-wrapped
    /// rows joined, each line ending in `\n`; nothing is consumed. Appending
    /// it to the harvested text gives what the pane shows now ("tail while
    /// running"): a line whose start is already harvested continues at the
    /// first screen row.
    pub fn run_screen_text(&self) -> String {
        let grid = self.term.grid();
        let mut row = String::new();
        let rows = visible_rows_with_content(grid, &mut row);
        let mut out = String::new();
        for line in 0..rows {
            let wraps = row_text(grid, Line(line as i32), &mut row);
            out.push_str(&row);
            if !wraps || line + 1 == rows {
                out.push('\n');
            }
        }
        out
    }

    /// Start terminating the run's whole process tree; never blocks. See
    /// [`Pty::begin_kill_tree`]. Follow with
    /// [`poll_kill_tree`](Self::poll_kill_tree) until it is `Done`, and keep
    /// calling [`process_pty_output`](Self::process_pty_output) so the exit
    /// and the remaining output are picked up.
    pub fn begin_kill_tree(&mut self) {
        self.pty.begin_kill_tree();
    }

    /// Advance a kill started with [`begin_kill_tree`](Self::begin_kill_tree);
    /// never blocks. `Done` means the tree is gone (or the 3 s grace ran
    /// out, see [`Pty::poll_kill_tree`]).
    pub fn poll_kill_tree(&mut self) -> TreeKillStatus {
        self.pty.poll_kill_tree()
    }

    /// Feed one PTY chunk; run panes cut it into pieces and harvest after
    /// each one.
    pub(super) fn feed_chunk(&mut self, chunk: &[u8]) {
        if self.run.as_ref().is_some_and(RunPane::harvesting) {
            for piece in feed_pieces(chunk) {
                self.process_one_chunk(piece);
                self.harvest_history();
            }
        } else {
            self.process_one_chunk(chunk);
        }
    }

    /// Append rows that entered the primary history since the last harvest.
    /// Skipped while the alternate screen is active (the primary grid is
    /// not reachable then; its rows are read after the switch back).
    pub(super) fn harvest_history(&mut self) {
        let Some(run) = self.run.as_mut() else {
            return;
        };
        let harvest = &mut run.harvest;
        if !harvest.enabled
            || self
                .term
                .mode()
                .contains(alacritty_terminal::term::TermMode::ALT_SCREEN)
        {
            return;
        }
        let total = self.term.primary_scrollback_total();
        if total <= harvest.pos {
            if total < harvest.pos {
                // History shrank (CSI 3 J, RIS, a resize reflow): resync
                // instead of waiting until the old position is passed again.
                harvest.break_wrap();
                harvest.pos = total;
            }
            return;
        }
        let grid = self.term.grid();
        let mut delta = total - harvest.pos;
        let history = grid.history_size();
        if delta > history {
            let lost = delta - history;
            harvest.break_wrap();
            harvest
                .out
                .push_str(&format!("--- loomtty: {lost} lines lost ---\n"));
            harvest.lost += lost as u64;
            delta = history;
        }
        for back in (1..=delta).rev() {
            harvest.push_row(grid, Line(-(back as i32)));
        }
        harvest.pos = total;
    }

    /// Before a run pane is resized: harvest pending history and, when the
    /// row count shrinks, the top rows the shrink is about to push into
    /// history (they are skipped by the resync afterwards).
    pub(super) fn run_before_resize(&mut self, new_rows: u16) {
        if !self.run.as_ref().is_some_and(RunPane::harvesting) {
            return;
        }
        self.harvest_history();
        if self
            .term
            .mode()
            .contains(alacritty_terminal::term::TermMode::ALT_SCREEN)
        {
            return;
        }
        let grid = self.term.grid();
        let cursor_line = grid.cursor.point.line.0.max(0) as usize;
        let pushed = (cursor_line + 1).saturating_sub(new_rows as usize);
        if let Some(run) = self.run.as_mut() {
            for row in 0..pushed.min(grid.screen_lines()) {
                run.harvest.push_row(grid, Line(row as i32));
            }
        }
    }

    /// After a run pane was resized: the reflow invalidated the history
    /// position, so start again from the current end.
    pub(super) fn run_after_resize(&mut self) {
        let total = self.term.primary_scrollback_total();
        if let Some(run) = self.run.as_mut() {
            run.harvest.break_wrap();
            run.harvest.pos = total;
        }
    }

    /// Run-pane replacement for `check_pty_exit`: Running → Draining when
    /// the child is reaped, Draining → Done when the reader hit EOF (and
    /// its last chunks were fed) or [`RUN_DRAIN_CAP`] passed.
    pub(super) fn advance_run_phase(&mut self) {
        // A pending tree kill progresses with every tick.
        let _: TreeKillStatus = self.pty.poll_kill_tree();
        let Some(phase) = self.run.as_ref().map(|run| run.phase) else {
            return;
        };
        let phase = match phase {
            Phase::Running => match self.pty.try_wait() {
                Some(exit_code) => {
                    self.process_exit_code = Some(exit_code);
                    self.pty.begin_drain_close();
                    Phase::Draining {
                        exit_code,
                        since: Instant::now(),
                    }
                }
                None => Phase::Running,
            },
            other => other,
        };
        let phase = match phase {
            Phase::Draining { exit_code, since } => {
                if self.pty.reader_eof() {
                    // The reader sets EOF after its last send: feed what is
                    // still queued, then the output is complete.
                    if self.drain_and_parse_pty() {
                        self.dirty = true;
                    }
                    Phase::Done { exit_code }
                } else if since.elapsed() >= RUN_DRAIN_CAP {
                    Phase::Done { exit_code }
                } else {
                    Phase::Draining { exit_code, since }
                }
            }
            other => other,
        };
        if matches!(phase, Phase::Done { .. }) {
            self.exited = true;
        }
        if let Some(run) = self.run.as_mut() {
            run.phase = phase;
        }
    }
}
