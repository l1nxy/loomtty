//! Key-echo latency benchmark against a remote loomtty-server, using the
//! real client connection code (`ssh -W` bootstrap, optional UDP/KCP).
//!
//! It attaches to a dedicated session, sends one printable key and one
//! Backspace alternately every `--interval-ms`, and records the time until
//! a frame for that pane acknowledges each key (`received_ack`: the server
//! has the input; `echo_ack`: the pane's output after it has been sent).
//!
//! ```sh
//! cargo run --release -p loomtty --example remote_echo -- user@host \
//!     --transport kcp --n 1200 --interval-ms 50 --background unix
//! ```
//!
//! Options: `--port N` `--ssh-port N` `--transport auto|kcp|ssh`
//! `--udp-host ADDR` `--punch-timeout-ms N` `--n N` `--interval-ms N`
//! `--session NAME` `--background unix|windows` `--background-cmd CMD`
//! `--keep` (do not kill the session afterwards).

use std::sync::Arc;
use std::time::{Duration, Instant};

use loom_protocol::codec::ClientHello;
use loom_protocol::message::{ClientMessage, ServerMessage};
use loomtty::remote_tools::{
    DisconnectReason, RemoteTransport, RemoteTransportOptions, ServerEvent, connect_remote,
};

/// ~45 KB/s: a 1400-character line every 33 ms.
const BACKGROUND_UNIX: &str = "while :; do printf '%1400s\\n' '' | tr ' ' x; sleep 0.033; done";
/// `while($true){ Write-Output ('x'*1400); Start-Sleep -Milliseconds 33 }`
const BACKGROUND_WINDOWS: &str = "powershell -NoProfile -EncodedCommand dwBoAGkAbABlACgAJAB0AHIAdQBlACkAewAgAFcAcgBpAHQAZQAtAE8AdQB0AHAAdQB0ACAAKAAnAHgAJwAqADEANAAwADAAKQA7ACAAUwB0AGEAcgB0AC0AUwBsAGUAZQBwACAALQBNAGkAbABsAGkAcwBlAGMAbwBuAGQAcwAgADMAMwAgAH0A";

struct Args {
    host: String,
    port: u16,
    ssh_port: u16,
    transport: RemoteTransport,
    udp_host: Option<String>,
    punch_timeout: Duration,
    n: u64,
    interval: Duration,
    session: String,
    background: Option<String>,
    keep: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut it = std::env::args().skip(1);
    let mut a = Args {
        host: String::new(),
        port: 7890,
        ssh_port: 22,
        transport: RemoteTransport::Auto,
        udp_host: None,
        punch_timeout: Duration::from_millis(3000),
        n: 1200,
        interval: Duration::from_millis(50),
        session: "remote-echo-bench".into(),
        background: None,
        keep: false,
    };
    while let Some(arg) = it.next() {
        let mut val = |name: &str| it.next().ok_or(format!("{name} needs a value"));
        match arg.as_str() {
            "--port" => a.port = val("--port")?.parse().map_err(|e| format!("{e}"))?,
            "--ssh-port" => a.ssh_port = val("--ssh-port")?.parse().map_err(|e| format!("{e}"))?,
            "--transport" => a.transport = val("--transport")?.parse()?,
            "--udp-host" => a.udp_host = Some(val("--udp-host")?),
            "--punch-timeout-ms" => {
                a.punch_timeout = Duration::from_millis(
                    val("--punch-timeout-ms")?
                        .parse()
                        .map_err(|e| format!("{e}"))?,
                )
            }
            "--n" => a.n = val("--n")?.parse().map_err(|e| format!("{e}"))?,
            "--interval-ms" => {
                a.interval = Duration::from_millis(
                    val("--interval-ms")?.parse().map_err(|e| format!("{e}"))?,
                )
            }
            "--session" => a.session = val("--session")?,
            "--background" => {
                a.background = Some(match val("--background")?.as_str() {
                    "unix" => BACKGROUND_UNIX.to_string(),
                    "windows" => BACKGROUND_WINDOWS.to_string(),
                    other => return Err(format!("--background unix|windows, got {other}")),
                })
            }
            "--background-cmd" => a.background = Some(val("--background-cmd")?),
            "--keep" => a.keep = true,
            other if other.starts_with("--") => return Err(format!("unknown option {other}")),
            other => a.host = other.to_string(),
        }
    }
    if a.host.is_empty() {
        return Err("usage: remote_echo <user@host> [options]".into());
    }
    Ok(a)
}

fn pct(sorted: &[u64], p: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    sorted[((sorted.len() as f64 - 1.0) * p).round() as usize]
}

fn report(label: &str, mut v: Vec<u64>, n: u64) {
    v.sort_unstable();
    let over = v.iter().filter(|&&x| x > 250).count();
    println!(
        "{label}: n={} lost={} p50={} p90={} p99={} max={} >250ms={:.1}%",
        v.len(),
        n as usize - v.len(),
        pct(&v, 0.5),
        pct(&v, 0.9),
        pct(&v, 0.99),
        v.last().copied().unwrap_or(0),
        over as f64 * 100.0 / v.len().max(1) as f64,
    );
}

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };
    let opts = RemoteTransportOptions {
        transport: args.transport,
        udp_host: args.udp_host.clone(),
        punch_timeout: args.punch_timeout,
    };
    let viewport = ClientHello {
        session_name: args.session.clone(),
        width: 1280,
        height: 800,
        cell_width: 8.0,
        cell_height: 16.0,
    };
    let cancel = Arc::new(tokio::sync::Notify::new());
    let started = Instant::now();
    let (tx, rx) = connect_remote(
        &args.host,
        args.port,
        args.ssh_port,
        opts,
        viewport,
        None,
        cancel.clone(),
    )
    .unwrap_or_else(|e| {
        eprintln!("connect failed: {e}");
        std::process::exit(1)
    });

    // Wait for the initial StateSync to learn the pane to type into.
    let pane = loop {
        match rx.recv_timeout(Duration::from_secs(60)) {
            Ok(ServerEvent::Control(ServerMessage::StateSync { pane_ids, .. })) => {
                break pane_ids[0];
            }
            Ok(ServerEvent::Disconnected(r)) => {
                eprintln!("disconnected before attach: {r}");
                std::process::exit(1);
            }
            Ok(_) => {}
            Err(_) => {
                eprintln!("no StateSync within 60 s");
                std::process::exit(1);
            }
        }
    };
    println!(
        "attached to {} session {:?} pane {pane} in {} ms (transport {:?})",
        args.host,
        args.session,
        started.elapsed().as_millis(),
        args.transport
    );
    if let Some(cmd) = &args.background {
        let _ = tx.send(ClientMessage::RunCommand {
            session_name: args.session.clone(),
            command: cmd.clone(),
            cwd: None,
            wait: false,
        });
        std::thread::sleep(Duration::from_secs(2));
    }

    let n = args.n;
    let t0 = Instant::now();
    let sent: Arc<Vec<std::sync::atomic::AtomicU64>> =
        Arc::new((0..=n).map(|_| Default::default()).collect());
    let sender = {
        let tx = tx.clone();
        let sent = sent.clone();
        let interval = args.interval;
        std::thread::spawn(move || {
            let mut next = Instant::now();
            for seq in 1..=n {
                next += interval;
                let data = if seq % 2 == 1 {
                    b"a".to_vec()
                } else {
                    vec![0x7f]
                };
                sent[seq as usize].store(
                    t0.elapsed().as_micros() as u64,
                    std::sync::atomic::Ordering::Relaxed,
                );
                if tx
                    .send(ClientMessage::Input {
                        pane_id: pane,
                        data,
                        input_seq: seq,
                    })
                    .is_err()
                {
                    break;
                }
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
            }
        })
    };

    let mut recv_at = vec![0u64; n as usize + 1];
    let mut echo_at = vec![0u64; n as usize + 1];
    let (mut best_recv, mut best_echo) = (0u64, 0u64);
    let deadline = t0 + args.interval * n as u32 + Duration::from_secs(10);
    let mut disconnected: Option<DisconnectReason> = None;
    while Instant::now() < deadline && best_recv < n {
        let ev = match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(ev) => ev,
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => continue,
            Err(_) => break,
        };
        let meta = match &ev {
            ServerEvent::CellDelta(d) if d.meta.pane_id == pane => d.meta,
            ServerEvent::FullPaneSync(s) if s.meta.pane_id == pane => s.meta,
            ServerEvent::Disconnected(r) => {
                disconnected = Some(r.clone());
                break;
            }
            _ => continue,
        };
        let now = t0.elapsed().as_micros() as u64;
        for seq in best_recv + 1..=meta.received_ack.min(n) {
            recv_at[seq as usize] = now;
        }
        best_recv = best_recv.max(meta.received_ack);
        for seq in best_echo + 1..=meta.echo_ack.min(n) {
            echo_at[seq as usize] = now;
        }
        best_echo = best_echo.max(meta.echo_ack);
    }
    let _ = sender.join();

    let lat = |at: &[u64]| -> Vec<u64> {
        (1..=n as usize)
            .filter(|&i| at[i] > 0)
            .map(|i| {
                at[i].saturating_sub(sent[i].load(std::sync::atomic::Ordering::Relaxed)) / 1000
            })
            .collect()
    };
    let label = format!(
        "{:?}{}",
        args.transport,
        if args.background.is_some() {
            " +background"
        } else {
            ""
        }
    );
    report(&format!("{label} received_ack"), lat(&recv_at), n);
    report(&format!("{label} echo_ack"), lat(&echo_at), n);
    if let Some(r) = disconnected {
        println!("DISCONNECTED during the run: {r}");
    }
    if !args.keep {
        let _ = tx.send(ClientMessage::KillSession {
            session_name: args.session.clone(),
        });
        std::thread::sleep(Duration::from_millis(500));
    }
    cancel.notify_one();
    std::thread::sleep(Duration::from_millis(300));
}
