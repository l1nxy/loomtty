//! Transport-level test: hub + client endpoint through a lossy, delaying
//! UDP relay on loopback. Measures key-echo latency with background output.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use loom_kcp::bootstrap::UpgradeReply;
use loom_kcp::testing::{Impair, percentile, relay};
use loom_kcp::{ClientEndpoint, EstablishError, HubConfig, UdpHub};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::Instant;

const KEYS: u32 = 300;
const KEY_INTERVAL: Duration = Duration::from_millis(20);
const BG_INTERVAL: Duration = Duration::from_millis(33);
const BG_SIZE: usize = 1500;
const REPLY_SIZE: usize = 1024;

/// Run one key-echo measurement; returns sorted latencies in ms.
async fn key_echo(dup_delay_ms: u16, seed: u64) -> Vec<u64> {
    let hub = UdpHub::bind(HubConfig {
        bind: std::net::Ipv4Addr::LOCALHOST,
        dup_delay_ms,
        ..HubConfig::default()
    })
    .unwrap();
    let imp = Impair {
        loss: 0.05,
        burst: 0.1,
        delay: Duration::from_millis(90),
        jitter_ms: 10,
    };
    let relay = relay(hub.local_addr(), imp, seed).await;
    let pending = hub.create_session(&[relay.hub_facing]).unwrap();
    let UpgradeReply::Ok(params) = pending.reply() else {
        panic!("expected OK reply")
    };
    let endpoint = ClientEndpoint::bind_on("127.0.0.1:0".parse().unwrap()).unwrap();
    let client = endpoint
        .establish(&params, &[relay.client_facing], Duration::from_secs(5))
        .await
        .expect("path established through the relay");
    let server = pending.activate();

    // Server application: echo REPLY_SIZE bytes per 16-byte key and stream
    // BG_SIZE bytes every BG_INTERVAL. Messages: tag u8, seq u32, len u16.
    let (mut srv_r, mut srv_w) = tokio::io::split(server.io);
    let (key_tx, mut key_rx) = tokio::sync::mpsc::unbounded_channel::<u32>();
    tokio::spawn(async move {
        let mut key = [0u8; 16];
        while srv_r.read_exact(&mut key).await.is_ok() {
            let seq = u32::from_le_bytes(key[..4].try_into().unwrap());
            if key_tx.send(seq).is_err() {
                break;
            }
        }
    });
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = stop.clone();
    tokio::spawn(async move {
        let mut bg = tokio::time::interval(BG_INTERVAL);
        let mut bg_seq = 0u32;
        let msg = |tag: u8, seq: u32, len: usize| {
            let mut m = vec![tag];
            m.extend_from_slice(&seq.to_le_bytes());
            m.extend_from_slice(&(len as u16).to_le_bytes());
            m.resize(7 + len, b'x');
            m
        };
        loop {
            tokio::select! {
                seq = key_rx.recv() => {
                    let Some(seq) = seq else { break };
                    if srv_w.write_all(&msg(b'E', seq, REPLY_SIZE)).await.is_err() {
                        break;
                    }
                }
                _ = bg.tick() => {
                    if stop_srv.load(Ordering::Relaxed) {
                        continue;
                    }
                    bg_seq += 1;
                    if srv_w.write_all(&msg(b'B', bg_seq, BG_SIZE)).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    let (mut cli_r, mut cli_w) = tokio::io::split(client.io);
    let sent_at: Arc<Vec<AtomicU64>> = Arc::new((0..KEYS).map(|_| AtomicU64::new(0)).collect());
    let t0 = Instant::now();
    let sent_w = sent_at.clone();
    let sender = tokio::spawn(async move {
        let mut tick = tokio::time::interval(KEY_INTERVAL);
        for seq in 0..KEYS {
            tick.tick().await;
            let mut key = [0u8; 16];
            key[..4].copy_from_slice(&seq.to_le_bytes());
            sent_w[seq as usize].store(t0.elapsed().as_micros() as u64, Ordering::Relaxed);
            cli_w.write_all(&key).await.unwrap();
        }
        cli_w
    });
    let mut latencies = Vec::with_capacity(KEYS as usize);
    let deadline = Instant::now() + Duration::from_secs(60);
    while latencies.len() < KEYS as usize {
        let mut head = [0u8; 7];
        tokio::time::timeout_at(deadline, cli_r.read_exact(&mut head))
            .await
            .expect("all keys answered before the deadline")
            .expect("stream alive");
        let len = u16::from_le_bytes([head[5], head[6]]) as usize;
        let mut body = vec![0u8; len];
        cli_r.read_exact(&mut body).await.unwrap();
        if head[0] == b'E' {
            let seq = u32::from_le_bytes(head[1..5].try_into().unwrap()) as usize;
            let sent = sent_at[seq].load(Ordering::Relaxed);
            let now = t0.elapsed().as_micros() as u64;
            latencies.push((now - sent) / 1000);
        }
    }
    stop.store(true, Ordering::Relaxed);
    let _ = sender.await;
    assert!(!client.done.is_finished(), "session ended during the run");

    latencies.sort_unstable();
    latencies
}

fn report(label: &str, l: &[u64]) {
    let over = l.iter().filter(|&&v| v > 250).count() as f64 * 100.0 / l.len() as f64;
    eprintln!(
        "{label}: n={} p50={} p90={} p99={} max={} >250ms={over:.1}%",
        l.len(),
        percentile(l, 0.5),
        percentile(l, 0.9),
        percentile(l, 0.99),
        l[l.len() - 1],
    );
}

/// 5 % loss (with occasional bursts) and 90 ms ± 10 ms each way, with a
/// ~45 KB/s background stream. A TCP-style collapse or unbounded buffering
/// shows up as multi-second latencies; the bounds separate "works" from
/// "regressed" while staying robust on a loaded machine.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn key_echo_stays_bounded_over_lossy_link_with_background_output() {
    let with_dup = key_echo(loom_kcp::DEFAULT_DUP_DELAY_MS, 0x1234_5678).await;
    report("kcp+dup", &with_dup);
    let p99 = percentile(&with_dup, 0.99);
    let max = with_dup[with_dup.len() - 1];
    assert!(p99 < 1000, "p99 {p99} ms");
    assert!(max < 2000, "max {max} ms");
    // Without duplication: reported for comparison only.
    let without = key_echo(0, 0x1234_5678).await;
    report("kcp (no dup)", &without);
}

#[tokio::test]
async fn blocked_udp_times_out_quickly() {
    let hub = UdpHub::bind(HubConfig {
        bind: std::net::Ipv4Addr::LOCALHOST,
        ..HubConfig::default()
    })
    .unwrap();
    let imp = Impair {
        loss: 0.0,
        burst: 0.0,
        delay: Duration::from_millis(1),
        jitter_ms: 0,
    };
    let relay = relay(hub.local_addr(), imp, 7).await;
    relay.blocked.store(true, Ordering::Relaxed);
    let pending = hub.create_session(&[relay.hub_facing]).unwrap();
    let UpgradeReply::Ok(params) = pending.reply() else {
        panic!()
    };
    let endpoint = ClientEndpoint::bind_on("127.0.0.1:0".parse().unwrap()).unwrap();
    let started = Instant::now();
    let err = endpoint
        .establish(&params, &[relay.client_facing], Duration::from_millis(500))
        .await
        .err()
        .expect("no path through a blocked relay");
    assert!(matches!(err, EstablishError::Timeout));
    assert!(started.elapsed() < Duration::from_secs(2));
    drop(pending);
    // Discarded sessions leave the hub.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(hub.session_count(), 0);
}
