//! Peer mailboxes (`loomtty peer`): `PeerSend` / `PeerRecv` / `PeerList` /
//! `PeerLog` from control clients.
//!
//! Every mailbox is a directory `<mail_dir>/<name>/` with `new/` (queued
//! messages), `seen/` (delivered messages) and a `last_active` file. One
//! file per message, named `<arrival ms, 13 digits>-<id>.md`, so sorting
//! by file name is arrival order. A message file is `key: value` header
//! lines (`id`, `thread`, `from`, `to`, `subject`, `reply_to`, `sent`,
//! `delivered`, times as integer milliseconds), a `---` line, then the
//! body.
//!
//! The disk is the source of truth: directories are read on every
//! request, so files removed or moved by hand are simply not there next
//! time, and files that do not parse are skipped (and logged). The only
//! in-memory state is the wait table (one `recv --wait` per name) and a
//! per-mailbox floor that keeps arrival times strictly increasing.
//!
//! Delivery is at most once (design section 9.1): a message moves to
//! `seen/` once its frame has been queued on the receiving connection.
//! All of this runs synchronously under the server lock; mailboxes are
//! small, so that is accepted (design section 9.2).

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use loom_protocol::message::*;
use loom_session::names::validate_peer_name;
use loom_session::peer::{
    MAX_PEER_BODY_BYTES, PEER_ID_LEN, PEER_ID_PART_LEN, message_thread, new_message_id,
    parse_peer_address, sanitize_subject, validate_subject,
};
use tokio::sync::Mutex;

use super::{Server, ServerResponse};

/// Most messages handed out by one `recv`.
const MAX_BATCH_MESSAGES: usize = 100;
/// Serialized size budget of one `PeerMessages` (or `PeerLogReply`)
/// frame, below the 1 MiB control-frame limit.
const MAX_BATCH_BYTES: usize = 900 * 1024;
/// Allowance for the reply envelope around the per-item sizes (variant
/// name, array headers, `remaining`, `reason`).
const ENVELOPE_BYTES: usize = 256;
/// Message files larger than this are not delivered (a server-written
/// file is at most the body limit plus a short header).
const MAX_MESSAGE_FILE_BYTES: u64 = 4 * 1024 * 1024;
/// How much of a file `peer log` reads to find the header.
const HEADER_READ_BYTES: u64 = 16 * 1024;
/// Length of the arrival-time prefix of a message file name.
const ARRIVAL_DIGITS: usize = 13;
/// Longest `from` (`host:name`) worth parsing; anything longer is
/// rejected without being echoed back in full.
const MAX_ADDRESS_LEN: usize = 64 + 1 + 64;

const NEW_DIR: &str = "new";
const SEEN_DIR: &str = "seen";
const LAST_ACTIVE_FILE: &str = "last_active";
const SEPARATOR: &str = "---";

/// Peer mailbox state held by [`Server`].
pub(crate) struct PeerState {
    /// This server's `[peer] host` (may be empty).
    pub(crate) host: String,
    /// Root of all mailboxes (`transport::mail_dir()`).
    pub(crate) mail_root: PathBuf,
    /// `recv --wait` registrations: mailbox name -> waiting client.
    waits: HashMap<String, PeerWaiter>,
    next_token: u64,
    /// Highest arrival time handed out by this process, across all
    /// mailboxes, so arrivals are strictly increasing per mailbox and the
    /// merged `peer log` has a total order. Only a floor: the newest file
    /// in `new/` is checked as well.
    last_arrival: u64,
    /// Latest delivery time stamped per mailbox by this process. Activity
    /// is moved past it, so activity in the same millisecond as a
    /// delivery (but after it) still marks the delivery read.
    last_delivered: HashMap<String, u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PeerWaiter {
    client_id: u64,
    /// Identifies this registration, so a timeout armed for it cannot
    /// remove a later one for the same name.
    token: u64,
}

impl PeerState {
    pub(crate) fn new(mail_root: PathBuf) -> Self {
        PeerState {
            host: String::new(),
            mail_root,
            waits: HashMap::new(),
            next_token: 1,
            last_arrival: 0,
            last_delivered: HashMap::new(),
        }
    }

    fn mailbox(&self, name: &str) -> PathBuf {
        self.mail_root.join(name)
    }
}

/// Parsed message header.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Header {
    id: String,
    thread: String,
    from: String,
    to: String,
    subject: String,
    reply_to: Option<String>,
    sent_ms: u64,
    delivered_ms: Option<u64>,
}

/// A message file found in `new/` or `seen/`.
#[derive(Debug, Clone)]
struct MailFile {
    arrival_ms: u64,
    file_name: String,
    path: PathBuf,
}

/// Why a batch could not be handed to a connection.
enum DeliverError {
    /// The client is gone or its channel refused the frame.
    Unreachable,
    /// Writing `seen/` (or framing) failed.
    Io(String),
}

/// Arm the server-side timeout of a `recv --wait`.
///
/// `handle_message` runs synchronously under the server lock and has no
/// handle to the shared state, so it only returns a
/// `ServerResponse::StartPeerWaitTimer`; the connection reader loop,
/// which owns the `Arc`, calls this. The task sleeps until the deadline,
/// takes the lock and expires the registration only if `token` is still
/// the current one for `name` (see [`Server::expire_peer_wait`]), so a
/// wait that was answered, replaced or dropped in the meantime turns the
/// timer into a no-op. Removal and the `Timeout` reply happen under the
/// same lock as deliveries, so a waiter never gets both. The task holds
/// only a weak reference and does not keep a shut-down server alive.
pub(crate) fn spawn_peer_wait_timer(
    state: &Arc<Mutex<Server>>,
    name: String,
    token: u64,
    deadline: tokio::time::Instant,
) {
    let state: Weak<Mutex<Server>> = Arc::downgrade(state);
    tokio::spawn(async move {
        tokio::time::sleep_until(deadline).await;
        if let Some(state) = state.upgrade() {
            state.lock().await.expire_peer_wait(&name, token);
        }
    });
}

impl Server {
    pub(super) fn handle_peer(
        &mut self,
        msg: ClientMessage,
        client_id: u64,
        responses: &mut Vec<ServerResponse>,
    ) {
        let result = match msg {
            ClientMessage::PeerSend {
                to,
                from,
                subject,
                body,
                reply_to,
            } => self
                .peer_send(&to, &from, &subject, &body, reply_to.as_deref())
                .map(|reply| responses.push(ServerResponse::SendToClient(client_id, reply))),
            ClientMessage::PeerRecv {
                name,
                wait,
                timeout_ms,
            } => self.peer_recv(&name, wait, timeout_ms, client_id, responses),
            ClientMessage::PeerList => {
                let reply = self.peer_list();
                responses.push(ServerResponse::SendToClient(client_id, reply));
                Ok(())
            }
            ClientMessage::PeerLog { name, limit } => self
                .peer_log(name.as_deref(), limit)
                .map(|reply| responses.push(ServerResponse::SendToClient(client_id, reply))),
            _ => Ok(()),
        };
        if let Err(message) = result {
            responses.push(ServerResponse::SendToClient(
                client_id,
                ServerMessage::Error {
                    message: format!("peer: {message}"),
                },
            ));
        }
    }

    /// Drop every `recv --wait` registration held by `client_id`. A newer
    /// waiter that replaced it under the same name is a different client
    /// and stays registered.
    pub(super) fn release_peer_waits(&mut self, client_id: u64) {
        self.peer.waits.retain(|_, w| w.client_id != client_id);
    }

    /// Timer callback: if the registration `token` is still the current
    /// waiter for `name`, remove it and answer `Timeout`. Returns whether
    /// it expired anything.
    pub(crate) fn expire_peer_wait(&mut self, name: &str, token: u64) -> bool {
        match self.peer.waits.get(name) {
            Some(w) if w.token == token => {
                let client_id = w.client_id;
                self.peer.waits.remove(name);
                self.send_to_client(client_id, &no_messages(PeerRecvReason::Timeout));
                true
            }
            _ => false,
        }
    }

    // ── Requests ────────────────────────────────────────────────────

    fn peer_send(
        &mut self,
        to: &str,
        from: &str,
        subject: &str,
        body: &str,
        reply_to: Option<&str>,
    ) -> Result<ServerMessage, String> {
        validate_peer_name(to).map_err(|e| format!("invalid recipient {}: {e}", show(to)))?;
        if from.len() > MAX_ADDRESS_LEN {
            return Err(format!("invalid sender {}: too long", show(from)));
        }
        let sender =
            parse_peer_address(from).map_err(|e| format!("invalid sender {}: {e}", show(from)))?;
        validate_subject(subject)?;
        if body.len() > MAX_PEER_BODY_BYTES {
            return Err(format!(
                "message body too large ({} bytes, max {MAX_PEER_BODY_BYTES}); \
                 send a file path or git ref instead",
                body.len()
            ));
        }
        let thread = match reply_to {
            Some(r) => Some(
                id_thread(r)
                    .ok_or_else(|| format!("invalid reply_to {}: not a message id", show(r)))?
                    .to_string(),
            ),
            None => None,
        };

        // A local identity sending is "active" (it read what it got and
        // moved on); a remote sender with the same name is someone else.
        let local_sender = match sender.host {
            None => true,
            Some(host) => !self.peer.host.is_empty() && host == self.peer.host,
        };
        if local_sender {
            self.touch_mailbox(sender.name);
        }

        let id = new_message_id(thread.as_deref());
        let thread = id.get(..PEER_ID_PART_LEN).unwrap_or_default().to_string();
        let header = Header {
            id: id.clone(),
            thread: thread.clone(),
            from: from.to_string(),
            to: to.to_string(),
            subject: subject.to_string(),
            reply_to: reply_to.map(str::to_string),
            sent_ms: now_ms(),
            delivered_ms: None,
        };
        self.store_message(to, &header, body)
            .map_err(|e| format!("cannot store message for {to:?}: {e}"))?;

        let mut delivered = false;
        if let Some(waiter) = self.peer.waits.get(to).copied() {
            match self.deliver_batch(to, waiter.client_id, PeerRecvReason::Messages) {
                Ok(Some(ids)) => {
                    // The waiter got its answer; its `recv` is over.
                    self.peer.waits.remove(to);
                    delivered = ids.contains(&id);
                }
                Ok(None) => {}
                Err(DeliverError::Unreachable) => {
                    log::info!(
                        "peer: waiter for {to:?} (client {}) is gone; message queued",
                        waiter.client_id
                    );
                    self.peer.waits.remove(to);
                }
                Err(DeliverError::Io(e)) => {
                    log::warn!("peer: delivery to waiter for {to:?} failed: {e}");
                }
            }
        }

        let status = if delivered {
            PeerDelivery::Delivered
        } else {
            PeerDelivery::Queued {
                unread: count_u32(list_queued(&self.peer.mailbox(to)).len()),
                last_seen_ms: self.last_active(to),
            }
        };
        Ok(ServerMessage::PeerSendResult { id, thread, status })
    }

    fn peer_recv(
        &mut self,
        name: &str,
        wait: bool,
        timeout_ms: Option<u64>,
        client_id: u64,
        responses: &mut Vec<ServerResponse>,
    ) -> Result<(), String> {
        validate_peer_name(name).map_err(|e| format!("invalid name {}: {e}", show(name)))?;
        // Activity is recorded when the request arrives, never when a
        // parked recv is later fed (that would mark what an orphaned
        // waiter swallowed as read).
        self.touch_mailbox(name);

        match self.deliver_batch(name, client_id, PeerRecvReason::Messages) {
            Ok(Some(_)) => return Ok(()),
            Ok(None) => {}
            // The requester is gone; its messages stay queued.
            Err(DeliverError::Unreachable) => return Ok(()),
            Err(DeliverError::Io(e)) => return Err(format!("cannot deliver from {name:?}: {e}")),
        }

        if !wait {
            responses.push(ServerResponse::SendToClient(
                client_id,
                no_messages(PeerRecvReason::Empty),
            ));
            return Ok(());
        }

        let token = self.peer.next_token;
        self.peer.next_token += 1;
        let waiter = PeerWaiter { client_id, token };
        if let Some(old) = self.peer.waits.insert(name.to_string(), waiter) {
            responses.push(ServerResponse::SendToClient(
                old.client_id,
                no_messages(PeerRecvReason::Preempted),
            ));
        }
        if let Some(ms) = timeout_ms
            && let Some(deadline) =
                tokio::time::Instant::now().checked_add(Duration::from_millis(ms))
        {
            responses.push(ServerResponse::StartPeerWaitTimer {
                name: name.to_string(),
                token,
                deadline,
            });
        }
        Ok(())
    }

    fn peer_list(&self) -> ServerMessage {
        let mut names: BTreeSet<String> =
            list_mailboxes(&self.peer.mail_root).into_iter().collect();
        names.extend(self.peer.waits.keys().cloned());
        let peers = names
            .into_iter()
            .map(|name| PeerInfo {
                waiting: self.peer.waits.contains_key(&name),
                unread: count_u32(list_queued(&self.peer.mailbox(&name)).len()),
                last_seen_ms: self.last_active(&name),
                name,
            })
            .collect();
        ServerMessage::PeerListReply {
            host: self.peer.host.clone(),
            peers,
        }
    }

    fn peer_log(&self, name: Option<&str>, limit: u32) -> Result<ServerMessage, String> {
        let names = match name {
            Some(n) => {
                validate_peer_name(n).map_err(|e| format!("invalid name {}: {e}", show(n)))?;
                vec![n.to_string()]
            }
            None => list_mailboxes(&self.peer.mail_root),
        };

        // File names alone give the arrival order, so only the newest
        // files' headers are read: `seen/` is never cleaned up and may
        // hold thousands of files.
        let mut files: Vec<(MailFile, bool, Option<u64>)> = Vec::new();
        for name in &names {
            let dir = self.peer.mailbox(name);
            let last_active = self.last_active(name);
            files.extend(
                list_queued(&dir)
                    .into_iter()
                    .map(|f| (f, true, last_active)),
            );
            files.extend(
                list_mail(&dir.join(SEEN_DIR))
                    .into_iter()
                    .map(|f| (f, false, last_active)),
            );
        }
        files.sort_by(|a, b| {
            (a.0.arrival_ms, &a.0.file_name).cmp(&(b.0.arrival_ms, &b.0.file_name))
        });

        // The most recent `limit` entries that fit in one frame, oldest
        // first.
        let mut entries = Vec::new();
        let mut size = ENVELOPE_BYTES;
        for (file, queued, last_active) in files.into_iter().rev() {
            if entries.len() >= limit as usize {
                break;
            }
            let header = match read_header(&file.path) {
                Ok(h) => h,
                Err(e) => {
                    log::warn!("peer: skipping {}: {e}", file.path.display());
                    continue;
                }
            };
            let state = if queued {
                PeerMsgState::Queued
            } else if header
                .delivered_ms
                .is_some_and(|d| last_active.is_some_and(|la| d < la))
            {
                PeerMsgState::Read
            } else {
                PeerMsgState::Delivered
            };
            let entry = PeerLogEntry {
                id: header.id,
                thread: header.thread,
                from: header.from,
                to: header.to,
                subject: header.subject,
                sent_ms: header.sent_ms,
                delivered_ms: if queued { None } else { header.delivered_ms },
                state,
                path: path_string(&file.path),
            };
            let len = log_entry_len(&entry);
            if size + len > MAX_BATCH_BYTES {
                break;
            }
            size += len;
            entries.push(entry);
        }
        entries.reverse();
        Ok(ServerMessage::PeerLogReply { entries })
    }

    // ── Storage ─────────────────────────────────────────────────────

    /// `last_active` of a mailbox, if it was ever active.
    fn last_active(&self, name: &str) -> Option<u64> {
        let path = self.peer.mailbox(name).join(LAST_ACTIVE_FILE);
        let text = fs::read_to_string(&path).ok()?;
        match text.trim().parse() {
            Ok(ms) => Some(ms),
            Err(_) => {
                log::warn!("peer: ignoring unparsable {}", path.display());
                None
            }
        }
    }

    /// Advance a mailbox's `last_active` to now, strictly past its
    /// previous value and past any delivery this process stamped (a
    /// message counts as read only after activity strictly later than
    /// its delivery).
    fn touch_mailbox(&mut self, name: &str) {
        let floor = self
            .last_active(name)
            .max(self.peer.last_delivered.get(name).copied());
        let now = now_ms();
        let next = match floor {
            Some(f) => now.max(f.saturating_add(1)),
            None => now,
        };
        let dir = self.peer.mailbox(name);
        let result = create_dir_private(&dir).and_then(|()| {
            write_atomic(
                &dir.join(LAST_ACTIVE_FILE),
                &dir.join(format!(".{LAST_ACTIVE_FILE}.tmp")),
                next.to_string().as_bytes(),
            )
        });
        if let Err(e) = result {
            log::warn!("peer: cannot update last_active of {name:?}: {e}");
        }
    }

    /// Write a new message into `<name>/new/`, atomically and without
    /// replacing any existing file. Arrival times are strictly
    /// increasing, so file-name order is arrival order even for many
    /// sends within one millisecond.
    fn store_message(&mut self, name: &str, header: &Header, body: &str) -> io::Result<()> {
        let new_dir = self.peer.mailbox(name).join(NEW_DIR);
        create_dir_private(&new_dir)?;
        let queued_max = list_mail(&new_dir).last().map_or(0, |f| f.arrival_ms);
        let floor = queued_max.max(self.peer.last_arrival);
        let arrival = now_ms().max(floor.saturating_add(1));
        self.peer.last_arrival = arrival;

        let file_name = format!("{arrival:0width$}-{}.md", header.id, width = ARRIVAL_DIGITS);
        let final_path = new_dir.join(&file_name);
        if final_path.exists() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} already exists", final_path.display()),
            ));
        }
        let tmp = new_dir.join(format!(".{file_name}.tmp"));
        write_atomic(&final_path, &tmp, render_message(header, body).as_bytes())
    }

    /// Hand the oldest queued messages of `name` to `client_id` as one
    /// `PeerMessages` frame.
    ///
    /// The batch is chosen before anything moves: the first message
    /// always, then more while the frame stays within
    /// [`MAX_BATCH_BYTES`] and [`MAX_BATCH_MESSAGES`]. Each chosen
    /// message gets its `seen/` copy (with the `delivered` header) written
    /// to a temporary file; then the frame is queued on the client's
    /// channel; only if that succeeds are the copies renamed into place
    /// and the `new/` originals removed. A refused frame leaves `new/`
    /// untouched. The writer task may put the frame on the wire a moment
    /// before the renames finish; the reported `seen/` path exists by
    /// the time the receiving command can act on it.
    ///
    /// Returns the delivered ids, or `None` when nothing is queued.
    fn deliver_batch(
        &mut self,
        name: &str,
        client_id: u64,
        reason: PeerRecvReason,
    ) -> Result<Option<Vec<String>>, DeliverError> {
        let dir = self.peer.mailbox(name);
        let seen_dir = dir.join(SEEN_DIR);
        let mut queued = list_mail(&dir.join(NEW_DIR));
        // An original whose seen/ copy exists was handed out already; only
        // removing it failed (a file held open elsewhere, or the server
        // stopped in between). Removing it now cannot lose a message: the
        // seen/ copy is renamed into place only after its frame was queued.
        queued.retain(|file| {
            if !seen_dir.join(&file.file_name).exists() {
                return true;
            }
            match fs::remove_file(&file.path) {
                Ok(()) => log::info!("peer: removed {}: already delivered", file.path.display()),
                Err(e) => log::warn!(
                    "peer: {} was already delivered but cannot be removed: {e}",
                    file.path.display()
                ),
            }
            false
        });
        if queued.is_empty() {
            return Ok(None);
        }
        // Never earlier than the last activity, so a message is "read"
        // only after activity that comes strictly later.
        let delivered_ms = now_ms().max(self.last_active(name).unwrap_or(0));

        let mut chosen: Vec<(&MailFile, Vec<u8>)> = Vec::new();
        let mut messages = Vec::new();
        let mut size = ENVELOPE_BYTES;
        let mut next = queued.len();
        for (i, file) in queued.iter().enumerate() {
            if messages.len() >= MAX_BATCH_MESSAGES {
                next = i;
                break;
            }
            let Some((message, seen_copy)) = load_for_delivery(file, &seen_dir, delivered_ms)
            else {
                continue;
            };
            let len = message_len(&message);
            if !messages.is_empty() && size + len > MAX_BATCH_BYTES {
                next = i;
                break;
            }
            size += len;
            messages.push(message);
            chosen.push((file, seen_copy));
        }
        if messages.is_empty() {
            return Ok(None);
        }
        let remaining = count_u32(queued.len() - next);

        // Stage the seen/ copies.
        let mut staged: Vec<(PathBuf, PathBuf, &Path)> = Vec::new();
        let mut stage_error = create_dir_private(&seen_dir).err();
        for (file, copy) in &chosen {
            if stage_error.is_some() {
                break;
            }
            let tmp = seen_dir.join(format!(".{}.tmp", file.file_name));
            match write_private(&tmp, copy) {
                Ok(()) => staged.push((tmp, seen_dir.join(&file.file_name), file.path.as_path())),
                Err(e) => {
                    let _ = fs::remove_file(&tmp);
                    stage_error = Some(e);
                }
            }
        }
        if let Some(e) = stage_error {
            discard(&staged);
            return Err(DeliverError::Io(format!("cannot write seen/: {e}")));
        }

        let ids: Vec<String> = messages.iter().map(|m| m.id.clone()).collect();
        let reply = ServerMessage::PeerMessages {
            messages,
            remaining,
            reason,
        };
        let Some(frame) = loom_protocol::codec::frame_server_msg(&reply) else {
            discard(&staged);
            return Err(DeliverError::Io("reply does not fit in one frame".into()));
        };
        let queued_ok = self
            .clients
            .get(&client_id)
            .is_some_and(|c| c.try_send_frame(bytes::Bytes::from(frame)).is_ok());
        if !queued_ok {
            discard(&staged);
            return Err(DeliverError::Unreachable);
        }
        self.peer
            .last_delivered
            .insert(name.to_string(), delivered_ms);

        for (tmp, seen_path, new_path) in &staged {
            if let Err(e) = fs::rename(tmp, seen_path) {
                // Already handed out: leaving the original in new/ means
                // it may be delivered again, which beats losing it.
                log::error!(
                    "peer: delivered {} but cannot move it to seen/: {e}",
                    new_path.display()
                );
                let _ = fs::remove_file(tmp);
                continue;
            }
            if let Err(e) = fs::remove_file(new_path) {
                // Its seen/ copy now marks it as delivered: it is not
                // counted or handed out again, and the next delivery
                // retries the removal.
                log::error!("peer: cannot remove {}: {e}", new_path.display());
            }
        }
        Ok(Some(ids))
    }
}

/// A `PeerMessages` reply without messages.
fn no_messages(reason: PeerRecvReason) -> ServerMessage {
    ServerMessage::PeerMessages {
        messages: Vec::new(),
        remaining: 0,
        reason,
    }
}

/// Read a queued message for delivery: the `PeerMessage` to send and the
/// bytes of its `seen/` copy (the original with a `delivered` header
/// added). `None` (logged) when the file cannot be used.
fn load_for_delivery(
    file: &MailFile,
    seen_dir: &Path,
    delivered_ms: u64,
) -> Option<(PeerMessage, Vec<u8>)> {
    let skip = |why: String| {
        log::warn!("peer: skipping {}: {why}", file.path.display());
        None
    };
    let bytes = match read_capped(&file.path, MAX_MESSAGE_FILE_BYTES + 1) {
        Ok(b) => b,
        Err(e) => return skip(e.to_string()),
    };
    if bytes.len() as u64 > MAX_MESSAGE_FILE_BYTES {
        return skip(format!("larger than {MAX_MESSAGE_FILE_BYTES} bytes"));
    }
    let text = match String::from_utf8(bytes) {
        Ok(t) => t,
        Err(_) => return skip("not UTF-8".into()),
    };
    let parsed = match parse_message(&text) {
        Ok(p) => p,
        Err(e) => return skip(e),
    };
    let seen_path = seen_dir.join(&file.file_name);
    let body = if parsed.body.len() > MAX_PEER_BODY_BYTES {
        format!(
            "{}\n\n[loomtty: body truncated; full text in {}]\n",
            truncate_at_char_boundary(parsed.body, MAX_PEER_BODY_BYTES),
            seen_path.display()
        )
    } else {
        parsed.body.to_string()
    };
    let mut seen_copy = String::with_capacity(text.len() + 32);
    seen_copy.push_str(&text[..parsed.separator_at]);
    let _ = writeln!(seen_copy, "delivered: {delivered_ms}");
    seen_copy.push_str(&text[parsed.separator_at..]);

    let h = parsed.header;
    let message = PeerMessage {
        id: h.id,
        thread: h.thread,
        from: h.from,
        to: h.to,
        subject: h.subject,
        reply_to: h.reply_to,
        sent_ms: h.sent_ms,
        delivered_ms,
        path: path_string(&seen_path),
        body,
    };
    Some((message, seen_copy.into_bytes()))
}

/// Remove staged temporary files after a failed delivery.
fn discard(staged: &[(PathBuf, PathBuf, &Path)]) {
    for (tmp, _, _) in staged {
        let _ = fs::remove_file(tmp);
    }
}

// ── Message file format ─────────────────────────────────────────────

fn render_message(h: &Header, body: &str) -> String {
    let mut s = String::with_capacity(body.len() + 256);
    let _ = writeln!(s, "id: {}", h.id);
    let _ = writeln!(s, "thread: {}", h.thread);
    let _ = writeln!(s, "from: {}", h.from);
    let _ = writeln!(s, "to: {}", h.to);
    let _ = writeln!(s, "subject: {}", h.subject);
    if let Some(r) = &h.reply_to {
        let _ = writeln!(s, "reply_to: {r}");
    }
    let _ = writeln!(s, "sent: {}", h.sent_ms);
    if let Some(d) = h.delivered_ms {
        let _ = writeln!(s, "delivered: {d}");
    }
    s.push_str(SEPARATOR);
    s.push('\n');
    s.push_str(body);
    s
}

struct Parsed<'a> {
    header: Header,
    /// Byte offset of the `---` line.
    separator_at: usize,
    body: &'a str,
}

/// Parse a message file. Header lines are split at the first `": "` (a
/// value may contain colons, e.g. `from: host:name`); a line `key:` is
/// an empty value; unknown keys and stray lines are ignored; a repeated
/// key takes its last value. Hostile values are validated or sanitised.
fn parse_message(text: &str) -> Result<Parsed<'_>, String> {
    let mut fields: Vec<(&str, &str)> = Vec::new();
    let mut pos = 0;
    loop {
        let newline = text[pos..].find('\n').map(|i| pos + i);
        let line_end = newline.unwrap_or(text.len());
        let raw = &text[pos..line_end];
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if line == SEPARATOR {
            let body_start = newline.map_or(text.len(), |n| n + 1);
            let header = header_from_fields(&fields)?;
            return Ok(Parsed {
                header,
                separator_at: pos,
                body: &text[body_start..],
            });
        }
        let Some(n) = newline else {
            return Err("no '---' line after the header".into());
        };
        if let Some((key, value)) = line
            .split_once(": ")
            .or_else(|| line.strip_suffix(':').map(|k| (k, "")))
        {
            fields.push((key, value));
        }
        pos = n + 1;
    }
}

fn header_from_fields(fields: &[(&str, &str)]) -> Result<Header, String> {
    let get = |key: &str| {
        fields
            .iter()
            .rev()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| *v)
    };
    let id = get("id").ok_or("missing id")?;
    let thread = id_thread(id).ok_or_else(|| format!("bad id {}", show(id)))?;
    let from = get("from").ok_or("missing from")?;
    if from.len() > MAX_ADDRESS_LEN || parse_peer_address(from).is_err() {
        return Err(format!("bad from {}", show(from)));
    }
    let to = get("to").ok_or("missing to")?;
    validate_peer_name(to).map_err(|_| format!("bad to {}", show(to)))?;
    let sent_ms = get("sent")
        .and_then(|v| v.trim().parse().ok())
        .ok_or("missing or bad sent")?;
    Ok(Header {
        id: id.to_string(),
        thread: thread.to_string(),
        from: from.to_string(),
        to: to.to_string(),
        subject: sanitize_subject(get("subject").unwrap_or("")),
        reply_to: get("reply_to")
            .filter(|r| id_thread(r).is_some())
            .map(str::to_string),
        sent_ms,
        delivered_ms: get("delivered").and_then(|v| v.trim().parse().ok()),
    })
}

/// Read just enough of a message file to parse its header.
fn read_header(path: &Path) -> Result<Header, String> {
    let bytes = read_capped(path, HEADER_READ_BYTES).map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&bytes);
    parse_message(&text).map(|p| p.header)
}

/// The thread of a message id, without echoing a hostile id in an error.
fn id_thread(id: &str) -> Option<&str> {
    if id.len() != PEER_ID_LEN {
        return None;
    }
    message_thread(id).ok()
}

// ── Directory helpers ───────────────────────────────────────────────

/// Mailbox names under the mail root (directories with valid names).
fn list_mailboxes(root: &Path) -> Vec<String> {
    let entries = match fs::read_dir(root) {
        Ok(e) => e,
        Err(e) => {
            if e.kind() != io::ErrorKind::NotFound {
                log::warn!("peer: cannot read {}: {e}", root.display());
            }
            return Vec::new();
        }
    };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| validate_peer_name(n).is_ok())
        .collect();
    names.sort();
    names
}

/// Message files in `dir`, in arrival order. Anything else (temporary
/// files, stray names) is ignored.
fn list_mail(dir: &Path) -> Vec<MailFile> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) => {
            if e.kind() != io::ErrorKind::NotFound {
                log::warn!("peer: cannot read {}: {e}", dir.display());
            }
            return Vec::new();
        }
    };
    let mut files: Vec<MailFile> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|e| {
            let file_name = e.file_name().into_string().ok()?;
            let arrival_ms = parse_file_name(&file_name)?;
            Some(MailFile {
                arrival_ms,
                path: e.path(),
                file_name,
            })
        })
        .collect();
    files.sort_by(|a, b| a.file_name.cmp(&b.file_name));
    files
}

/// Queued messages of the mailbox at `mailbox`, in arrival order. A
/// `new/` file whose name is already in `seen/` was delivered (see
/// [`Server::deliver_batch`]) and is not queued.
fn list_queued(mailbox: &Path) -> Vec<MailFile> {
    let seen_dir = mailbox.join(SEEN_DIR);
    let mut files = list_mail(&mailbox.join(NEW_DIR));
    files.retain(|f| !seen_dir.join(&f.file_name).exists());
    files
}

/// Arrival time from `<13 digits>-<id>.md`.
fn parse_file_name(name: &str) -> Option<u64> {
    let stem = name.strip_suffix(".md")?;
    let (ms, rest) = stem.split_at_checked(ARRIVAL_DIGITS)?;
    let id = rest.strip_prefix('-')?;
    if !ms.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    id_thread(id)?;
    ms.parse().ok()
}

/// Create a directory (and parents) private to the user (0700 on Unix).
fn create_dir_private(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

/// Write a file readable only by the user (0600 on Unix).
fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    f.write_all(data)
}

/// Write `data` to `tmp`, then rename it over `path`.
fn write_atomic(path: &Path, tmp: &Path, data: &[u8]) -> io::Result<()> {
    write_private(tmp, data)?;
    fs::rename(tmp, path).inspect_err(|_| {
        let _ = fs::remove_file(tmp);
    })
}

/// Read at most `cap` bytes of a file.
fn read_capped(path: &Path, cap: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    fs::File::open(path)?.take(cap).read_to_end(&mut bytes)?;
    Ok(bytes)
}

// ── Small helpers ───────────────────────────────────────────────────

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn count_u32(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// Wire size of one message inside a `PeerMessages` reply.
fn message_len(message: &PeerMessage) -> usize {
    rmp_serde::to_vec(message).map_or(usize::MAX / 2, |v| v.len())
}

/// Wire size of one entry inside a `PeerLogReply`.
fn log_entry_len(entry: &PeerLogEntry) -> usize {
    rmp_serde::to_vec(entry).map_or(usize::MAX / 2, |v| v.len())
}

fn path_string(path: &Path) -> String {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    absolute.to_string_lossy().into_owned()
}

/// A client-supplied value for an error message: debug-quoted and cut
/// short, so a hostile value cannot blow up the reply.
fn show(value: &str) -> String {
    const MAX: usize = 64;
    if value.len() <= MAX {
        format!("{value:?}")
    } else {
        format!("{:?}...", truncate_at_char_boundary(value, MAX))
    }
}

fn truncate_at_char_boundary(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
#[path = "peer_tests.rs"]
mod tests;
