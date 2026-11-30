use bytes::Bytes;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::damage::DamageAccumulator;

/// Bytes queued for a client above which the tick loop stops building
/// frames for it and lets damage coalesce in its accumulators.
pub(crate) const DATA_HIGH_WATER: usize = 64 * 1024;
/// Once the writer drains a congested client below this, it wakes the tick
/// loop so one frame with the latest state goes out.
pub(crate) const DATA_LOW_WATER: usize = 16 * 1024;
/// Channel permits kept free for control messages (layout, session list,
/// replies). A client with fewer free permits counts as congested.
pub(crate) const CONTROL_RESERVE: usize = 32;
/// Capacity of the per-client frame channel.
pub(crate) const CLIENT_CHANNEL_FRAMES: usize = 256;
/// A client whose writer makes no progress for this long while it has data
/// queued is considered dead and disconnected.
pub(crate) const STALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
/// End-to-end window: bytes written to the transport but not yet confirmed
/// by the client's `FlowAck`. Only applies to clients that send `FlowAck`.
pub(crate) const FLOW_WINDOW: u64 = 128 * 1024;

/// Per-client byte accounting shared between the producers (tick loop and
/// request handlers, under the server lock) and the client's writer task.
#[derive(Clone, Default)]
pub(crate) struct FlowCounters {
    /// Bytes accepted into `tx` but not yet flushed to the transport.
    pub(crate) queued: Arc<AtomicUsize>,
    /// Total bytes the writer has flushed to the transport.
    pub(crate) written: Arc<AtomicU64>,
    /// Set by the tick loop when it skipped this client because it was
    /// congested; the writer (or a FlowAck) clears it and wakes the tick.
    pub(crate) resume_wanted: Arc<AtomicBool>,
}

impl FlowCounters {
    /// Account for `len` bytes the writer just flushed. Returns true when
    /// the tick loop should be woken (a congested client drained).
    pub(crate) fn on_flushed(&self, len: usize) -> bool {
        let prev = self.queued.fetch_sub(len, Ordering::SeqCst);
        self.written.fetch_add(len as u64, Ordering::SeqCst);
        let now = prev.saturating_sub(len);
        now < DATA_LOW_WATER && self.resume_wanted.swap(false, Ordering::SeqCst)
    }
}

pub(crate) struct ClientState {
    pub(crate) id: u64,
    pub(crate) tx: mpsc::Sender<Bytes>,
    pub(crate) damage: HashMap<u64, DamageAccumulator>, // per pane_id
    pub(crate) last_acked_generation: u64,
    /// Per-pane: highest input_seq for which PTY output has already flowed
    /// back. This is what gets advertised as `echo_ack` on data frames — it
    /// guarantees that the framebuffer state in the frame reflects the
    /// effects of the acknowledged input. Equivalent to mosh's
    /// `local_frame_late_acked`.
    pub(crate) max_input_seq: HashMap<u64, u64>,
    /// Per-pane: highest input_seq received but not yet promoted to
    /// `max_input_seq`. Promotion happens after the pane's PTY produces
    /// any output, which proves the application has had a chance to react
    /// to the input. Without this two-stage ack, predictions can be judged
    /// against framebuffer state that hasn't yet caught up to the input.
    pub(crate) received_input_seq: HashMap<u64, u64>,
    /// Per-pane: primary-screen scrollback watermark mirrored to this client.
    ///
    /// This only advances when the client actually receives primary-screen
    /// scrollback. While a pane is in alt-screen, the watermark is preserved
    /// so the server can resend the hidden primary history after alt-screen
    /// exits.
    pub(crate) history_sent: HashMap<u64, usize>,
    /// Consecutive try_send failures. Diagnostic only: slow clients are
    /// coalesced, and only a stalled writer (`STALL_TIMEOUT`) disconnects.
    pub(crate) send_failures: u32,
    pub(crate) cell_width: f32,
    pub(crate) cell_height: f32,
    pub(crate) viewport_width: f32,
    pub(crate) viewport_height: f32,
    /// Which session this client is attached to.
    pub(crate) session_name: String,
    /// Per-pane cursor debounce state. See [`Server::throttle_cursor`]
    /// for the rationale; the entry is absent when the pane is in
    /// alt-screen (which bypasses debounce entirely).
    pub(crate) last_sent_cursor: HashMap<u64, CursorDebounce>,
    /// Byte accounting shared with the writer task.
    pub(crate) flow: FlowCounters,
    /// Stall detection: the `written` value seen last and since when it
    /// has not moved while data was queued.
    pub(crate) stall: StallTracker,
    /// Cumulative bytes the client reported receiving (`FlowAck`). `None`
    /// until the first FlowAck: such clients are not window-limited.
    pub(crate) flow_acked: Option<u64>,
    /// The client's packed package version from its hello (see
    /// `loom_protocol::codec::pack_version`): replies keep to what it
    /// decodes.
    pub(crate) peer_version: u32,
}

#[derive(Default)]
pub(crate) struct StallTracker {
    pub(crate) last_written: u64,
    pub(crate) since: Option<Instant>,
}

impl ClientState {
    /// Enqueue a frame for the writer, accounting its bytes. Never blocks;
    /// on a full (or closed) channel the frame is handed back.
    pub(crate) fn try_send_frame(&self, frame: Bytes) -> Result<(), Bytes> {
        let len = frame.len();
        // Count before sending so the writer can never subtract first.
        self.flow.queued.fetch_add(len, Ordering::SeqCst);
        match self.tx.try_send(frame) {
            Ok(()) => Ok(()),
            Err(e) => {
                self.flow.queued.fetch_sub(len, Ordering::SeqCst);
                Err(match e {
                    mpsc::error::TrySendError::Full(f) | mpsc::error::TrySendError::Closed(f) => f,
                })
            }
        }
    }

    /// Bytes written to the transport that the client has not confirmed.
    pub(crate) fn unacked(&self) -> u64 {
        match self.flow_acked {
            Some(acked) => self
                .flow
                .written
                .load(Ordering::SeqCst)
                .saturating_sub(acked),
            None => 0,
        }
    }

    /// True when new data frames should not be built for this client: the
    /// transport is backed up, so damage stays in the accumulators and is
    /// sent as one up-to-date frame once the writer drains.
    pub(crate) fn is_congested(&self) -> bool {
        self.flow.queued.load(Ordering::SeqCst) > DATA_HIGH_WATER
            || self.tx.capacity() < CONTROL_RESERVE
            || self.unacked() > FLOW_WINDOW
    }

    /// Remember that the tick skipped this client so the writer (or the
    /// next FlowAck) wakes it once the backlog drains.
    pub(crate) fn want_resume(&self) {
        self.flow.resume_wanted.store(true, Ordering::SeqCst);
    }

    /// Update stall detection. Returns true when the client has had data
    /// queued without any write progress for `STALL_TIMEOUT`.
    pub(crate) fn check_stalled(&mut self, now: Instant) -> bool {
        let written = self.flow.written.load(Ordering::SeqCst);
        let queued = self.flow.queued.load(Ordering::SeqCst);
        if queued == 0 || written != self.stall.last_written {
            self.stall.last_written = written;
            self.stall.since = None;
            return false;
        }
        let since = *self.stall.since.get_or_insert(now);
        now.duration_since(since) >= STALL_TIMEOUT
    }
}

#[derive(Clone, Copy)]
pub(crate) struct CursorDebounce {
    /// Last (line, col, shape) actually emitted to this client.
    pub(crate) sent: (i16, u16, u8),
    /// Single-observation candidate awaiting a second confirming tick.
    /// `None` means the most recent observation matched `sent`.
    pub(crate) pending: Option<(i16, u16, u8)>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(cap: usize) -> (ClientState, mpsc::Receiver<Bytes>) {
        let (tx, rx) = mpsc::channel(cap);
        (
            ClientState {
                id: 1,
                tx,
                damage: HashMap::new(),
                last_acked_generation: 0,
                max_input_seq: HashMap::new(),
                received_input_seq: HashMap::new(),
                history_sent: HashMap::new(),
                send_failures: 0,
                cell_width: 8.0,
                cell_height: 16.0,
                viewport_width: 80.0,
                viewport_height: 24.0,
                session_name: "s".into(),
                last_sent_cursor: HashMap::new(),
                flow: FlowCounters::default(),
                stall: StallTracker::default(),
                flow_acked: None,
                peer_version: loom_protocol::codec::MIN_RUN_VERSION,
            },
            rx,
        )
    }

    #[test]
    fn try_send_frame_accounts_bytes_and_returns_frame_when_full() {
        let (c, _rx) = client(1);
        assert!(c.try_send_frame(Bytes::from(vec![0u8; 100])).is_ok());
        assert_eq!(c.flow.queued.load(Ordering::Acquire), 100);
        let back = c.try_send_frame(Bytes::from(vec![1u8; 7])).unwrap_err();
        assert_eq!(back.len(), 7);
        assert_eq!(c.flow.queued.load(Ordering::Acquire), 100);
    }

    #[test]
    fn congestion_follows_queued_bytes_and_flush_wakes_once() {
        let (c, _rx) = client(CLIENT_CHANNEL_FRAMES);
        c.try_send_frame(Bytes::from(vec![0u8; DATA_HIGH_WATER + 1]))
            .unwrap();
        assert!(c.is_congested());
        c.want_resume();
        // Draining below the low-water mark wakes the tick exactly once.
        assert!(c.flow.on_flushed(DATA_HIGH_WATER + 1));
        assert!(!c.is_congested());
        assert!(!c.flow.on_flushed(0));
        assert_eq!(
            c.flow.written.load(Ordering::Acquire),
            (DATA_HIGH_WATER + 1) as u64
        );
    }

    #[test]
    fn few_free_permits_count_as_congestion() {
        let (c, _rx) = client(CONTROL_RESERVE + 1);
        assert!(!c.is_congested());
        c.try_send_frame(Bytes::from_static(b"x")).unwrap();
        c.try_send_frame(Bytes::from_static(b"y")).unwrap();
        assert!(c.is_congested());
    }

    #[test]
    fn flow_window_applies_only_after_first_ack() {
        let (mut c, _rx) = client(CLIENT_CHANNEL_FRAMES);
        c.flow.written.store(FLOW_WINDOW * 4, Ordering::Release);
        assert!(!c.is_congested(), "no FlowAck yet: not window-limited");
        c.flow_acked = Some(0);
        assert!(c.is_congested());
        c.flow_acked = Some(FLOW_WINDOW * 4 - 10);
        assert!(!c.is_congested());
    }

    #[tokio::test(start_paused = true)]
    async fn stall_needs_queued_bytes_without_progress() {
        let (mut c, _rx) = client(CLIENT_CHANNEL_FRAMES);
        let t0 = Instant::now();
        assert!(!c.check_stalled(t0), "nothing queued");
        c.try_send_frame(Bytes::from_static(b"abc")).unwrap();
        assert!(!c.check_stalled(t0));
        assert!(!c.check_stalled(t0 + STALL_TIMEOUT / 2));
        // Progress resets the clock.
        c.flow.on_flushed(1);
        c.try_send_frame(Bytes::from_static(b"d")).unwrap();
        assert!(!c.check_stalled(t0 + STALL_TIMEOUT));
        // The stall clock starts at the first check without progress.
        let t1 = t0 + STALL_TIMEOUT + STALL_TIMEOUT / 2;
        assert!(!c.check_stalled(t1));
        assert!(!c.check_stalled(t1 + STALL_TIMEOUT / 2));
        assert!(c.check_stalled(t1 + STALL_TIMEOUT));
    }
}
