//! Test support: a lossy, delaying UDP relay for exercising the data path
//! on loopback. Used by this crate's and the server's integration tests;
//! not part of the transport itself.

use std::net::SocketAddr;
use std::net::SocketAddrV4;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::net::UdpSocket;

/// Deterministic xorshift so runs are reproducible.
pub struct Rng(pub u64);
impl Rng {
    pub fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    pub fn chance(&mut self, p: f64) -> bool {
        (self.next_u64() % 1_000_000) as f64 / 1_000_000.0 < p
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Impair {
    pub loss: f64,
    /// Probability that a loss starts a burst of 3.
    pub burst: f64,
    pub delay: Duration,
    pub jitter_ms: u64,
}

/// One direction of the relay: receive on `from_sock`, forward through
/// `to_sock` to the address `dest` currently holds.
#[allow(clippy::too_many_arguments)]
fn pump(
    from_sock: Arc<UdpSocket>,
    to_sock: Arc<UdpSocket>,
    dest: Arc<std::sync::Mutex<Option<SocketAddr>>>,
    learn: Option<Arc<std::sync::Mutex<Option<SocketAddr>>>>,
    imp: Impair,
    seed: u64,
    blocked: Arc<AtomicBool>,
) {
    tokio::spawn(async move {
        let mut rng = Rng(seed);
        let mut burst_left = 0u32;
        let mut buf = vec![0u8; 2048];
        loop {
            let Ok((n, src)) = from_sock.recv_from(&mut buf).await else {
                continue;
            };
            if let Some(learn) = &learn {
                *learn.lock().unwrap() = Some(src);
            }
            if blocked.load(Ordering::Relaxed) {
                continue;
            }
            if burst_left > 0 {
                burst_left -= 1;
                continue;
            }
            if rng.chance(imp.loss) {
                if rng.chance(imp.burst) {
                    burst_left = 2;
                }
                continue;
            }
            let Some(to) = *dest.lock().unwrap() else {
                continue;
            };
            let jitter = if imp.jitter_ms > 0 {
                rng.next_u64() % (2 * imp.jitter_ms + 1)
            } else {
                0
            };
            let delay = (imp.delay + Duration::from_millis(jitter))
                .saturating_sub(Duration::from_millis(imp.jitter_ms));
            let data = buf[..n].to_vec();
            let out = to_sock.clone();
            tokio::spawn(async move {
                tokio::time::sleep(delay).await;
                let _ = out.send_to(&data, to).await;
            });
        }
    });
}

pub struct Relay {
    /// Address the client sends to (stands in for the server's address).
    pub client_facing: SocketAddr,
    /// Address the hub sees as the client (advertised as candidate).
    pub hub_facing: SocketAddrV4,
    pub blocked: Arc<AtomicBool>,
}

pub async fn relay(hub: SocketAddr, imp: Impair, seed: u64) -> Relay {
    let c = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let s = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let client_addr = Arc::new(std::sync::Mutex::new(None));
    let hub_addr = Arc::new(std::sync::Mutex::new(Some(hub)));
    let blocked = Arc::new(AtomicBool::new(false));
    // client -> hub
    pump(
        c.clone(),
        s.clone(),
        hub_addr,
        Some(client_addr.clone()),
        imp,
        seed,
        blocked.clone(),
    );
    // hub -> client
    pump(
        s.clone(),
        c.clone(),
        client_addr,
        None,
        imp,
        seed ^ 0x9e37_79b9_7f4a_7c15,
        blocked.clone(),
    );
    let hub_facing = match s.local_addr().unwrap() {
        SocketAddr::V4(a) => a,
        _ => unreachable!(),
    };
    Relay {
        client_facing: c.local_addr().unwrap(),
        hub_facing,
        blocked,
    }
}

pub fn percentile(sorted: &[u64], p: f64) -> u64 {
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx]
}
