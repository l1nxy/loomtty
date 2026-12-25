//! Selective duplication of small, latency-critical datagrams.
//!
//! A sealed datagram is sent a second time `delay` after the first when its
//! plaintext is at most `max_bytes`, a token bucket has budget, and the
//! sender is not backlogged. The copy is byte-identical (same packet
//! number), so the receiver's replay window drops whichever arrives second.

use std::collections::VecDeque;
use std::time::Duration;

use tokio::time::Instant;

/// Sustained duplication budget per session and direction.
pub const DUP_RATE_BYTES_PER_SEC: f64 = 16.0 * 1024.0;
/// Burst duplication budget.
pub const DUP_BURST_BYTES: f64 = 4.0 * 1024.0;

#[derive(Debug, Clone)]
pub struct TokenBucket {
    rate: f64,
    burst: f64,
    tokens: f64,
    last: Instant,
}

impl TokenBucket {
    pub fn new(rate: f64, burst: f64, now: Instant) -> TokenBucket {
        TokenBucket {
            rate,
            burst,
            tokens: burst,
            last: now,
        }
    }

    /// Take `n` tokens if available.
    pub fn take(&mut self, n: usize, now: Instant) -> bool {
        let dt = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = now;
        self.tokens = (self.tokens + dt * self.rate).min(self.burst);
        if self.tokens >= n as f64 {
            self.tokens -= n as f64;
            true
        } else {
            false
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct DupPolicy {
    /// Zero disables duplication.
    pub delay: Duration,
    /// Plaintext size limit.
    pub max_bytes: usize,
}

/// Duplication scheduler: decides which datagrams get a copy and holds the
/// copies until they are due.
#[derive(Debug)]
pub struct Duplicator {
    policy: DupPolicy,
    bucket: TokenBucket,
    queue: VecDeque<(Instant, Vec<u8>)>,
    scheduled: u64,
}

impl Duplicator {
    pub fn new(policy: DupPolicy, now: Instant) -> Duplicator {
        Duplicator {
            policy,
            bucket: TokenBucket::new(DUP_RATE_BYTES_PER_SEC, DUP_BURST_BYTES, now),
            queue: VecDeque::new(),
            scheduled: 0,
        }
    }

    /// Consider duplicating a just-sent datagram. `plain_len` is its
    /// plaintext size (kind + body). Returns true when a copy was scheduled.
    pub fn consider(
        &mut self,
        plain_len: usize,
        datagram: &[u8],
        backlogged: bool,
        now: Instant,
    ) -> bool {
        if self.policy.delay.is_zero()
            || plain_len > self.policy.max_bytes
            || backlogged
            || !self.bucket.take(datagram.len(), now)
        {
            return false;
        }
        self.queue
            .push_back((now + self.policy.delay, datagram.to_vec()));
        self.scheduled += 1;
        true
    }

    /// Pop the next copy that is due at `now`.
    pub fn pop_due(&mut self, now: Instant) -> Option<Vec<u8>> {
        match self.queue.front() {
            Some((due, _)) if *due <= now => self.queue.pop_front().map(|(_, d)| d),
            _ => None,
        }
    }

    pub fn next_due(&self) -> Option<Instant> {
        self.queue.front().map(|(due, _)| *due)
    }

    /// Total copies scheduled so far.
    pub fn scheduled(&self) -> u64 {
        self.scheduled
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dup(delay_ms: u64, max: usize, now: Instant) -> Duplicator {
        Duplicator::new(
            DupPolicy {
                delay: Duration::from_millis(delay_ms),
                max_bytes: max,
            },
            now,
        )
    }

    #[tokio::test(start_paused = true)]
    async fn small_datagram_is_copied_once_after_delay() {
        let t0 = Instant::now();
        let mut d = dup(15, 300, t0);
        assert!(d.consider(100, &[1u8; 134], false, t0));
        assert_eq!(d.next_due(), Some(t0 + Duration::from_millis(15)));
        assert!(d.pop_due(t0 + Duration::from_millis(14)).is_none());
        assert_eq!(
            d.pop_due(t0 + Duration::from_millis(15)).unwrap(),
            vec![1u8; 134]
        );
        assert!(d.pop_due(t0 + Duration::from_secs(1)).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn large_backlogged_or_disabled_never_copied() {
        let t0 = Instant::now();
        let mut d = dup(15, 300, t0);
        assert!(!d.consider(301, &[0u8; 335], false, t0));
        assert!(d.consider(300, &[0u8; 334], false, t0));
        assert!(!d.consider(10, &[0u8; 44], true, t0));
        let mut off = dup(0, 300, t0);
        assert!(!off.consider(10, &[0u8; 44], false, t0));
    }

    #[tokio::test(start_paused = true)]
    async fn token_bucket_limits_then_refills() {
        let t0 = Instant::now();
        let mut d = dup(15, 1200, t0);
        let dg = [0u8; 1024];
        // 4 KiB burst = four 1 KiB copies.
        for _ in 0..4 {
            assert!(d.consider(990, &dg, false, t0));
        }
        assert!(!d.consider(990, &dg, false, t0));
        // 16 KiB/s refills 1 KiB in 62.5 ms.
        assert!(!d.consider(990, &dg, false, t0 + Duration::from_millis(30)));
        assert!(d.consider(990, &dg, false, t0 + Duration::from_millis(100)));
        assert_eq!(d.scheduled(), 5);
    }
}
