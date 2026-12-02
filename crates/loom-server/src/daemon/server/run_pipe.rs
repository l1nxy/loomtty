//! `loomtty run --pipe`: the program runs without a terminal, and its
//! stdout and stderr go byte for byte to `<id>.out` and `<id>.err`.
//!
//! [`PipeProc::start`] starts the process tree
//! ([`loom_term::run::spawn_piped`]), one thread per stream that copies it
//! to its file (at most [`RUN_LOG_MAX_BYTES`] each; past that the rest is
//! read and dropped), and a watcher thread that waits for the program to
//! exit, or kills the tree when [`PipeProc::kill`] asks. The streams then
//! get [`DRAIN_WAIT`] to reach their end: a process the program left
//! running may hold a pipe open. It is not killed (as in a pane); what it
//! writes after that is not kept, and the run's message says so. Then the
//! watcher reports a [`PipeEnd`] to [`Server::pipe_finished`], which
//! finishes the run the usual way.
//!
//! Everything else (registration, timeout, stop, records, cleanup) is
//! shared with pane runs in `run.rs`.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use loom_protocol::codec::VERSION_0_5_0;
use loom_protocol::message::{RunEnd, RunInfo, RunStream, RunStreams, ServerMessage};
use loom_session::run::{RUN_LOG_CHUNK_MAX, RUN_LOG_MAX_BYTES, validate_run_id};
use loom_term::run::{ChildTree, RunCommand};

use super::Server;
use super::run_log;

/// How long the streams get to reach their end after the program exited.
pub(super) const DRAIN_WAIT: Duration = Duration::from_secs(3);
/// How often the watcher looks at the program while it runs.
const POLL: Duration = Duration::from_millis(50);
const READ_BUF: usize = 64 * 1024;
const OPEN_MESSAGE: &str = "the program's output was still open 3 s after it exited (a \
                            process it started may still be writing); the rest is not kept";

pub(super) fn stream_path(dir: &Path, id: &str, stream: RunStream) -> PathBuf {
    match stream {
        RunStream::Stdout => dir.join(format!("{id}.out")),
        RunStream::Stderr => dir.join(format!("{id}.err")),
    }
}

/// Where one stream goes.
struct Sink {
    file: File,
    written: u64,
    /// Output was dropped: the cap was reached or a write failed.
    capped: bool,
    /// The run has ended: nothing more is kept.
    stopped: bool,
}

impl Sink {
    fn keep(&mut self, data: &[u8]) {
        if self.stopped || self.capped {
            return;
        }
        let room = RUN_LOG_MAX_BYTES.saturating_sub(self.written);
        let take = data.len().min(usize::try_from(room).unwrap_or(usize::MAX));
        if let Err(e) = self.file.write_all(&data[..take]) {
            log::error!("run output write failed, output dropped from here: {e}");
            self.capped = true;
            return;
        }
        self.written += take as u64;
        if take < data.len() {
            self.capped = true;
        }
    }
}

type Shared<T> = Arc<Mutex<T>>;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// How a `--pipe` run's process ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PipeEnd {
    pub(super) exit_code: Option<i32>,
    pub(super) streams: RunStreams,
    /// Output was dropped (64 MiB cap or a failed write).
    pub(super) capped: bool,
    /// A stream was still open [`DRAIN_WAIT`] after the exit.
    pub(super) open: bool,
}

/// A running `--pipe` process, held by its run.
pub(super) struct PipeProc {
    tree: Shared<ChildTree>,
    kill: Arc<AtomicBool>,
    exited: Arc<AtomicBool>,
    sinks: [Shared<Sink>; 2],
    watcher: std::thread::Thread,
}

impl PipeProc {
    /// Create (or empty) `out` and `err`, start `command`, and call
    /// `on_end` from the watcher thread once it has ended.
    pub(super) fn start(
        command: &RunCommand,
        out: &Path,
        err: &Path,
        on_end: impl FnOnce(PipeEnd) + Send + 'static,
    ) -> Result<PipeProc, String> {
        let result = Self::start_inner(command, out, err, on_end);
        if result.is_err() {
            let _ = std::fs::remove_file(out);
            let _ = std::fs::remove_file(err);
        }
        result
    }

    fn start_inner(
        command: &RunCommand,
        out: &Path,
        err: &Path,
        on_end: impl FnOnce(PipeEnd) + Send + 'static,
    ) -> Result<PipeProc, String> {
        let sink = |path: &Path| {
            run_log::open_private(path, true)
                .map(|file| {
                    Arc::new(Mutex::new(Sink {
                        file,
                        written: 0,
                        capped: false,
                        stopped: false,
                    }))
                })
                .map_err(|e| format!("cannot create {}: {e}", path.display()))
        };
        let sinks = [sink(out)?, sink(err)?];
        let mut tree = loom_term::run::spawn_piped(command)
            .map_err(|e| format!("cannot start {}: {e}", command.program.display()))?;
        let stdout = tree.child_mut().stdout.take();
        let stderr = tree.child_mut().stderr.take();
        let tree = Arc::new(Mutex::new(tree));
        let kill = Arc::new(AtomicBool::new(false));
        let exited = Arc::new(AtomicBool::new(false));

        let (done_tx, done_rx) = mpsc::channel();
        let mut readers = 0;
        for (src, sink) in [
            stdout.map(|s| Box::new(s) as Box<dyn Read + Send>),
            stderr.map(|s| Box::new(s) as Box<dyn Read + Send>),
        ]
        .into_iter()
        .zip(&sinks)
        {
            let Some(src) = src else { continue };
            let sink = sink.clone();
            let done = done_tx.clone();
            let spawned = std::thread::Builder::new()
                .name("run-pipe".into())
                .spawn(move || copy_stream(src, &sink, &done));
            match spawned {
                Ok(_) => readers += 1,
                Err(e) => log::error!("run: cannot start a pipe reader: {e}"),
            }
        }
        drop(done_tx);

        let watch = Watch {
            tree: tree.clone(),
            kill: kill.clone(),
            exited: exited.clone(),
            sinks: sinks.clone(),
            done: done_rx,
            readers,
        };
        let watcher = std::thread::Builder::new()
            .name("run-pipe-watch".into())
            .spawn(move || on_end(watch.run()));
        let watcher = match watcher {
            Ok(handle) => handle.thread().clone(),
            Err(e) => {
                lock(&tree).kill_tree();
                return Err(format!("cannot start the pipe watcher: {e}"));
            }
        };
        Ok(PipeProc {
            tree,
            kill,
            exited,
            sinks,
            watcher,
        })
    }

    /// Kill the process tree (on the watcher thread); the run then ends
    /// through `on_end` as usual.
    pub(super) fn kill(&self) {
        self.kill.store(true, Ordering::Release);
        self.watcher.unpark();
    }

    /// Whether the program has exited on its own (a stop or timeout that
    /// comes later does not change how the run ended).
    pub(super) fn exited(&self) -> bool {
        self.exited.load(Ordering::Acquire)
    }

    /// The bytes kept so far.
    pub(super) fn streams(&self) -> RunStreams {
        let [out, err] = &self.sinks;
        RunStreams {
            stdout_bytes: lock(out).written,
            stderr_bytes: lock(err).written,
        }
    }

    /// Server shutdown: kill the tree now (if it still runs) and keep
    /// nothing more. Returns the final sizes and whether output was
    /// dropped. Blocks while the tree is killed.
    pub(super) fn shut_down(self) -> (RunStreams, bool) {
        self.kill.store(true, Ordering::Release);
        {
            let mut tree = lock(&self.tree);
            if matches!(tree.try_wait(), Ok(None)) {
                tree.kill_tree();
            }
        }
        self.watcher.unpark();
        stop_sinks(&self.sinks)
    }
}

/// Copy one stream into its sink until it ends. After the run ended (or
/// past the cap) the rest is read and dropped, so a process still
/// writing to it is not stopped by a closed pipe.
fn copy_stream(mut src: Box<dyn Read + Send>, sink: &Mutex<Sink>, done: &mpsc::Sender<()>) {
    let mut buf = vec![0u8; READ_BUF];
    loop {
        match src.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => lock(sink).keep(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => {
                log::debug!("run: pipe read ended: {e}");
                break;
            }
        }
    }
    let _ = done.send(());
}

/// Stop keeping output; the final sizes and whether any was dropped.
fn stop_sinks(sinks: &[Shared<Sink>; 2]) -> (RunStreams, bool) {
    let mut sizes = [0u64; 2];
    let mut capped = false;
    for (size, sink) in sizes.iter_mut().zip(sinks) {
        let mut s = lock(sink);
        s.stopped = true;
        let _ = s.file.flush();
        *size = s.written;
        capped |= s.capped;
    }
    (
        RunStreams {
            stdout_bytes: sizes[0],
            stderr_bytes: sizes[1],
        },
        capped,
    )
}

/// The watcher thread's state.
struct Watch {
    tree: Shared<ChildTree>,
    kill: Arc<AtomicBool>,
    exited: Arc<AtomicBool>,
    sinks: [Shared<Sink>; 2],
    /// One message per reader that reached the end of its stream.
    done: mpsc::Receiver<()>,
    readers: usize,
}

impl Watch {
    fn run(self) -> PipeEnd {
        let exit_code = loop {
            {
                let mut tree = lock(&self.tree);
                match tree.try_wait() {
                    Ok(Some(status)) => {
                        if !self.kill.load(Ordering::Acquire) {
                            self.exited.store(true, Ordering::Release);
                        }
                        break exit_code(status);
                    }
                    Ok(None) if self.kill.load(Ordering::Acquire) => {
                        tree.kill_tree();
                        break tree.try_wait().ok().flatten().and_then(exit_code);
                    }
                    Ok(None) => {}
                    Err(e) => {
                        log::warn!("run: cannot wait for the program: {e}");
                        tree.kill_tree();
                        break None;
                    }
                }
            }
            std::thread::park_timeout(POLL);
        };
        let deadline = Instant::now() + DRAIN_WAIT;
        let mut open = self.readers;
        while open > 0 {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.done.recv_timeout(left) {
                Ok(()) => open -= 1,
                Err(_) => break,
            }
        }
        let (streams, capped) = stop_sinks(&self.sinks);
        PipeEnd {
            exit_code,
            streams,
            capped,
            open: open > 0,
        }
    }
}

fn exit_code(status: std::process::ExitStatus) -> Option<i32> {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return Some(128 + signal);
        }
    }
    status.code()
}

/// Up to `max` bytes of a stream file from `offset`; whether they reach
/// its current end.
fn read_stream(path: &Path, offset: u64, max: u32) -> io::Result<(u64, Vec<u8>, bool)> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let start = offset.min(len);
    let want = u64::from(max).min(len - start);
    file.seek(SeekFrom::Start(start))?;
    let mut data = Vec::with_capacity(want as usize);
    (&mut file).take(want).read_to_end(&mut data)?;
    let eof = start + data.len() as u64 >= len;
    Ok((start, data, eof))
}

/// A `RunInfo` as a client of `peer_version` decodes it: a client older
/// than 0.5.0 rejects the `streams` field.
pub(super) fn info_for(peer_version: u32, mut info: RunInfo) -> RunInfo {
    if peer_version < VERSION_0_5_0 {
        info.streams = None;
    }
    info
}

/// [`info_for`] over a run reply.
pub(super) fn reply_for(peer_version: u32, msg: ServerMessage) -> ServerMessage {
    if peer_version >= VERSION_0_5_0 {
        return msg;
    }
    match msg {
        ServerMessage::RunFinished {
            info,
            changed_files,
        } => ServerMessage::RunFinished {
            info: info_for(peer_version, info),
            changed_files,
        },
        ServerMessage::RunList { runs } => ServerMessage::RunList {
            runs: runs
                .into_iter()
                .map(|info| info_for(peer_version, info))
                .collect(),
        },
        other => other,
    }
}

impl Server {
    /// Start `command` of run `id` as a `--pipe` process.
    pub(super) fn start_pipe(&self, id: &str, command: &RunCommand) -> Result<PipeProc, String> {
        let dir = &self.runs.dir;
        let handle = self.runs.handle.clone();
        let run_id = id.to_string();
        PipeProc::start(
            command,
            &stream_path(dir, id, RunStream::Stdout),
            &stream_path(dir, id, RunStream::Stderr),
            move |end| match handle.upgrade() {
                Some(state) => state.blocking_lock().pipe_finished(&run_id, end),
                None => log::warn!("run {run_id}: ended after the server went away"),
            },
        )
    }

    /// The watcher's report (under the server lock): the exit code and
    /// sizes go into the run, which then finishes.
    pub(super) fn pipe_finished(&mut self, id: &str, end: PipeEnd) {
        let Some(run) = self.runs.active.get_mut(id) else {
            return;
        };
        if run.finishing {
            return;
        }
        run.pipe = None;
        run.info.exit_code = end.exit_code;
        run.info.streams = Some(end.streams);
        if run.info.reason.is_none() {
            run.info.reason = Some(RunEnd::Exited);
        }
        if end.capped {
            run.info.truncated = true;
        }
        if end.open && run.info.message.is_empty() {
            run.info.message = OPEN_MESSAGE.to_string();
        }
        self.begin_finishing(id);
    }

    /// Whether `id` is a `--pipe` run (active or recorded).
    pub(super) fn is_pipe_run(&self, id: &str) -> bool {
        match self.runs.active.get(id) {
            Some(run) => run.info.streams.is_some(),
            None => run_log::read_record(&run_log::record_path(&self.runs.dir, id))
                .is_some_and(|(info, _)| info.streams.is_some()),
        }
    }

    /// `RunPipeRead`.
    pub(super) fn run_pipe_read(
        &self,
        id: &str,
        stream: RunStream,
        offset: u64,
        max_bytes: u32,
    ) -> Result<ServerMessage, String> {
        validate_run_id(id)?;
        let active = self.runs.active.contains_key(id);
        if !active && !run_log::record_path(&self.runs.dir, id).exists() {
            return Err(format!("no run {id}"));
        }
        if !self.is_pipe_run(id) {
            return Err(format!("run {id} did not run with --pipe"));
        }
        let max = match max_bytes {
            0 => RUN_LOG_CHUNK_MAX,
            n => n.min(RUN_LOG_CHUNK_MAX),
        };
        let path = stream_path(&self.runs.dir, id, stream);
        let (offset, data, eof) = match read_stream(&path, offset, max) {
            Ok(read) => read,
            // Not created: the run never started its program.
            Err(e) if e.kind() == io::ErrorKind::NotFound && !active => (0, Vec::new(), true),
            Err(e) => return Err(format!("cannot read the output of {id}: {e}")),
        };
        Ok(ServerMessage::RunPipeChunk {
            id: id.to_string(),
            stream,
            offset,
            data,
            eof,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell(script: &str) -> Vec<String> {
        #[cfg(windows)]
        let argv = ["cmd", "/d", "/c", script];
        #[cfg(not(windows))]
        let argv = ["/bin/sh", "-c", script];
        argv.iter().map(|s| s.to_string()).collect()
    }

    fn start(dir: &Path, argv: Vec<String>) -> (PipeProc, mpsc::Receiver<PipeEnd>) {
        let command = loom_term::run::prepare_run_command(&argv, dir, &[]).unwrap();
        let (tx, rx) = mpsc::channel();
        let proc = PipeProc::start(
            &command,
            &dir.join("r.out"),
            &dir.join("r.err"),
            move |end| {
                let _ = tx.send(end);
            },
        )
        .unwrap();
        (proc, rx)
    }

    #[test]
    fn a_background_process_holding_the_pipe_ends_the_wait_after_3_s() {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(windows)]
        let script = "start /b ping -n 8 127.0.0.1 & echo done";
        #[cfg(not(windows))]
        let script = "sleep 8 & echo done";
        let started = Instant::now();
        let (_proc, rx) = start(dir.path(), shell(script));
        let end = rx.recv_timeout(Duration::from_secs(7)).expect("ended");
        let took = started.elapsed();
        assert!(took >= DRAIN_WAIT, "{took:?}");
        assert!(took < Duration::from_secs(7), "{took:?}");
        assert_eq!(end.exit_code, Some(0));
        assert!(end.open);
        let out = std::fs::read(dir.path().join("r.out")).unwrap();
        assert!(out.starts_with(b"done"), "{out:?}");
    }

    #[test]
    fn kill_ends_the_whole_tree() {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(windows)]
        let script = "echo first& ping -n 30 127.0.0.1 >nul";
        #[cfg(not(windows))]
        let script = "echo first; sleep 30";
        let (proc, rx) = start(dir.path(), shell(script));
        let deadline = Instant::now() + Duration::from_secs(10);
        while proc.streams().stdout_bytes == 0 {
            assert!(Instant::now() < deadline, "no output");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!proc.exited());
        let started = Instant::now();
        proc.kill();
        let end = rx.recv_timeout(Duration::from_secs(10)).expect("ended");
        // Killed at once; the streams close with the tree, no 3 s wait.
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(!end.open);
        assert!(!proc.exited());
        assert_ne!(end.exit_code, Some(0));
    }

    #[test]
    fn output_past_the_cap_is_read_and_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let file = run_log::open_private(&dir.path().join("x"), true).unwrap();
        let mut sink = Sink {
            file,
            written: RUN_LOG_MAX_BYTES - 3,
            capped: false,
            stopped: false,
        };
        sink.keep(b"abcdef");
        assert_eq!(sink.written, RUN_LOG_MAX_BYTES);
        assert!(sink.capped);
        sink.keep(b"more");
        assert_eq!(sink.written, RUN_LOG_MAX_BYTES);
        assert_eq!(std::fs::read(dir.path().join("x")).unwrap(), b"abc");
    }

    #[test]
    fn stream_reads_clamp_to_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s");
        std::fs::write(&path, [0u8, 0xff, 0x80, b'x']).unwrap();
        assert_eq!(
            read_stream(&path, 1, 2).unwrap(),
            (1, vec![0xff, 0x80], false)
        );
        assert_eq!(
            read_stream(&path, 2, 100).unwrap(),
            (2, vec![0x80, b'x'], true)
        );
        assert_eq!(read_stream(&path, 99, 100).unwrap(), (4, vec![], true));
    }
}
