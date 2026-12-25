//! Encrypted KCP-over-UDP data path for loomtty remote attach.
//!
//! SSH stays the trust and bootstrap channel: the client asks the server
//! for an upgrade over the existing `ssh -W` stream ([`bootstrap`]), both
//! ends punch a UDP path, and the loomtty byte stream then runs over KCP
//! ([`driver`]) with every datagram sealed by ChaCha20-Poly1305 ([`seal`])
//! and replay-checked ([`replay`]). Small, latency-critical datagrams are
//! sent twice ([`dup`]). The server side multiplexes sessions on one UDP
//! socket ([`hub`]); the client side owns one socket per session
//! ([`client`]).
//!
//! The design is documented in `docs/design/kcp-transport.md`.

pub mod bootstrap;
pub mod client;
pub mod driver;
pub mod dup;
pub mod hub;
pub mod replay;
pub mod seal;
pub mod sys;
pub mod testing;

pub use bootstrap::{SessionParams, Status, UpgradeReply, UpgradeRequest};
pub use client::{ClientEndpoint, EstablishError};
pub use driver::{CloseReason, DriverStats, KcpCloser, KcpStream};
pub use hub::{HubConfig, PendingSession, UdpHub};
pub use seal::SessionKey;

use std::time::Duration;

/// Idle keepalive interval (both directions).
pub const DEFAULT_KEEPALIVE_MS: u16 = 1000;
/// A session with no authenticated datagram for this long is dead.
pub const DEFAULT_DEAD_AFTER_MS: u32 = 15_000;
/// Delay before a small datagram is sent a second time.
pub const DEFAULT_DUP_DELAY_MS: u16 = 15;
/// Only datagrams with at most this much plaintext are duplicated.
pub const DEFAULT_DUP_MAX_BYTES: u16 = 300;
/// Upper bound for `dup_delay_ms` (config validation).
pub const MAX_DUP_DELAY_MS: u16 = 200;
/// How long a bootstrapped session may wait for the client's Select, and
/// how long the client waits for the UpgradeReply.
pub const HANDSHAKE_GRACE: Duration = Duration::from_secs(30);
/// Interval between punch PINGs while the path is being established.
pub const PUNCH_INTERVAL: Duration = Duration::from_millis(100);
/// KCP send window (segments). Also the read high-water mark of the driver.
pub const SND_WND: u16 = 128;
/// KCP receive window (segments).
pub const RCV_WND: u16 = 256;
