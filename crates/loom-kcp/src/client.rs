//! Client side: one UDP socket per session.

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;

use crate::bootstrap::SessionParams;
use crate::driver::{DatagramSink, DriverConfig, KcpStream, Role, spawn_driver};
use crate::seal::peek_header;
use crate::sys::{UdpPair, bind_udp, is_transient_recv_error};

#[derive(Debug)]
pub enum EstablishError {
    /// No authenticated PONG within the punch timeout.
    Timeout,
    /// The driver ended before the path came up.
    Failed(String),
}

impl std::fmt::Display for EstablishError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EstablishError::Timeout => write!(f, "UDP path not established in time"),
            EstablishError::Failed(s) => write!(f, "UDP session failed: {s}"),
        }
    }
}

impl std::error::Error for EstablishError {}

/// The client's UDP socket, bound before the upgrade request so its port
/// can be advertised.
pub struct ClientEndpoint {
    pair: UdpPair,
    local: SocketAddr,
}

impl ClientEndpoint {
    /// Bind on all IPv4 interfaces, unconnected (so the peer may roam).
    /// Must be called inside a tokio runtime.
    pub fn bind() -> io::Result<ClientEndpoint> {
        Self::bind_on(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)))
    }

    pub fn bind_on(addr: SocketAddr) -> io::Result<ClientEndpoint> {
        let pair = bind_udp(addr)?;
        let local = pair.recv.local_addr()?;
        Ok(ClientEndpoint { pair, local })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local
    }

    /// The endpoint to advertise to a server at `server`: the local
    /// address the OS would use to reach it (learned by connecting a
    /// throwaway UDP socket, which sends nothing) plus our bound port.
    pub fn advertise_for(&self, server: Ipv4Addr) -> io::Result<SocketAddrV4> {
        let ip = match self.local.ip() {
            IpAddr::V4(ip) if !ip.is_unspecified() => ip,
            _ => {
                let probe = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
                probe.connect((server, 9))?;
                match probe.local_addr()?.ip() {
                    IpAddr::V4(ip) if !ip.is_unspecified() => ip,
                    _ => {
                        return Err(io::Error::new(
                            io::ErrorKind::AddrNotAvailable,
                            "no local IPv4 address toward the server",
                        ));
                    }
                }
            }
        };
        Ok(SocketAddrV4::new(ip, self.local.port()))
    }

    /// Punch toward `server_addrs` (the server's IPs at the hub port) and
    /// wait for an authenticated PONG. On success the session's byte
    /// stream is returned; on failure everything is torn down.
    pub async fn establish(
        self,
        params: &SessionParams,
        server_addrs: &[SocketAddr],
        timeout: Duration,
    ) -> Result<KcpStream, EstablishError> {
        let sid = params.session_id;
        let (tx, rx) = mpsc::channel(crate::hub::SESSION_QUEUE);
        let recv = self.pair.recv;
        let forward = tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];
            loop {
                match recv.recv_from(&mut buf).await {
                    Ok((n, from)) => {
                        if peek_header(&buf[..n]).is_some_and(|(s, _)| s == sid)
                            && tx.send((buf[..n].to_vec(), from)).await.is_err()
                        {
                            break;
                        }
                    }
                    Err(e) if is_transient_recv_error(&e) => continue,
                    Err(e) => {
                        log::warn!("kcp client receive error: {e}");
                        break;
                    }
                }
            }
        });
        let cfg = DriverConfig::from_params(Role::Client, params, server_addrs.to_vec());
        let sink: Arc<dyn DatagramSink> = self.pair.send;
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let mut spawned = spawn_driver(cfg, rx, sink, Some(stop_rx));
        // The forwarder ends with the driver.
        let driver = spawned.done;
        let done = tokio::spawn(async move {
            let reason = driver
                .await
                .unwrap_or(crate::driver::CloseReason::InboundClosed);
            forward.abort();
            reason
        });
        match tokio::time::timeout(timeout, spawned.established.wait_for(|v| *v)).await {
            Ok(Ok(_)) => Ok(KcpStream {
                io: spawned.app,
                done,
                stats: spawned.stats,
                closer: Some(crate::driver::KcpCloser::new(stop_tx)),
            }),
            Ok(Err(_)) => Err(EstablishError::Failed("driver ended".into())),
            Err(_) => {
                // Stop the driver (no peer yet, so it ends at once); its
                // wrapper then stops the receive forwarder.
                let _ = stop_tx.send(true);
                Err(EstablishError::Timeout)
            }
        }
    }
}
