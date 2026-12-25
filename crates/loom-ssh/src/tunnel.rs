//! The `ssh -W 127.0.0.1:<port>` stdio tunnel.

use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Max bytes of ssh stderr to retain for error classification. 8 KiB comfortably
/// covers the multi-line error messages openssh emits and caps memory if the
/// far end decides to spew.
pub const STDERR_TAIL_CAP: usize = 8 * 1024;

/// Shared handle to a bounded ring buffer of the most recent ssh stderr bytes.
#[derive(Clone, Default)]
struct StderrTail(Arc<Mutex<Vec<u8>>>);

impl StderrTail {
    fn snapshot(&self) -> String {
        let guard = self.0.lock().unwrap();
        String::from_utf8_lossy(&guard).into_owned()
    }
}

/// Drain an `AsyncRead` into the shared tail buffer, keeping only the last
/// `STDERR_TAIL_CAP` bytes. Completes when the stream closes.
async fn drain_stderr<R>(mut reader: R, tail: StderrTail)
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;
    let mut buf = [0u8; 4096];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                let mut guard = tail.0.lock().unwrap();
                guard.extend_from_slice(&buf[..n]);
                if guard.len() > STDERR_TAIL_CAP {
                    let drop = guard.len() - STDERR_TAIL_CAP;
                    guard.drain(..drop);
                }
            }
            Err(_) => break,
        }
    }
}

/// A spawned ssh stdio-tunnel with its stderr drain task already running.
/// Centralizes the "pipe + drain + kill + wait" dance so its users can't
/// drift on the details (stderr must be read or ssh blocks; kill must
/// precede wait; the drain task must be awaited before snapshotting the
/// tail). Dropping it kills ssh.
pub struct SshTunnel {
    child: tokio::process::Child,
    stdin: Option<tokio::process::ChildStdin>,
    stdout: Option<tokio::process::ChildStdout>,
    stderr_task: tokio::task::JoinHandle<()>,
    tail: StderrTail,
}

impl SshTunnel {
    /// Spawn `ssh -p PORT -W 127.0.0.1:REMOTE [extra_opts…] -- HOST` with
    /// all three std streams piped. `extra_opts` is forwarded verbatim
    /// between the base forwarding flags and the `--` separator.
    pub async fn spawn(
        host: &str,
        remote_port: u16,
        ssh_port: u16,
        extra_opts: &[&str],
    ) -> io::Result<Self> {
        let mut cmd = tokio::process::Command::new("ssh");
        cmd.args(["-p", &ssh_port.to_string()])
            // The remote listener binds 127.0.0.1 only. `localhost` may resolve
            // to ::1 first on the remote, and some sshd builds (Win32-OpenSSH)
            // then fail the forward without trying 127.0.0.1.
            .args(["-W", &format!("127.0.0.1:{remote_port}")])
            .args(extra_opts)
            .arg("--")
            .arg(host)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            // Harden against future early-returns / panics between spawn and
            // shutdown: without this the ssh child would linger until the
            // tokio runtime tears down.
            .kill_on_drop(true);
        // ssh.exe is a console program: launched from the GUI-subsystem
        // loomtty-gui.exe or the tray server (no console to inherit)
        // Windows would pop a new console window for every tunnel and
        // probe. Its stdio is piped, so it never needs one.
        #[cfg(windows)]
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
        let mut child = cmd.spawn()?;
        let stdin = child.stdin.take().expect("stdin piped");
        let stdout = child.stdout.take().expect("stdout piped");
        let stderr = child.stderr.take().expect("stderr piped");
        let tail = StderrTail::default();
        let stderr_task = tokio::spawn(drain_stderr(stderr, tail.clone()));
        Ok(SshTunnel {
            child,
            stdin: Some(stdin),
            stdout: Some(stdout),
            stderr_task,
            tail,
        })
    }

    /// Consume the stdio pair so the caller can hand them to a protocol
    /// helper. Callable once.
    pub fn take_stdio(&mut self) -> (tokio::process::ChildStdin, tokio::process::ChildStdout) {
        (
            self.stdin.take().expect("stdio already taken"),
            self.stdout.take().expect("stdio already taken"),
        )
    }

    /// Borrow the stdio pair while the tunnel keeps it (before
    /// [`SshTunnel::take_stdio`]).
    pub fn stdio_mut(
        &mut self,
    ) -> (
        &mut tokio::process::ChildStdin,
        &mut tokio::process::ChildStdout,
    ) {
        (
            self.stdin.as_mut().expect("stdio present"),
            self.stdout.as_mut().expect("stdio present"),
        )
    }

    /// What ssh has written to stderr so far, while it may still run.
    pub fn stderr_so_far(&self) -> String {
        self.tail.snapshot()
    }

    /// Resolve once ssh's stderr shows a fatal error (see [`ssh_gave_up`]).
    /// Win32-OpenSSH's ssh.exe does not exit after one while its stdin
    /// pipe is open, so its stdout never reaches EOF and a read alone would
    /// wait for its deadline.
    pub async fn gave_up(&self) {
        loop {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if ssh_gave_up(&self.tail.snapshot()) {
                // Let the rest of the error (ssh writes it line by line) arrive.
                tokio::time::sleep(Duration::from_millis(200)).await;
                return;
            }
        }
    }

    /// Kill ssh, wait for it to exit, await the stderr drain, and return the
    /// exit status alongside the trimmed tail. Invariant: after this returns,
    /// no background resources from this tunnel are still running.
    pub async fn shutdown(mut self) -> (Option<std::process::ExitStatus>, String) {
        self.shutdown_inner().await
    }

    /// Close our end of the tunnel and give ssh `grace` to deliver what we
    /// already wrote and exit on its own (the server closes the forwarded
    /// connection after reading it), then shut down as usual. Used after
    /// Select('K'): killing ssh right after writing could lose that byte.
    pub async fn close_gracefully(
        mut self,
        grace: Duration,
    ) -> (Option<std::process::ExitStatus>, String) {
        drop(self.stdin.take());
        let _ = tokio::time::timeout(grace, self.child.wait()).await;
        self.shutdown_inner().await
    }

    async fn shutdown_inner(&mut self) -> (Option<std::process::ExitStatus>, String) {
        let _ = self.child.kill().await;
        let exit_status = self.child.wait().await.ok();
        let _ = (&mut self.stderr_task).await;
        let snapshot = self.tail.snapshot();
        (exit_status, snapshot.trim().to_string())
    }
}

/// Whether ssh's stderr contains a line ssh prints only when it gives up.
/// Warnings that ssh survives (e.g. `Load key "...": Permission denied`)
/// do not count.
pub fn ssh_gave_up(stderr: &str) -> bool {
    stderr.lines().any(|line| {
        let l = line.trim().to_ascii_lowercase();
        l.contains("stdio forwarding failed")
            || l.contains("administratively prohibited")
            || l.contains(": permission denied (")
            || l.contains("could not resolve hostname")
            || l.contains("host key verification failed")
            || l.starts_with("ssh: connect to host")
            || l.starts_with("banner exchange:")
            || l.starts_with("kex_exchange_identification:")
            || l.starts_with("connection closed by")
            || l.starts_with("connection reset by")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stderr_tail_is_bounded() {
        let tail = StderrTail::default();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            // Feed more than the cap and verify only the trailing window is kept.
            let mut huge = Vec::new();
            for _ in 0..16 {
                huge.extend_from_slice(&b"x".repeat(1024));
            }
            huge.extend_from_slice(b"FINAL");
            let reader = std::io::Cursor::new(huge);
            drain_stderr(tokio::io::BufReader::new(reader), tail.clone()).await;
        });
        let snapshot = tail.snapshot();
        assert!(snapshot.len() <= STDERR_TAIL_CAP);
        assert!(snapshot.ends_with("FINAL"));
    }

    #[test]
    fn fatal_ssh_errors_are_told_apart_from_warnings() {
        for fatal in [
            "banner exchange: Connection to UNKNOWN port -1: Connection refused\r\n",
            "nobody@127.0.0.1: Permission denied (publickey,password).\n",
            "ssh: connect to host build.example port 22: Connection timed out\n",
            "ssh: Could not resolve hostname nope: Name or service not known\n",
            "Host key verification failed.\n",
            "channel 0: open failed: connect failed: Connection refused\nstdio forwarding failed\n",
            "kex_exchange_identification: read: Connection reset by peer\n",
        ] {
            assert!(ssh_gave_up(fatal), "{fatal}");
        }
        for survivable in [
            "",
            "Load key \"C:\\\\Users\\\\me/.ssh/id_rsa\": Permission denied\n",
            "Warning: Permanently added 'build.example' (ED25519) to the list of known hosts.\n",
            // "open failed" alone: ssh still prints the final line next.
            "channel 0: open failed: connect failed: Connection refused\n",
        ] {
            assert!(!ssh_gave_up(survivable), "{survivable}");
        }
    }
}
