//! ssh for both binaries: the `ssh -W` stdio tunnel the client's remote
//! sessions, probes and control connections use (and the server's
//! connection pool), the ssh options of a control connection, and the
//! validation every ssh destination passes first.

mod tunnel;
pub mod validate;

pub use tunnel::{STDERR_TAIL_CAP, SshTunnel, ssh_gave_up};

/// ssh options for a control connection: never prompt (an agent cannot
/// answer), fail fast on an unreachable host, accept a first-seen host key
/// the same way `loomtty remote`'s probe does, and keep a long quiet wait
/// (`recv --wait`, a long `run`) from being cut by a middlebox.
pub const SSH_OPTS: &[&str] = &[
    "-o",
    "BatchMode=yes",
    "-o",
    "ConnectTimeout=10",
    "-o",
    "StrictHostKeyChecking=accept-new",
    "-o",
    "ServerAliveInterval=30",
    "-o",
    "ServerAliveCountMax=3",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_options_keep_quiet_connections_alive() {
        let joined = SSH_OPTS.join(" ");
        assert!(joined.contains("ServerAliveInterval=30"));
        assert!(joined.contains("ServerAliveCountMax=3"));
        assert!(joined.contains("BatchMode=yes"));
    }
}
