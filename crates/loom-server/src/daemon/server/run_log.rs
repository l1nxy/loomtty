//! `loomtty run` storage: the per-run log writer thread, log reads for
//! `RunLogRead`, and the run records.
//!
//! Every run has `<runs_dir>/<id>.txt` (its output, UTF-8) and
//! `<runs_dir>/<id>.json` (its `RunInfo` and changed files, written when
//! the run is registered and again when it ends). The directory is 0700
//! and the files 0600 on Unix.

use std::fs;
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::thread::JoinHandle;

use loom_protocol::message::RunInfo;
use loom_session::run::validate_run_id;

/// Pending text batches between the tick and a log writer. Text that does
/// not fit waits in the writer's backlog on the tick side.
const LOG_CHANNEL_DEPTH: usize = 64;
/// Most batches written between two flushes.
const LOG_BATCH_MAX: usize = 256;
/// Block size of the backwards scan of a tail read.
const TAIL_SCAN_BLOCK: u64 = 64 * 1024;
/// Format version of a run record.
const RECORD_VERSION: u64 = 1;

pub(super) fn log_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.txt"))
}

pub(super) fn record_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.json"))
}

// ── Log writer ──────────────────────────────────────────────────────

/// Bytes and lines written to a log so far (updated after each flush).
#[derive(Default)]
pub(super) struct LogCounts {
    bytes: AtomicU64,
    newlines: AtomicU64,
    /// The last byte written is not a newline (an unfinished last line).
    open_line: AtomicBool,
}

impl LogCounts {
    pub(super) fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::Acquire)
    }

    /// Lines in the log: newlines, plus an unfinished last line.
    pub(super) fn lines(&self) -> u64 {
        self.newlines.load(Ordering::Acquire) + u64::from(self.open_line.load(Ordering::Acquire))
    }

    fn add(&self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.bytes.fetch_add(text.len() as u64, Ordering::AcqRel);
        let newlines = memchr_count(text.as_bytes());
        self.newlines.fetch_add(newlines, Ordering::AcqRel);
        self.open_line
            .store(!text.ends_with('\n'), Ordering::Release);
    }
}

fn memchr_count(bytes: &[u8]) -> u64 {
    bytes.iter().filter(|&&b| b == b'\n').count() as u64
}

/// One run's log: a writer thread fed through a bounded channel. Every
/// producer (the tick's harvested text, the tree preparation's `[loomtty]`
/// lines, warnings at the end) goes through it, so only that thread
/// touches the file.
pub(super) struct LogWriter {
    tx: Option<SyncSender<String>>,
    /// Text the full channel did not take yet (tick side; never blocks).
    backlog: String,
    join: Option<JoinHandle<()>>,
    counts: Arc<LogCounts>,
}

impl LogWriter {
    /// Create (or truncate) the log file and start its writer thread.
    pub(super) fn create(path: &Path) -> io::Result<Self> {
        let file = open_private(path, true)?;
        let (tx, rx) = mpsc::sync_channel::<String>(LOG_CHANNEL_DEPTH);
        let counts = Arc::new(LogCounts::default());
        let thread_counts = counts.clone();
        let shown = path.display().to_string();
        let join = std::thread::Builder::new()
            .name("run-log".into())
            .spawn(move || write_loop(file, rx, &thread_counts, &shown))?;
        Ok(LogWriter {
            tx: Some(tx),
            backlog: String::new(),
            join: Some(join),
            counts,
        })
    }

    pub(super) fn counts(&self) -> Arc<LogCounts> {
        self.counts.clone()
    }

    /// Another producer for the same log (blocking sends; never use it on
    /// the tick). The writer finishes only after every clone is dropped.
    pub(super) fn sender(&self) -> Option<SyncSender<String>> {
        self.tx.clone()
    }

    /// Queue text without blocking; whatever the channel cannot take now
    /// waits in the backlog and goes with the next push.
    pub(super) fn push(&mut self, text: String) {
        if text.is_empty() && self.backlog.is_empty() {
            return;
        }
        let Some(tx) = &self.tx else {
            return;
        };
        let pending = if self.backlog.is_empty() {
            text
        } else {
            let mut pending = std::mem::take(&mut self.backlog);
            pending.push_str(&text);
            pending
        };
        match tx.try_send(pending) {
            Ok(()) => {}
            Err(TrySendError::Full(rest)) => self.backlog = rest,
            Err(TrySendError::Disconnected(_)) => {}
        }
    }

    /// Queue text, blocking while the channel is full (finishing threads).
    pub(super) fn push_blocking(&mut self, text: String) {
        self.flush_backlog_blocking();
        if let Some(tx) = &self.tx
            && !text.is_empty()
        {
            let _ = tx.send(text);
        }
    }

    fn flush_backlog_blocking(&mut self) {
        if let Some(tx) = &self.tx
            && !self.backlog.is_empty()
        {
            let _ = tx.send(std::mem::take(&mut self.backlog));
        }
    }

    /// Hand over the backlog, close the channel, wait until the writer has
    /// written and closed the file. Returns the final `(bytes, lines)`.
    pub(super) fn close(mut self) -> (u64, u64) {
        self.flush_backlog_blocking();
        drop(self.tx.take());
        if let Some(join) = self.join.take()
            && join.join().is_err()
        {
            log::error!("run log writer panicked");
        }
        (self.counts.bytes(), self.counts.lines())
    }
}

fn write_loop(file: fs::File, rx: Receiver<String>, counts: &LogCounts, shown: &str) {
    let mut out = BufWriter::with_capacity(64 * 1024, file);
    let mut failed = false;
    let mut batch: Vec<String> = Vec::new();
    while let Ok(first) = rx.recv() {
        batch.push(first);
        while batch.len() < LOG_BATCH_MAX {
            match rx.try_recv() {
                Ok(more) => batch.push(more),
                Err(_) => break,
            }
        }
        if failed {
            batch.clear();
            continue;
        }
        let mut written: Vec<String> = Vec::with_capacity(batch.len());
        for text in batch.drain(..) {
            if let Err(e) = out.write_all(text.as_bytes()) {
                log::error!("run log {shown}: write failed, output dropped from here: {e}");
                failed = true;
                break;
            }
            written.push(text);
        }
        // Flushed per batch, so a reader sees output promptly.
        if !failed && let Err(e) = out.flush() {
            log::error!("run log {shown}: flush failed, output dropped from here: {e}");
            failed = true;
        }
        if !failed {
            for text in &written {
                counts.add(text);
            }
        }
    }
    let _ = out.flush();
}

// ── Log reads ───────────────────────────────────────────────────────

/// A piece of a log for `RunLogChunk`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LogChunk {
    pub(super) offset: u64,
    pub(super) next_offset: u64,
    pub(super) data: String,
    pub(super) eof: bool,
}

/// Up to `max` bytes from `offset`, on character boundaries: an offset in
/// the middle of a character moves to the next one, and a character that
/// would be cut at the end is left for the next read (at least one whole
/// character is returned when there is one).
pub(super) fn read_bytes(path: &Path, offset: u64, max: u32) -> io::Result<LogChunk> {
    let mut file = fs::File::open(path)?;
    let len = file.metadata()?.len();
    if offset >= len {
        let at = offset.min(len);
        return Ok(LogChunk {
            offset: at,
            next_offset: at,
            data: String::new(),
            eof: true,
        });
    }
    let want = u64::from(max.max(4)).min(len - offset);
    file.seek(SeekFrom::Start(offset))?;
    let mut buf = Vec::with_capacity(want as usize);
    (&mut file).take(want).read_to_end(&mut buf)?;
    // Skip the tail of a character the offset points into.
    let skip = buf
        .iter()
        .take(3)
        .take_while(|&&b| b & 0xC0 == 0x80)
        .count();
    let body = &buf[skip..];
    let limit = (max as usize).min(body.len());
    let (text, used) = utf8_prefix(body, limit);
    let start = offset + skip as u64;
    let next_offset = start + used as u64;
    Ok(LogChunk {
        offset: start,
        next_offset,
        data: text,
        eof: next_offset >= len,
    })
}

/// The longest valid UTF-8 prefix of `bytes` not longer than `limit`, or
/// one whole character when that prefix is empty. Invalid bytes (never
/// written by the server) come out as U+FFFD. Returns the text and the
/// bytes it covers.
fn utf8_prefix(bytes: &[u8], limit: usize) -> (String, usize) {
    let window = &bytes[..limit.min(bytes.len())];
    let valid = match std::str::from_utf8(window) {
        Ok(s) => s.len(),
        Err(e) => e.valid_up_to(),
    };
    if valid > 0 {
        let text = std::str::from_utf8(&window[..valid]).unwrap_or_default();
        return (text.to_string(), valid);
    }
    if bytes.is_empty() {
        return (String::new(), 0);
    }
    // Nothing fits within `limit`: return the first character whole.
    match std::str::from_utf8(&bytes[..bytes.len().min(4)]) {
        Ok(s) => {
            let c = s.chars().next().map_or(0, char::len_utf8);
            (s[..c].to_string(), c)
        }
        Err(e) if e.valid_up_to() > 0 => {
            let s = std::str::from_utf8(&bytes[..e.valid_up_to()]).unwrap_or_default();
            let c = s.chars().next().map_or(0, char::len_utf8);
            (s[..c].to_string(), c)
        }
        Err(e) => ("\u{FFFD}".to_string(), e.error_len().unwrap_or(1)),
    }
}

/// The last `lines` lines of the log, at most `max` bytes (cut at the
/// front, on a character boundary). `offset` is where the text starts,
/// `next_offset` the end of the file.
pub(super) fn read_tail(path: &Path, lines: u32, max: u32) -> io::Result<LogChunk> {
    let mut file = fs::File::open(path)?;
    let len = file.metadata()?.len();
    let max = u64::from(max);
    let start = tail_start(&mut file, len, lines, max)?;
    let mut start = start.max(len.saturating_sub(max));
    file.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::with_capacity((len - start) as usize);
    (&mut file).take(len - start).read_to_end(&mut buf)?;
    let skip = buf
        .iter()
        .take(3)
        .take_while(|&&b| b & 0xC0 == 0x80)
        .count();
    start += skip as u64;
    let body = &buf[skip..];
    let (text, used) = utf8_prefix(body, body.len());
    Ok(LogChunk {
        offset: start,
        next_offset: start + used as u64,
        data: text,
        eof: true,
    })
}

/// Offset where the last `lines` lines start. A final newline ends the
/// last line rather than starting an empty one. Scanning stops once more
/// than `max` bytes were covered (the caller cuts there anyway).
fn tail_start(file: &mut fs::File, len: u64, lines: u32, max: u64) -> io::Result<u64> {
    if len == 0 || lines == 0 {
        return Ok(len);
    }
    let mut end = len;
    // Ignore a trailing newline.
    file.seek(SeekFrom::Start(len - 1))?;
    let mut last = [0u8; 1];
    file.read_exact(&mut last)?;
    if last[0] == b'\n' {
        end -= 1;
    }
    let mut seen = 0u32;
    let mut pos = end;
    let mut block = vec![0u8; TAIL_SCAN_BLOCK as usize];
    while pos > 0 {
        if len - pos > max {
            return Ok(len.saturating_sub(max));
        }
        let size = TAIL_SCAN_BLOCK.min(pos);
        let from = pos - size;
        file.seek(SeekFrom::Start(from))?;
        let chunk = &mut block[..size as usize];
        file.read_exact(chunk)?;
        for (i, &b) in chunk.iter().enumerate().rev() {
            if b == b'\n' {
                seen += 1;
                if seen == lines {
                    return Ok(from + i as u64 + 1);
                }
            }
        }
        pos = from;
    }
    Ok(0)
}

/// Byte index in `text` where its last `lines` lines start (a final
/// newline ends the last line).
pub(super) fn last_lines_start(text: &str, lines: u32) -> usize {
    if lines == 0 {
        return text.len();
    }
    let bytes = text.as_bytes();
    let end = if text.ends_with('\n') {
        bytes.len() - 1
    } else {
        bytes.len()
    };
    let mut seen = 0u32;
    for i in (0..end).rev() {
        if bytes[i] == b'\n' {
            seen += 1;
            if seen == lines {
                return i + 1;
            }
        }
    }
    0
}

/// Count the bytes and lines of an existing log (for records repaired at
/// startup).
pub(super) fn count_log(path: &Path) -> (u64, u64) {
    let Ok(file) = fs::File::open(path) else {
        return (0, 0);
    };
    let mut reader = io::BufReader::new(file);
    let mut buf = vec![0u8; 64 * 1024];
    let (mut bytes, mut newlines, mut last) = (0u64, 0u64, b'\n');
    loop {
        match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                bytes += n as u64;
                newlines += memchr_count(&buf[..n]);
                last = buf[n - 1];
            }
        }
    }
    (bytes, newlines + u64::from(bytes > 0 && last != b'\n'))
}

// ── Records ─────────────────────────────────────────────────────────

/// Write `<id>.json` atomically.
pub(super) fn write_record(dir: &Path, info: &RunInfo, changed_files: &[String]) -> io::Result<()> {
    let value = serde_json::json!({
        "version": RECORD_VERSION,
        "info": info,
        "changed_files": changed_files,
    });
    let text = serde_json::to_string_pretty(&value).map_err(io::Error::other)?;
    let path = record_path(dir, &info.id);
    let tmp = dir.join(format!(".{}.json.tmp", info.id));
    {
        let mut file = open_private(&tmp, true)?;
        file.write_all(text.as_bytes())?;
        file.write_all(b"\n")?;
    }
    fs::rename(&tmp, &path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

/// Read a record; `None` (logged) when it is missing or does not parse.
pub(super) fn read_record(path: &Path) -> Option<(RunInfo, Vec<String>)> {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => {
            if e.kind() != io::ErrorKind::NotFound {
                log::warn!("run: cannot read {}: {e}", path.display());
            }
            return None;
        }
    };
    let parsed = serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|mut v| {
            let info: RunInfo = serde_json::from_value(v.get_mut("info")?.take()).ok()?;
            let changed: Vec<String> = v
                .get_mut("changed_files")
                .map(|c| serde_json::from_value(c.take()).unwrap_or_default())
                .unwrap_or_default();
            Some((info, changed))
        });
    if parsed.is_none() {
        log::warn!("run: ignoring unparsable record {}", path.display());
    }
    parsed
}

/// Ids of the records in `dir`.
pub(super) fn list_record_ids(dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let id = name.strip_suffix(".json")?;
            validate_run_id(id).ok()?;
            Some(id.to_string())
        })
        .collect()
}

// ── File helpers ────────────────────────────────────────────────────

/// Create a directory (and parents) private to the user (0700 on Unix).
pub(super) fn create_dir_private(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

/// Open a file for writing, readable only by the user (0600 on Unix).
/// `truncate` empties an existing file.
pub(super) fn open_private(path: &Path, truncate: bool) -> io::Result<fs::File> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(truncate);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}
