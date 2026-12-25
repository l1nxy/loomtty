//! Server side: one UDP socket multiplexing all KCP sessions.

use std::collections::HashMap;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::DuplexStream;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::bootstrap::{SessionParams, Status, UpgradeReply};
use crate::driver::{
    CloseReason, DatagramSink, DriverConfig, DriverStats, Inbound, KcpStream, Role, spawn_driver,
};
use crate::seal::{SessionKey, peek_header};
use crate::sys::{bind_udp, is_transient_recv_error};

/// Sessions per server process (active + pending).
pub const MAX_SESSIONS: usize = 16;
/// Sessions bootstrapped but not yet selected.
pub const MAX_PENDING: usize = 4;
/// Datagrams queued per session between the hub and its driver; beyond
/// this they are dropped (to KCP that is loss).
pub const SESSION_QUEUE: usize = 64;

#[derive(Debug, Clone)]
pub struct HubConfig {
    /// Address to bind (`0.0.0.0` = all IPv4 interfaces).
    pub bind: Ipv4Addr,
    /// 0 = OS-assigned.
    pub udp_port: u16,
    pub dup_delay_ms: u16,
    pub dup_max_bytes: u16,
}

impl Default for HubConfig {
    fn default() -> Self {
        HubConfig {
            bind: Ipv4Addr::UNSPECIFIED,
            udp_port: 0,
            dup_delay_ms: crate::DEFAULT_DUP_DELAY_MS,
            dup_max_bytes: crate::DEFAULT_DUP_MAX_BYTES,
        }
    }
}

struct Entry {
    tx: mpsc::Sender<Inbound>,
    pending: bool,
}

type Table = Arc<Mutex<HashMap<u64, Entry>>>;

fn lock(table: &Table) -> std::sync::MutexGuard<'_, HashMap<u64, Entry>> {
    table.lock().unwrap_or_else(|e| e.into_inner())
}

pub struct UdpHub {
    cfg: HubConfig,
    local: SocketAddr,
    send: Arc<std::net::UdpSocket>,
    table: Table,
    shutdown: watch::Sender<bool>,
    recv_task: JoinHandle<()>,
}

impl UdpHub {
    /// Bind the hub socket and start its receive task. Must be called
    /// inside a tokio runtime.
    pub fn bind(cfg: HubConfig) -> io::Result<Arc<UdpHub>> {
        let pair = bind_udp(SocketAddr::V4(SocketAddrV4::new(cfg.bind, cfg.udp_port)))?;
        let local = pair.recv.local_addr()?;
        let table: Table = Arc::default();
        let recv_task = tokio::spawn(recv_loop(pair.recv, table.clone()));
        let (shutdown, _) = watch::channel(false);
        log::info!("kcp hub listening on udp {local}");
        Ok(Arc::new(UdpHub {
            cfg,
            local,
            send: pair.send,
            table,
            shutdown,
            recv_task,
        }))
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local
    }

    pub fn port(&self) -> u16 {
        self.local.port()
    }

    pub fn session_count(&self) -> usize {
        lock(&self.table).len()
    }

    pub fn pending_count(&self) -> usize {
        lock(&self.table).values().filter(|e| e.pending).count()
    }

    /// Allocate a session for a bootstrapping client and start punching
    /// toward its candidates. `Err(Status::Busy)` when the limits are hit.
    pub fn create_session(
        self: &Arc<Self>,
        candidates: &[SocketAddrV4],
    ) -> Result<PendingSession, Status> {
        let key = SessionKey::generate().map_err(|e| {
            log::error!("kcp: cannot generate session key: {e}");
            Status::Error
        })?;
        let (tx, rx) = mpsc::channel(SESSION_QUEUE);
        let session_id = {
            let mut table = lock(&self.table);
            let pending = table.values().filter(|e| e.pending).count();
            if table.len() >= MAX_SESSIONS || pending >= MAX_PENDING {
                return Err(Status::Busy);
            }
            let sid = loop {
                let mut b = [0u8; 8];
                getrandom::fill(&mut b).map_err(|_| Status::Error)?;
                let sid = u64::from_le_bytes(b);
                if sid != 0 && !table.contains_key(&sid) {
                    break sid;
                }
            };
            table.insert(sid, Entry { tx, pending: true });
            sid
        };
        let params = SessionParams {
            session_id,
            key,
            udp_port: self.port(),
            dup_delay_ms: self.cfg.dup_delay_ms,
            dup_max_bytes: self.cfg.dup_max_bytes,
            keepalive_ms: crate::DEFAULT_KEEPALIVE_MS,
            dead_after_ms: crate::DEFAULT_DEAD_AFTER_MS,
        };
        let targets = candidates.iter().map(|c| SocketAddr::V4(*c)).collect();
        let cfg = DriverConfig::from_params(Role::Server, &params, targets);
        let sink: Arc<dyn DatagramSink> = self.send.clone();
        let spawned = spawn_driver(cfg, rx, sink, Some(self.shutdown.subscribe()));
        let table = self.table.clone();
        let driver = spawned.done;
        let done = tokio::spawn(async move {
            let reason = driver.await.unwrap_or(CloseReason::InboundClosed);
            lock(&table).remove(&session_id);
            reason
        });
        log::info!(
            "kcp session {session_id:016x} created, punching {} candidate(s)",
            candidates.len()
        );
        Ok(PendingSession {
            hub: self.clone(),
            params,
            app: Some(spawned.app),
            done: Some(done),
            stats: spawned.stats,
        })
    }

    /// Ask every session to flush and send CLOSE, then wait up to `grace`
    /// for them to finish.
    pub async fn close_all(&self, grace: Duration) {
        let _ = self.shutdown.send(true);
        let deadline = tokio::time::Instant::now() + grace;
        while self.session_count() > 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

impl Drop for UdpHub {
    fn drop(&mut self) {
        self.recv_task.abort();
    }
}

async fn recv_loop(sock: tokio::net::UdpSocket, table: Table) {
    let mut buf = vec![0u8; 2048];
    loop {
        match sock.recv_from(&mut buf).await {
            Ok((n, from)) => {
                // Unknown or malformed: dropped silently, never answered.
                let Some((sid, _)) = peek_header(&buf[..n]) else {
                    continue;
                };
                let tx = lock(&table).get(&sid).map(|e| e.tx.clone());
                if let Some(tx) = tx {
                    let _ = tx.try_send((buf[..n].to_vec(), from));
                }
            }
            Err(e) if is_transient_recv_error(&e) => continue,
            Err(e) => {
                log::warn!("kcp hub receive error: {e}");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

/// A bootstrapped session waiting for the client's Select. Dropping it
/// without [`PendingSession::activate`] discards the session.
pub struct PendingSession {
    hub: Arc<UdpHub>,
    params: SessionParams,
    app: Option<DuplexStream>,
    done: Option<JoinHandle<CloseReason>>,
    stats: Arc<DriverStats>,
}

impl PendingSession {
    pub fn session_id(&self) -> u64 {
        self.params.session_id
    }

    /// The reply to send over the SSH stream (contains the key).
    pub fn reply(&self) -> UpgradeReply {
        UpgradeReply::Ok(self.params.clone())
    }

    pub fn stats(&self) -> Arc<DriverStats> {
        self.stats.clone()
    }

    /// The client selected KCP: hand out the session's byte stream.
    pub fn activate(mut self) -> KcpStream {
        if let Some(e) = lock(&self.hub.table).get_mut(&self.params.session_id) {
            e.pending = false;
        }
        KcpStream {
            io: self.app.take().expect("app pipe present until activate"),
            done: self.done.take().expect("driver present until activate"),
            stats: self.stats.clone(),
            // Server sessions close with their pipe or the hub's close_all.
            closer: None,
        }
    }

    /// The client stayed on SSH (or never selected): drop the session.
    pub fn discard(self) {}
}

impl Drop for PendingSession {
    fn drop(&mut self) {
        if self.app.is_some() {
            // Removing the entry drops the driver's inbound sender, which
            // ends the driver.
            lock(&self.hub.table).remove(&self.params.session_id);
            log::debug!("kcp session {:016x} discarded", self.params.session_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::seal::{Direction, Kind, Opener, Sealer};

    fn loopback_cfg() -> HubConfig {
        HubConfig {
            bind: Ipv4Addr::LOCALHOST,
            ..HubConfig::default()
        }
    }

    #[tokio::test]
    async fn limits_pending_sessions_and_discard_frees_slots() {
        let hub = UdpHub::bind(loopback_cfg()).unwrap();
        let cand = ["127.0.0.1:9".parse().unwrap()];
        let mut held = Vec::new();
        for _ in 0..MAX_PENDING {
            held.push(hub.create_session(&cand).unwrap());
        }
        assert_eq!(hub.create_session(&cand).err(), Some(Status::Busy));
        held.pop().unwrap().discard();
        assert_eq!(hub.pending_count(), MAX_PENDING - 1);
        let again = hub.create_session(&cand).unwrap();
        assert_ne!(again.session_id(), 0);
        // Activation moves a session out of the pending count.
        let _stream = again.activate();
        assert_eq!(hub.pending_count(), MAX_PENDING - 1);
        assert_eq!(hub.session_count(), MAX_PENDING);
    }

    #[tokio::test]
    async fn unauthenticated_datagrams_get_no_answer_and_punches_are_sealed() {
        let hub = UdpHub::bind(loopback_cfg()).unwrap();
        let probe = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let probe_addr = match probe.local_addr().unwrap() {
            SocketAddr::V4(a) => a,
            _ => unreachable!(),
        };
        // Garbage and a datagram for an unknown session: no reply.
        probe.send_to(b"hello", hub.local_addr()).await.unwrap();
        let mut fake = Sealer::new(
            &SessionKey::from_bytes([1; 32]),
            99,
            Direction::ClientToServer,
        );
        let dg = fake.seal(Kind::Ping, &[0; 9]).unwrap();
        probe.send_to(&dg, hub.local_addr()).await.unwrap();
        let mut buf = [0u8; 2048];
        let quiet =
            tokio::time::timeout(Duration::from_millis(300), probe.recv_from(&mut buf)).await;
        assert!(quiet.is_err(), "hub answered an unauthenticated datagram");

        // A real session punches toward its candidate with sealed PINGs.
        let pending = hub.create_session(&[probe_addr]).unwrap();
        let UpgradeReply::Ok(params) = pending.reply() else {
            panic!()
        };
        let (n, from) = tokio::time::timeout(Duration::from_secs(2), probe.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(from, hub.local_addr());
        let mut opener = Opener::new(&params.key, params.session_id, Direction::ServerToClient);
        let opened = opener.open(&buf[..n]).unwrap();
        assert_eq!(opened.kind, Kind::Ping);
        drop(pending);
    }

    #[tokio::test]
    async fn close_all_waits_for_sessions() {
        let hub = UdpHub::bind(loopback_cfg()).unwrap();
        let pending = hub
            .create_session(&["127.0.0.1:9".parse().unwrap()])
            .unwrap();
        let stream = pending.activate();
        hub.close_all(Duration::from_secs(2)).await;
        assert_eq!(hub.session_count(), 0);
        assert_eq!(stream.done.await.unwrap(), CloseReason::Shutdown);
    }
}
