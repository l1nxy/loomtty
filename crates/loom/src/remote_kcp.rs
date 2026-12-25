//! Client-side helpers for the UDP (KCP) remote transport: transport
//! resolution, the per-host negative cache, finding the server's UDP
//! address, and byte counting for end-to-end flow control.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use loom_config::schema::RemoteTransport;
use tokio::io::{AsyncRead, ReadBuf};

/// How long a host that fell back to SSH is not offered KCP again.
pub const NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(600);

/// Transport settings for one remote connection.
#[derive(Debug, Clone)]
pub struct RemoteTransportOptions {
    pub transport: RemoteTransport,
    /// Explicit UDP target (per-host `udp_host`); otherwise derived from
    /// `ssh -G`.
    pub udp_host: Option<String>,
    pub punch_timeout: Duration,
}

impl Default for RemoteTransportOptions {
    fn default() -> Self {
        RemoteTransportOptions {
            transport: RemoteTransport::Ssh,
            udp_host: None,
            punch_timeout: Duration::from_millis(3000),
        }
    }
}

/// CLI `--transport` > per-host `transport` > `[remote] transport`.
pub fn resolve_transport(
    cli: Option<RemoteTransport>,
    host: Option<RemoteTransport>,
    default: RemoteTransport,
) -> RemoteTransport {
    cli.or(host).unwrap_or(default)
}

/// Options for a connection to `host:port` from the loaded config.
pub fn options_for(
    config: &loom_config::schema::RemoteConfig,
    cli: Option<RemoteTransport>,
    host: &str,
    port: u16,
) -> RemoteTransportOptions {
    let saved = config
        .hosts
        .iter()
        .find(|h| h.host == host && h.port == port)
        .or_else(|| config.hosts.iter().find(|h| h.host == host));
    RemoteTransportOptions {
        transport: resolve_transport(cli, saved.and_then(|h| h.transport), config.transport),
        udp_host: saved
            .map(|h| h.udp_host.trim().to_string())
            .filter(|h| !h.is_empty()),
        punch_timeout: Duration::from_millis(config.kcp_punch_timeout_ms),
    }
}

/// Hosts that recently fell back to SSH (UDP blocked, server without KCP).
#[derive(Default)]
pub struct NegativeCache {
    until: HashMap<String, Instant>,
}

impl NegativeCache {
    pub fn insert(&mut self, key: &str, now: Instant) {
        self.until.insert(key.to_string(), now + NEGATIVE_CACHE_TTL);
    }

    pub fn contains(&mut self, key: &str, now: Instant) -> bool {
        match self.until.get(key) {
            Some(&until) if now < until => true,
            Some(_) => {
                self.until.remove(key);
                false
            }
            None => false,
        }
    }
}

fn negative_cache() -> &'static Mutex<NegativeCache> {
    static CACHE: std::sync::OnceLock<Mutex<NegativeCache>> = std::sync::OnceLock::new();
    CACHE.get_or_init(Mutex::default)
}

pub fn cache_key(host: &str, port: u16) -> String {
    format!("{host}:{port}")
}

/// Remember that `key` should use plain SSH for a while.
pub fn remember_fallback(key: &str) {
    negative_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key, Instant::now());
}

fn flow_capable() -> &'static Mutex<std::collections::HashSet<String>> {
    static SET: std::sync::OnceLock<Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    SET.get_or_init(Mutex::default)
}

/// Remember that the server at `key` answered an upgrade request, which
/// proves it understands `FlowAck`. Servers that predate the upgrade drop
/// the connection on an unknown client message, so a client only sends
/// `FlowAck` to servers it has seen answer (in this process).
pub fn remember_flow_capable(key: &str) {
    flow_capable()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key.to_string());
}

/// Forget it again (the server closed on an upgrade request: replaced by
/// an older build).
pub fn forget_flow_capable(key: &str) {
    flow_capable()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(key);
}

/// Whether `key` is known to understand `FlowAck`.
pub fn is_flow_capable(key: &str) -> bool {
    flow_capable()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(key)
}

/// The transport to actually attempt: `auto` for a negative-cached host
/// becomes `ssh`.
pub fn effective_transport(requested: RemoteTransport, key: &str) -> RemoteTransport {
    if requested == RemoteTransport::Auto
        && negative_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(key, Instant::now())
    {
        RemoteTransport::Ssh
    } else {
        requested
    }
}

/// The `hostname` field of `ssh -G` output (the effective host name after
/// `~/.ssh/config` aliases).
pub fn parse_ssh_g_hostname(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let mut parts = line.splitn(2, char::is_whitespace);
        match (parts.next(), parts.next()) {
            (Some(k), Some(v)) if k.eq_ignore_ascii_case("hostname") => {
                let v = v.trim();
                (!v.is_empty()).then(|| v.to_string())
            }
            _ => None,
        }
    })
}

/// Strip `user@` and IPv6 brackets from an SSH target.
fn bare_host(target: &str) -> &str {
    let host = target.rsplit_once('@').map_or(target, |(_, h)| h);
    host.trim_start_matches('[').trim_end_matches(']')
}

async fn ssh_effective_hostname(host: &str, ssh_port: u16) -> Option<String> {
    let mut cmd = tokio::process::Command::new("ssh");
    cmd.args(["-G", "-p", &ssh_port.to_string(), "--", host])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    let out = tokio::time::timeout(Duration::from_secs(5), cmd.output())
        .await
        .ok()?
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_ssh_g_hostname(&String::from_utf8_lossy(&out.stdout))
}

async fn lookup_ipv4(name: &str) -> Vec<Ipv4Addr> {
    if let Ok(ip) = name.parse::<Ipv4Addr>() {
        return vec![ip];
    }
    if name.parse::<IpAddr>().is_ok() {
        // IPv6 literal: the v1 data path is IPv4 only.
        return Vec::new();
    }
    let mut out = Vec::new();
    if let Ok(addrs) = tokio::net::lookup_host((name, 0)).await {
        for a in addrs {
            if let IpAddr::V4(ip) = a.ip()
                && !out.contains(&ip)
            {
                out.push(ip);
            }
        }
    }
    out
}

/// IPv4 addresses to send UDP to: `udp_host` if configured, else the
/// effective host name from `ssh -G` (falling back to the SSH target).
pub async fn resolve_udp_targets(
    host: &str,
    ssh_port: u16,
    udp_host: Option<&str>,
) -> Vec<Ipv4Addr> {
    if let Some(udp_host) = udp_host {
        return lookup_ipv4(udp_host).await;
    }
    let name = match ssh_effective_hostname(host, ssh_port).await {
        Some(n) => n,
        None => bare_host(host).to_string(),
    };
    lookup_ipv4(bare_host(&name)).await
}

/// Counts bytes read through it (for `FlowAck`).
pub struct CountingReader<R> {
    inner: R,
    count: Arc<AtomicU64>,
}

impl<R> CountingReader<R> {
    pub fn new(inner: R) -> (Self, Arc<AtomicU64>) {
        let count = Arc::new(AtomicU64::new(0));
        (
            CountingReader {
                inner,
                count: count.clone(),
            },
            count,
        )
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for CountingReader<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let res = Pin::new(&mut self.inner).poll_read(cx, buf);
        let n = buf.filled().len() - before;
        self.count.fetch_add(n as u64, Ordering::Relaxed);
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_config::schema::{RemoteConfig, RemoteHostConfig};

    #[test]
    fn transport_precedence() {
        use RemoteTransport::*;
        assert_eq!(resolve_transport(Some(Ssh), Some(Kcp), Auto), Ssh);
        assert_eq!(resolve_transport(None, Some(Kcp), Auto), Kcp);
        assert_eq!(resolve_transport(None, None, Ssh), Ssh);
        assert_eq!(resolve_transport(None, None, Auto), Auto);
    }

    #[test]
    fn options_come_from_the_matching_saved_host() {
        let mut cfg = RemoteConfig {
            transport: RemoteTransport::Ssh,
            kcp_punch_timeout_ms: 1200,
            ..RemoteConfig::default()
        };
        let mut h = RemoteHostConfig::new("box", "user@box", 7890, 22);
        h.transport = Some(RemoteTransport::Kcp);
        h.udp_host = " 10.1.2.3 ".into();
        cfg.hosts.push(h);
        let o = options_for(&cfg, None, "user@box", 7890);
        assert_eq!(o.transport, RemoteTransport::Kcp);
        assert_eq!(o.udp_host.as_deref(), Some("10.1.2.3"));
        assert_eq!(o.punch_timeout, Duration::from_millis(1200));
        let o = options_for(&cfg, Some(RemoteTransport::Auto), "user@box", 7890);
        assert_eq!(o.transport, RemoteTransport::Auto);
        let o = options_for(&cfg, None, "other", 7890);
        assert_eq!(o.transport, RemoteTransport::Ssh);
        assert_eq!(o.udp_host, None);
    }

    #[test]
    fn negative_cache_expires() {
        let mut c = NegativeCache::default();
        let t0 = Instant::now();
        c.insert("h:1", t0);
        assert!(c.contains("h:1", t0 + Duration::from_secs(1)));
        assert!(!c.contains("h:2", t0));
        assert!(!c.contains("h:1", t0 + NEGATIVE_CACHE_TTL + Duration::from_secs(1)));
        // Expired entries are removed.
        assert!(!c.contains("h:1", t0));
    }

    #[test]
    fn flow_capability_is_remembered_and_forgotten() {
        let key = "flow-cap-test-host:7890";
        assert!(!is_flow_capable(key));
        remember_flow_capable(key);
        assert!(is_flow_capable(key));
        forget_flow_capable(key);
        assert!(!is_flow_capable(key));
    }

    #[test]
    fn forced_modes_ignore_the_negative_cache() {
        let key = "neg-cache-test-host:7890";
        remember_fallback(key);
        assert_eq!(
            effective_transport(RemoteTransport::Auto, key),
            RemoteTransport::Ssh
        );
        assert_eq!(
            effective_transport(RemoteTransport::Kcp, key),
            RemoteTransport::Kcp
        );
    }

    #[test]
    fn ssh_g_hostname_parsing() {
        let out = "user me\nhostname devbox.example.com\nport 22\n";
        assert_eq!(
            parse_ssh_g_hostname(out).as_deref(),
            Some("devbox.example.com")
        );
        assert_eq!(
            parse_ssh_g_hostname("hostname 192.0.2.7\r\n").as_deref(),
            Some("192.0.2.7")
        );
        assert_eq!(
            parse_ssh_g_hostname("hostname fe80::1\n").as_deref(),
            Some("fe80::1")
        );
        assert_eq!(parse_ssh_g_hostname("user me\nport 22\n"), None);
        // `hostkeyalias` and friends must not match.
        assert_eq!(parse_ssh_g_hostname("hostkeyalias x\n"), None);
    }

    #[test]
    fn bare_host_strips_user_and_brackets() {
        assert_eq!(bare_host("user@box"), "box");
        assert_eq!(bare_host("box"), "box");
        assert_eq!(bare_host("u@[::1]"), "::1");
    }

    #[tokio::test]
    async fn ipv4_literals_resolve_and_ipv6_is_skipped() {
        assert_eq!(
            lookup_ipv4("192.0.2.9").await,
            vec![Ipv4Addr::new(192, 0, 2, 9)]
        );
        assert!(lookup_ipv4("::1").await.is_empty());
        assert_eq!(
            resolve_udp_targets("ignored", 22, Some("127.0.0.1")).await,
            vec![Ipv4Addr::LOCALHOST]
        );
    }

    #[tokio::test]
    async fn counting_reader_counts() {
        let data = vec![1u8; 1000];
        let (mut r, count) = CountingReader::new(&data[..]);
        let mut sink = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut r, &mut sink)
            .await
            .unwrap();
        assert_eq!(count.load(Ordering::Relaxed), 1000);
    }
}
