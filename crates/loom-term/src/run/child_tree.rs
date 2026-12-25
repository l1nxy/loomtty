//! A helper process (such as `git` preparing a `--tree` run) started so
//! that it and every process it starts can be ended together: in a process
//! group of its own on Unix, in an anonymous Job on Windows.

use std::io;
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

/// How long the processes get to exit after the polite signal (Unix
/// SIGTERM) before they are killed, and how long the kill is waited for.
pub const CHILD_TREE_GRACE: Duration = Duration::from_secs(3);

const POLL: Duration = Duration::from_millis(20);

/// A child process together with the processes it starts.
#[derive(Debug)]
pub struct ChildTree {
    child: Child,
    /// `None` when the Job could not be created or the child had already
    /// exited; [`kill_tree`](Self::kill_tree) then ends the child alone.
    #[cfg(windows)]
    job: Option<crate::pty::win_job::Job>,
}

impl ChildTree {
    /// Spawn `cmd` as the leader of a new process group (Unix) or put it
    /// into a new Job right after it started (Windows; a process it starts
    /// in that first instant is not in the Job).
    pub fn spawn(cmd: &mut Command) -> io::Result<ChildTree> {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let child = cmd.spawn()?;
        #[cfg(windows)]
        let job = {
            use std::os::windows::io::AsRawHandle;
            crate::pty::win_job::Job::for_process(child.as_raw_handle() as _)
        };
        Ok(ChildTree {
            child,
            #[cfg(windows)]
            job,
        })
    }

    /// The child itself (to take its pipes).
    pub fn child_mut(&mut self) -> &mut Child {
        &mut self.child
    }

    /// [`Child::try_wait`] of the child.
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    /// End the child and every process it started, and wait until they are
    /// gone, each wait bounded by [`CHILD_TREE_GRACE`]. Call it only while
    /// the child has not been reaped (`try_wait` has not returned a status).
    ///
    /// Unix: SIGTERM to the group (git removes its lock files on it); once
    /// the leader exited, or after the grace period, SIGKILL to the group;
    /// then the leader is reaped and the group waited for. The unreaped
    /// leader keeps the group id reserved while it is signalled.
    ///
    /// Windows: `TerminateJobObject`, then wait until the Job is empty and
    /// reap the child. Without a Job only the child is terminated.
    pub fn kill_tree(&mut self) {
        #[cfg(unix)]
        {
            use crate::pty::unix_tree;
            match libc::pid_t::try_from(self.child.id()) {
                Ok(pgid) if pgid > 0 => {
                    unsafe { libc::kill(-pgid, libc::SIGTERM) };
                    wait_until(|| unix_tree::leader_exited(pgid));
                    unsafe { libc::kill(-pgid, libc::SIGKILL) };
                    self.reap();
                    if !wait_until(|| unix_tree::group_empty(pgid)) {
                        log::warn!(
                            "process group {pgid} still alive {CHILD_TREE_GRACE:?} after SIGKILL"
                        );
                    }
                }
                _ => {
                    let _ = self.child.kill();
                    self.reap();
                }
            }
        }
        #[cfg(windows)]
        {
            match &self.job {
                Some(job) => {
                    job.terminate();
                    if !wait_until(|| job.active_processes() == Some(0)) {
                        log::warn!(
                            "process tree still alive {CHILD_TREE_GRACE:?} after termination"
                        );
                    }
                }
                None => {
                    let _ = self.child.kill();
                }
            }
            self.reap();
        }
    }

    fn reap(&mut self) {
        let child = &mut self.child;
        if !wait_until(|| !matches!(child.try_wait(), Ok(None))) {
            log::warn!("child not reapable {CHILD_TREE_GRACE:?} after it was killed");
        }
    }
}

/// Poll `done` until it holds or [`CHILD_TREE_GRACE`] passed; whether it
/// held.
fn wait_until(mut done: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    loop {
        if done() {
            return true;
        }
        if start.elapsed() >= CHILD_TREE_GRACE {
            return false;
        }
        std::thread::sleep(POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A shell that starts a grandchild which records that it outlived the
    /// kill, unless it is killed with the tree.
    #[test]
    fn kill_tree_ends_grandchildren() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp =
            std::env::temp_dir().join(format!("loom-child-tree-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let marker = tmp.join("late.txt");
        #[cfg(unix)]
        let mut cmd = {
            let mut cmd = Command::new("/bin/sh");
            cmd.arg("-c").arg(format!(
                "(sleep 2; echo late > '{}') & wait",
                marker.display()
            ));
            cmd
        };
        #[cfg(windows)]
        let mut cmd = {
            let grand = tmp.join("grand.cmd");
            std::fs::write(
                &grand,
                format!(
                    "@ping -n 3 127.0.0.1 >nul\r\n@echo late> \"{}\"\r\n",
                    marker.display()
                ),
            )
            .unwrap();
            let outer = tmp.join("outer.cmd");
            std::fs::write(
                &outer,
                format!(
                    "@start \"\" /b cmd /d /c \"{}\"\r\n@ping -n 30 127.0.0.1 >nul\r\n",
                    grand.display()
                ),
            )
            .unwrap();
            let mut cmd = Command::new("cmd");
            cmd.args(["/d", "/c"]).arg(&outer);
            cmd
        };
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let mut tree = ChildTree::spawn(&mut cmd).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        assert!(tree.try_wait().unwrap().is_none());
        let started = Instant::now();
        tree.kill_tree();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(tree.try_wait().unwrap().is_some(), "reaped");
        std::thread::sleep(Duration::from_secs(3));
        assert!(!marker.exists(), "the grandchild outlived the kill");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
