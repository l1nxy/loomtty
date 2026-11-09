//! Sliding-window replay protection for packet numbers.

/// Number of packet numbers below the highest one that are still tracked.
pub const WINDOW: u64 = 1024;
const WORDS: usize = (WINDOW / 64) as usize;

/// Highest accepted packet number plus a bitmap of the `WINDOW` numbers at
/// and below it. Bit `i` stands for packet number `max - i`.
#[derive(Debug, Clone)]
pub struct ReplayWindow {
    max: u64,
    bits: [u64; WORDS],
}

impl Default for ReplayWindow {
    fn default() -> Self {
        Self::new()
    }
}

impl ReplayWindow {
    pub fn new() -> Self {
        ReplayWindow {
            max: 0,
            bits: [0; WORDS],
        }
    }

    /// Highest packet number accepted so far (0 = none).
    pub fn max(&self) -> u64 {
        self.max
    }

    /// Cheap check before decryption: could `pn` be accepted?
    pub fn precheck(&self, pn: u64) -> bool {
        if pn == 0 {
            return false;
        }
        if pn > self.max {
            return true;
        }
        let offset = self.max - pn;
        if offset >= WINDOW {
            return false;
        }
        !self.bit(offset)
    }

    /// Record `pn` as received (call only after authentication). Returns
    /// false if it was not acceptable after all (duplicate or too old).
    pub fn commit(&mut self, pn: u64) -> bool {
        if !self.precheck(pn) {
            return false;
        }
        if pn > self.max {
            self.shift(pn - self.max);
            self.max = pn;
            self.set(0);
        } else {
            self.set(self.max - pn);
        }
        true
    }

    fn bit(&self, offset: u64) -> bool {
        let (w, b) = ((offset / 64) as usize, offset % 64);
        self.bits[w] & (1u64 << b) != 0
    }

    fn set(&mut self, offset: u64) {
        let (w, b) = ((offset / 64) as usize, offset % 64);
        self.bits[w] |= 1u64 << b;
    }

    /// Move every bit `s` positions towards older offsets.
    fn shift(&mut self, s: u64) {
        if s >= WINDOW {
            self.bits = [0; WORDS];
            return;
        }
        let ws = (s / 64) as usize;
        let bs = (s % 64) as u32;
        for j in (0..WORDS).rev() {
            let mut v = 0u64;
            if j >= ws {
                v = self.bits[j - ws] << bs;
                if bs > 0 && j > ws {
                    v |= self.bits[j - ws - 1] >> (64 - bs);
                }
            }
            self.bits[j] = v;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_is_never_valid() {
        let mut w = ReplayWindow::new();
        assert!(!w.precheck(0));
        assert!(!w.commit(0));
    }

    #[test]
    fn in_order_and_duplicates() {
        let mut w = ReplayWindow::new();
        for pn in 1..=100 {
            assert!(w.commit(pn));
        }
        for pn in 1..=100 {
            assert!(!w.precheck(pn), "duplicate {pn} accepted");
        }
        assert_eq!(w.max(), 100);
    }

    #[test]
    fn out_of_order_within_window() {
        let mut w = ReplayWindow::new();
        assert!(w.commit(10));
        assert!(w.commit(7));
        assert!(w.commit(9));
        assert!(!w.commit(7));
        assert!(w.commit(8));
        assert!(w.commit(11));
        assert!(!w.commit(9));
    }

    #[test]
    fn too_old_is_rejected() {
        let mut w = ReplayWindow::new();
        assert!(w.commit(2000));
        assert!(!w.precheck(2000 - WINDOW));
        assert!(w.precheck(2000 - WINDOW + 1));
    }

    #[test]
    fn large_forward_jump_clears_history() {
        let mut w = ReplayWindow::new();
        for pn in 1..=50 {
            w.commit(pn);
        }
        assert!(w.commit(50 + 10 * WINDOW));
        // Everything before the window is too old now.
        assert!(!w.precheck(50));
        // Numbers inside the new window were never seen.
        assert!(w.precheck(50 + 10 * WINDOW - 5));
    }

    #[test]
    fn shift_across_word_boundaries_keeps_seen_bits() {
        let mut w = ReplayWindow::new();
        let seen = [1u64, 2, 63, 64, 65, 127, 128, 500];
        for &pn in &seen {
            assert!(w.commit(pn));
        }
        // Shifts by 1, 63, 64, 65 and 100 bits.
        for step in [1u64, 63, 64, 65, 100] {
            let next = w.max() + step;
            assert!(w.commit(next));
            for &pn in &seen {
                if w.max() - pn < WINDOW {
                    assert!(!w.precheck(pn), "seen {pn} accepted after shift {step}");
                }
            }
            assert!(!w.precheck(next), "new max accepted twice");
        }
        // Unseen numbers in between stay acceptable.
        assert!(w.precheck(3));
        assert!(w.precheck(66));
    }
}
