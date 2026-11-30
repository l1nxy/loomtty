//! Tests for the peer mailboxes. Every test uses its own temporary mail
//! root; nothing touches the user's state directory.

use super::*;
use crate::daemon::client::ClientState;
use bytes::Bytes;
use loom_term::pane::TerminalColors;
use std::collections::HashMap;
use tempfile::TempDir;
use tokio::sync::mpsc;

const CONTROL: &str = "__control__";

fn server_in(dir: &Path) -> Server {
    let mut server = Server::new("", 8.0, TerminalColors::default());
    server.peer.mail_root = dir.to_path_buf();
    server
}

fn client_state(id: u64, tx: mpsc::Sender<Bytes>) -> ClientState {
    ClientState {
        id,
        tx,
        damage: HashMap::new(),
        last_acked_generation: 0,
        max_input_seq: HashMap::new(),
        received_input_seq: HashMap::new(),
        history_sent: HashMap::new(),
        send_failures: 0,
        cell_width: 8.0,
        cell_height: 16.0,
        viewport_width: 1024.0,
        viewport_height: 768.0,
        session_name: CONTROL.to_string(),
        last_sent_cursor: HashMap::new(),
        flow: Default::default(),
        stall: Default::default(),
        flow_acked: None,
        peer_version: loom_protocol::codec::MIN_RUN_VERSION,
    }
}

/// Attach a control client and return its frame receiver.
fn connect(server: &mut Server, id: u64) -> mpsc::Receiver<Bytes> {
    let (tx, rx) = mpsc::channel(64);
    server.clients.insert(id, client_state(id, tx));
    rx
}

/// Attach a control client whose connection is already gone.
fn connect_dead(server: &mut Server, id: u64) {
    let (tx, rx) = mpsc::channel(64);
    drop(rx);
    server.clients.insert(id, client_state(id, tx));
}

/// Run one request the way the connection loop does; returns the wait
/// timers it asked for as `(name, token)`.
fn request(server: &mut Server, client_id: u64, msg: ClientMessage) -> Vec<(String, u64)> {
    let mut timers = Vec::new();
    let mut rest = Vec::new();
    for r in server.handle_message(msg, client_id) {
        match r {
            ServerResponse::StartPeerWaitTimer { name, token, .. } => timers.push((name, token)),
            other => rest.push(other),
        }
    }
    server.dispatch_responses(rest);
    timers
}

fn decode(frame: &Bytes) -> ServerMessage {
    assert_eq!(frame[0], loom_protocol::codec::TAG_SERVER_MSG);
    assert!(frame.len() - 5 <= loom_protocol::codec::MAX_CONTROL_FRAME_LEN as usize);
    rmp_serde::from_slice(&frame[5..]).expect("decodable server message")
}

fn drain(rx: &mut mpsc::Receiver<Bytes>) -> Vec<ServerMessage> {
    let mut out = Vec::new();
    while let Ok(frame) = rx.try_recv() {
        out.push(decode(&frame));
    }
    out
}

/// The single reply a request produced.
fn reply(rx: &mut mpsc::Receiver<Bytes>) -> ServerMessage {
    let mut msgs = drain(rx);
    assert_eq!(msgs.len(), 1, "expected one reply, got {msgs:?}");
    msgs.pop().unwrap()
}

fn send_msg(to: &str, from: &str, subject: &str, body: &str) -> ClientMessage {
    ClientMessage::PeerSend {
        to: to.into(),
        from: from.into(),
        subject: subject.into(),
        body: body.into(),
        reply_to: None,
    }
}

fn recv_msg(name: &str, wait: bool, timeout_ms: Option<u64>) -> ClientMessage {
    ClientMessage::PeerRecv {
        name: name.into(),
        wait,
        timeout_ms,
    }
}

/// Send and return `(id, thread, status)`.
fn send(
    server: &mut Server,
    rx: &mut mpsc::Receiver<Bytes>,
    cid: u64,
    msg: ClientMessage,
) -> (String, String, PeerDelivery) {
    request(server, cid, msg);
    match reply(rx) {
        ServerMessage::PeerSendResult { id, thread, status } => (id, thread, status),
        other => panic!("expected PeerSendResult, got {other:?}"),
    }
}

fn expect_messages(msg: ServerMessage) -> (Vec<PeerMessage>, u32, PeerRecvReason) {
    match msg {
        ServerMessage::PeerMessages {
            messages,
            remaining,
            reason,
        } => (messages, remaining, reason),
        other => panic!("expected PeerMessages, got {other:?}"),
    }
}

fn expect_error(msg: ServerMessage) -> String {
    match msg {
        ServerMessage::Error { message } => message,
        other => panic!("expected Error, got {other:?}"),
    }
}

fn files_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = match fs::read_dir(dir) {
        Ok(entries) => entries
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect(),
        Err(_) => Vec::new(),
    };
    names.sort();
    names
}

fn log_entries(
    server: &mut Server,
    rx: &mut mpsc::Receiver<Bytes>,
    cid: u64,
    name: Option<&str>,
) -> Vec<PeerLogEntry> {
    request(
        server,
        cid,
        ClientMessage::PeerLog {
            name: name.map(str::to_string),
            limit: 1000,
        },
    );
    match reply(rx) {
        ServerMessage::PeerLogReply { entries } => entries,
        other => panic!("expected PeerLogReply, got {other:?}"),
    }
}

fn states(entries: &[PeerLogEntry]) -> Vec<PeerMsgState> {
    entries.iter().map(|e| e.state).collect()
}

// ── Send / recv ─────────────────────────────────────────────────────

#[test]
fn send_queues_never_seen_then_last_seen() {
    let tmp = TempDir::new().unwrap();
    let mut server = server_in(tmp.path());
    let mut rx = connect(&mut server, 1);

    let (_, _, status) = send(
        &mut server,
        &mut rx,
        1,
        send_msg("reviewer", "main", "s", "one"),
    );
    assert_eq!(
        status,
        PeerDelivery::Queued {
            unread: 1,
            last_seen_ms: None
        }
    );

    request(&mut server, 1, recv_msg("reviewer", false, None));
    let (messages, _, reason) = expect_messages(reply(&mut rx));
    assert_eq!(reason, PeerRecvReason::Messages);
    assert_eq!(messages.len(), 1);

    let (_, _, status) = send(
        &mut server,
        &mut rx,
        1,
        send_msg("reviewer", "main", "s", "two"),
    );
    match status {
        PeerDelivery::Queued {
            unread: 1,
            last_seen_ms: Some(ms),
        } => assert!(ms > 0),
        other => panic!("expected queued with last seen, got {other:?}"),
    }
}

#[test]
fn recv_returns_queued_message_and_moves_it_to_seen() {
    let tmp = TempDir::new().unwrap();
    let mut server = server_in(tmp.path());
    let mut rx = connect(&mut server, 1);
    let body = "line one\nfrom: not-a-header\n---\nstill body\n";
    let (id, thread, _) = send(
        &mut server,
        &mut rx,
        1,
        send_msg("reviewer", "main", "please look: now", body),
    );

    request(&mut server, 1, recv_msg("reviewer", false, None));
    let (messages, remaining, reason) = expect_messages(reply(&mut rx));
    assert_eq!((remaining, reason), (0, PeerRecvReason::Messages));
    let m = &messages[0];
    assert_eq!(m.id, id);
    assert_eq!(m.thread, thread);
    assert_eq!(m.from, "main");
    assert_eq!(m.to, "reviewer");
    assert_eq!(m.subject, "please look: now");
    assert_eq!(m.body, body);
    assert!(m.delivered_ms >= m.sent_ms);

    let mailbox = tmp.path().join("reviewer");
    assert!(files_in(&mailbox.join("new")).is_empty());
    let seen = files_in(&mailbox.join("seen"));
    assert_eq!(seen.len(), 1);
    assert!(seen[0].ends_with(&format!("-{id}.md")), "{seen:?}");
    assert_eq!(seen[0].len(), 13 + 1 + 13 + 3);
    let seen_path = mailbox.join("seen").join(&seen[0]);
    assert_eq!(Path::new(&m.path), std::path::absolute(&seen_path).unwrap());
    let text = fs::read_to_string(&seen_path).unwrap();
    assert!(
        text.contains(&format!("\ndelivered: {}\n", m.delivered_ms)),
        "{text}"
    );
    let parsed = parse_message(&text).unwrap();
    assert_eq!(parsed.body, body);
    assert_eq!(parsed.header.delivered_ms, Some(m.delivered_ms));
    assert_eq!(parsed.header.from, "main");
}

#[test]
fn recv_on_empty_mailbox_is_empty_and_keeps_the_waiter() {
    let tmp = TempDir::new().unwrap();
    let mut server = server_in(tmp.path());
    let mut waiter = connect(&mut server, 1);
    let mut other = connect(&mut server, 2);

    request(&mut server, 1, recv_msg("main", true, None));
    assert!(drain(&mut waiter).is_empty());

    request(&mut server, 2, recv_msg("main", false, None));
    let (messages, remaining, reason) = expect_messages(reply(&mut other));
    assert!(messages.is_empty());
    assert_eq!((remaining, reason), (0, PeerRecvReason::Empty));
    assert!(
        drain(&mut waiter).is_empty(),
        "non-wait recv must not preempt"
    );
    assert_eq!(server.peer.waits["main"].client_id, 1);
}

#[test]
fn send_to_a_waiter_delivers_directly() {
    let tmp = TempDir::new().unwrap();
    let mut server = server_in(tmp.path());
    let mut waiter = connect(&mut server, 1);
    let mut sender = connect(&mut server, 2);

    request(&mut server, 1, recv_msg("reviewer", true, None));
    let (id, _, status) = send(
        &mut server,
        &mut sender,
        2,
        send_msg("reviewer", "main", "hi", "body"),
    );
    assert_eq!(status, PeerDelivery::Delivered);

    let (messages, remaining, reason) = expect_messages(reply(&mut waiter));
    assert_eq!((remaining, reason), (0, PeerRecvReason::Messages));
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].id, id);
    assert!(Path::new(&messages[0].path).exists());
    assert!(!server.peer.waits.contains_key("reviewer"));
    assert!(files_in(&tmp.path().join("reviewer").join("new")).is_empty());
    assert_eq!(files_in(&tmp.path().join("reviewer").join("seen")).len(), 1);
}

#[test]
fn waiter_with_closed_connection_leaves_message_queued() {
    let tmp = TempDir::new().unwrap();
    let mut server = server_in(tmp.path());
    connect_dead(&mut server, 1);
    let mut sender = connect(&mut server, 2);

    request(&mut server, 1, recv_msg("reviewer", true, None));
    assert!(server.peer.waits.contains_key("reviewer"));

    let (_, _, status) = send(
        &mut server,
        &mut sender,
        2,
        send_msg("reviewer", "main", "", "x"),
    );
    assert!(
        matches!(status, PeerDelivery::Queued { unread: 1, .. }),
        "{status:?}"
    );
    assert!(
        !server.peer.waits.contains_key("reviewer"),
        "dead waiter dropped"
    );
    assert_eq!(files_in(&tmp.path().join("reviewer").join("new")).len(), 1);
    // Nothing was moved, and the staged seen/ copy was cleaned up.
    assert!(files_in(&tmp.path().join("reviewer").join("seen")).is_empty());
}

#[test]
fn a_new_waiter_preempts_the_old_one() {
    let tmp = TempDir::new().unwrap();
    let mut server = server_in(tmp.path());
    let mut first = connect(&mut server, 1);
    let mut second = connect(&mut server, 2);
    let mut sender = connect(&mut server, 3);

    request(&mut server, 1, recv_msg("main", true, None));
    request(&mut server, 2, recv_msg("main", true, None));
    let (messages, remaining, reason) = expect_messages(reply(&mut first));
    assert!(messages.is_empty());
    assert_eq!((remaining, reason), (0, PeerRecvReason::Preempted));
    assert!(drain(&mut second).is_empty());

    let (_, _, status) = send(
        &mut server,
        &mut sender,
        3,
        send_msg("main", "reviewer", "", "x"),
    );
    assert_eq!(status, PeerDelivery::Delivered);
    let (messages, _, _) = expect_messages(reply(&mut second));
    assert_eq!(messages.len(), 1);
    assert!(drain(&mut first).is_empty());
}

#[test]
fn timeout_expires_only_the_current_registration() {
    let tmp = TempDir::new().unwrap();
    let mut server = server_in(tmp.path());
    let mut first = connect(&mut server, 1);
    let mut second = connect(&mut server, 2);

    let timers = request(&mut server, 1, recv_msg("main", true, Some(10)));
    assert_eq!(timers.len(), 1);
    let (name, old_token) = timers[0].clone();
    assert_eq!(name, "main");

    // Replaced before the timer fires: the stale timer is a no-op.
    let timers = request(&mut server, 2, recv_msg("main", true, Some(10)));
    let (_, new_token) = timers[0].clone();
    assert_ne!(old_token, new_token);
    let (_, _, reason) = expect_messages(reply(&mut first));
    assert_eq!(reason, PeerRecvReason::Preempted);
    assert!(!server.expire_peer_wait("main", old_token));
    assert_eq!(server.peer.waits["main"].client_id, 2);
    assert!(drain(&mut second).is_empty());

    assert!(server.expire_peer_wait("main", new_token));
    let (messages, remaining, reason) = expect_messages(reply(&mut second));
    assert!(messages.is_empty());
    assert_eq!((remaining, reason), (0, PeerRecvReason::Timeout));
    assert!(server.peer.waits.is_empty());
    // A second expiry (or one after delivery) does nothing.
    assert!(!server.expire_peer_wait("main", new_token));

    // No timeout requested: no timer. A huge timeout must not overflow.
    assert!(request(&mut server, 2, recv_msg("main", true, None)).is_empty());
    assert!(request(&mut server, 2, recv_msg("main", true, Some(u64::MAX))).len() <= 1);
}

#[tokio::test(start_paused = true)]
async fn wait_timer_fires_at_the_deadline() {
    let tmp = TempDir::new().unwrap();
    let mut server = server_in(tmp.path());
    let mut rx = connect(&mut server, 1);
    let mut responses = server.handle_message(recv_msg("main", true, Some(5_000)), 1);
    let state = Arc::new(Mutex::new(server));
    let Some(ServerResponse::StartPeerWaitTimer {
        name,
        token,
        deadline,
    }) = responses.pop()
    else {
        panic!("expected a wait timer");
    };
    spawn_peer_wait_timer(&state, name, token, deadline);

    tokio::time::sleep(Duration::from_millis(4_900)).await;
    assert!(rx.try_recv().is_err(), "fired early");
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (messages, _, reason) = expect_messages(decode(&rx.try_recv().expect("timeout reply")));
    assert!(messages.is_empty());
    assert_eq!(reason, PeerRecvReason::Timeout);
    assert!(state.lock().await.peer.waits.is_empty());
}

#[test]
fn control_connection_times_out_a_waiting_recv() {
    use tokio::io::AsyncWriteExt;
    let tmp = TempDir::new().unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let (client_reader, server_writer) = tokio::io::duplex(64 * 1024);
        let (server_reader, client_writer) = tokio::io::duplex(64 * 1024);
        let state = Arc::new(Mutex::new(server_in(tmp.path())));
        let handle = tokio::spawn(crate::daemon::connection::handle_client(
            server_reader,
            server_writer,
            state.clone(),
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        ));
        let mut reader = tokio::io::BufReader::new(client_reader);
        let mut writer = tokio::io::BufWriter::new(client_writer);
        let hello = loom_protocol::codec::ClientHello {
            session_name: CONTROL.to_string(),
            width: 1024,
            height: 768,
            cell_width: 8.0,
            cell_height: 16.0,
        };
        loom_protocol::codec::write_client_hello(&mut writer, &hello)
            .await
            .unwrap();
        writer.flush().await.unwrap();
        loom_protocol::codec::read_server_hello(&mut reader)
            .await
            .unwrap();
        loom_protocol::codec::encode_client_msg(&mut writer, &recv_msg("main", true, Some(50)))
            .await
            .unwrap();
        writer.flush().await.unwrap();

        let frame = tokio::time::timeout(
            Duration::from_secs(5),
            loom_protocol::codec::read_frame(&mut reader),
        )
        .await
        .expect("reply before the test timeout")
        .unwrap();
        match frame {
            loom_protocol::codec::Frame::ServerMsg(msg) => {
                let (messages, _, reason) = expect_messages(msg);
                assert!(messages.is_empty());
                assert_eq!(reason, PeerRecvReason::Timeout);
            }
            _ => panic!("expected a server message"),
        }
        assert!(state.lock().await.peer.waits.is_empty());
        handle.abort();
    });
}

// ── Client removal ──────────────────────────────────────────────────

#[test]
fn removing_the_holder_drops_its_registration() {
    let tmp = TempDir::new().unwrap();
    let mut server = server_in(tmp.path());
    let _rx = connect(&mut server, 1);
    request(&mut server, 1, recv_msg("main", true, None));
    request(&mut server, 1, recv_msg("other", true, None));
    assert_eq!(server.peer.waits.len(), 2);
    assert!(server.remove_client(1));
    assert!(server.peer.waits.is_empty());
}

#[test]
fn removing_a_replaced_waiter_keeps_the_newer_one() {
    let tmp = TempDir::new().unwrap();
    let mut server = server_in(tmp.path());
    let _first = connect(&mut server, 1);
    let _second = connect(&mut server, 2);
    request(&mut server, 1, recv_msg("main", true, None));
    request(&mut server, 2, recv_msg("main", true, None));
    server.remove_client(1);
    assert_eq!(server.peer.waits["main"].client_id, 2);
    // Every removal path goes through remove_client, including responses.
    server.dispatch_responses(vec![ServerResponse::RemoveClient(2)]);
    assert!(server.peer.waits.is_empty());
}

// ── Batches ─────────────────────────────────────────────────────────

#[test]
fn batch_is_split_by_frame_size() {
    let tmp = TempDir::new().unwrap();
    let mut server = server_in(tmp.path());
    let mut rx = connect(&mut server, 1);
    let big = "x".repeat(400 * 1024);
    let mut ids = Vec::new();
    for _ in 0..3 {
        ids.push(send(&mut server, &mut rx, 1, send_msg("main", "a", "", &big)).0);
    }
    request(&mut server, 1, recv_msg("main", false, None));
    let (messages, remaining, _) = expect_messages(reply(&mut rx));
    assert_eq!(messages.len(), 2);
    assert_eq!(remaining, 1);
    assert_eq!(
        messages.iter().map(|m| m.id.clone()).collect::<Vec<_>>(),
        ids[..2]
    );
    assert_eq!(files_in(&tmp.path().join("main").join("new")).len(), 1);

    request(&mut server, 1, recv_msg("main", false, None));
    let (messages, remaining, _) = expect_messages(reply(&mut rx));
    assert_eq!((messages.len(), remaining), (1, 0));
    assert_eq!(messages[0].id, ids[2]);

    // Two maximum-size bodies never share a frame; the first always goes.
    let max = "y".repeat(MAX_PEER_BODY_BYTES);
    send(&mut server, &mut rx, 1, send_msg("main", "a", "", &max));
    send(&mut server, &mut rx, 1, send_msg("main", "a", "", &max));
    request(&mut server, 1, recv_msg("main", false, None));
    let (messages, remaining, _) = expect_messages(reply(&mut rx));
    assert_eq!((messages.len(), remaining), (1, 1));
}

#[test]
fn batch_is_split_by_count() {
    let tmp = TempDir::new().unwrap();
    let mut server = server_in(tmp.path());
    let mut rx = connect(&mut server, 1);
    for i in 0..105 {
        send(
            &mut server,
            &mut rx,
            1,
            send_msg("main", "a", "", &format!("{i}")),
        );
    }
    request(&mut server, 1, recv_msg("main", false, None));
    let (messages, remaining, _) = expect_messages(reply(&mut rx));
    assert_eq!((messages.len(), remaining), (MAX_BATCH_MESSAGES, 5));
    request(&mut server, 1, recv_msg("main", false, None));
    let (messages, remaining, _) = expect_messages(reply(&mut rx));
    assert_eq!((messages.len(), remaining), (5, 0));
    assert_eq!(messages[4].body, "104");
}

#[test]
fn arrival_order_survives_many_sends_in_one_millisecond() {
    let tmp = TempDir::new().unwrap();
    let mut server = server_in(tmp.path());
    let mut rx = connect(&mut server, 1);
    let ids: Vec<String> = (0..60)
        .map(|i| {
            send(
                &mut server,
                &mut rx,
                1,
                send_msg("main", "a", "", &format!("{i}")),
            )
            .0
        })
        .collect();
    let names = files_in(&tmp.path().join("main").join("new"));
    let arrivals: Vec<u64> = names.iter().map(|n| parse_file_name(n).unwrap()).collect();
    assert!(arrivals.windows(2).all(|w| w[0] < w[1]), "{arrivals:?}");

    request(&mut server, 1, recv_msg("main", false, None));
    let (messages, _, _) = expect_messages(reply(&mut rx));
    assert_eq!(
        messages.iter().map(|m| m.id.clone()).collect::<Vec<_>>(),
        ids
    );
}

// ── Validation ──────────────────────────────────────────────────────

#[test]
fn reply_to_continues_its_thread() {
    let tmp = TempDir::new().unwrap();
    let mut server = server_in(tmp.path());
    let mut rx = connect(&mut server, 1);
    let mut msg = send_msg("main", "reviewer", "", "re");
    if let ClientMessage::PeerSend { reply_to, .. } = &mut msg {
        *reply_to = Some("k3f9a2-x81mqd".into());
    }
    let (id, thread, _) = send(&mut server, &mut rx, 1, msg);
    assert_eq!(thread, "k3f9a2");
    assert!(id.starts_with("k3f9a2-") && id != "k3f9a2-x81mqd");

    request(&mut server, 1, recv_msg("main", false, None));
    let (messages, _, _) = expect_messages(reply(&mut rx));
    assert_eq!(messages[0].reply_to.as_deref(), Some("k3f9a2-x81mqd"));
    assert_eq!(messages[0].thread, "k3f9a2");

    // Without reply_to every send starts a new thread.
    let (a, ta, _) = send(&mut server, &mut rx, 1, send_msg("main", "x", "", "1"));
    let (_, tb, _) = send(&mut server, &mut rx, 1, send_msg("main", "x", "", "2"));
    assert_ne!(ta, tb);
    assert!(a.starts_with(&ta));
}

#[test]
fn malformed_requests_are_rejected_without_writing() {
    let tmp = TempDir::new().unwrap();
    let mut server = server_in(tmp.path());
    let mut rx = connect(&mut server, 1);
    let long = "a".repeat(100_000);
    let with_reply = |reply_to: &str| ClientMessage::PeerSend {
        to: "main".into(),
        from: "me".into(),
        subject: String::new(),
        body: "b".into(),
        reply_to: Some(reply_to.into()),
    };
    let bad = vec![
        send_msg("Main", "me", "", "b"),
        send_msg("con", "me", "", "b"),
        send_msg("host:main", "me", "", "b"),
        send_msg("../main", "me", "", "b"),
        send_msg("", "me", "", "b"),
        send_msg(&long, "me", "", "b"),
        send_msg("main", "x:con", "", "b"),
        send_msg("main", "Host:me", "", "b"),
        send_msg("main", "a:b:c", "", "b"),
        send_msg("main", &long, "", "b"),
        send_msg("main", "me", "two\nlines", "b"),
        send_msg("main", "me", "tab\there", "b"),
        send_msg("main", "me", &"s".repeat(257), "b"),
        send_msg("main", "me", "", &"b".repeat(MAX_PEER_BODY_BYTES + 1)),
        with_reply("bad"),
        with_reply("K3F9A2-X81MQD"),
        with_reply("k3f9a2-x81mqd\n---"),
        with_reply(""),
        with_reply(&long),
        recv_msg("Main", false, None),
        recv_msg("nul", true, Some(1)),
        ClientMessage::PeerLog {
            name: Some("lpt1".into()),
            limit: 5,
        },
    ];
    for msg in bad {
        let timers = request(&mut server, 1, msg);
        assert!(timers.is_empty());
        let err = expect_error(reply(&mut rx));
        assert!(err.starts_with("peer: "), "{err}");
        assert!(err.len() < 1024, "error echoes too much: {}", err.len());
    }
    assert!(server.peer.waits.is_empty());
    assert!(
        files_in(tmp.path()).is_empty(),
        "{:?}",
        files_in(tmp.path())
    );

    // The size limit is inclusive.
    let (_, _, status) = send(
        &mut server,
        &mut rx,
        1,
        send_msg("main", "me", "", &"b".repeat(MAX_PEER_BODY_BYTES)),
    );
    assert!(matches!(status, PeerDelivery::Queued { .. }));
}

#[test]
fn hostile_files_are_skipped_not_fatal() {
    let tmp = TempDir::new().unwrap();
    let mut server = server_in(tmp.path());
    let mut rx = connect(&mut server, 1);
    let (good, _, _) = send(&mut server, &mut rx, 1, send_msg("main", "a", "", "good"));
    let new_dir = tmp.path().join("main").join("new");
    let bad_files: &[(&str, &[u8])] = &[
        ("0000000000001-aaaaaa-bbbbbb.md", b"no separator at all"),
        ("0000000000002-aaaaaa-cccccc.md", b"id: ../../x\n---\nbody"),
        ("0000000000003-aaaaaa-dddddd.md", b"\xff\xfe\n---\n"),
        (
            "0000000000004-aaaaaa-eeeeee.md",
            b"id: aaaaaa-eeeeee\nfrom: a\nto: main\nsent: soon\n---\n",
        ),
        ("not-a-message.md", b"id: x\n---\n"),
        (".0000000000005-aaaaaa-ffffff.md.tmp", b"partial"),
    ];
    for (name, content) in bad_files {
        fs::write(new_dir.join(name), content).unwrap();
    }
    fs::create_dir(new_dir.join("0000000000006-aaaaaa-gggggg.md")).unwrap();
    // A hand-written message with CRLF, a colon in a value and an
    // escape sequence in the subject.
    fs::write(
        new_dir.join("0000000000007-hhhhhh-iiiiii.md"),
        "id: hhhhhh-iiiiii\r\nfrom: build:builder\r\nto: main\r\nsubject: a\u{1b}[31m: b\r\nsent: 5\r\nextra line\r\n---\r\nhand body",
    )
    .unwrap();

    request(&mut server, 1, recv_msg("main", false, None));
    let (messages, _, _) = expect_messages(reply(&mut rx));
    let ids: Vec<&str> = messages.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, ["hhhhhh-iiiiii", good.as_str()]);
    assert_eq!(messages[0].from, "build:builder");
    assert_eq!(messages[0].subject, "a[31m: b");
    assert_eq!(messages[0].body, "hand body");
    // Unusable files stay where they are.
    assert_eq!(files_in(&new_dir).len(), bad_files.len() + 1);

    // Log and list survive them too.
    let entries = log_entries(&mut server, &mut rx, 1, Some("main"));
    assert_eq!(entries.len(), 2);
    request(&mut server, 1, ClientMessage::PeerList);
    assert!(matches!(
        reply(&mut rx),
        ServerMessage::PeerListReply { .. }
    ));
}

#[test]
fn an_original_left_in_new_after_delivery_is_not_delivered_again() {
    let tmp = TempDir::new().unwrap();
    let mut server = server_in(tmp.path());
    let mut rx = connect(&mut server, 1);
    let (id, _, _) = send(&mut server, &mut rx, 1, send_msg("dup", "a", "", "once"));
    let new_dir = tmp.path().join("dup").join("new");
    let queued = files_in(&new_dir);
    let original = fs::read(new_dir.join(&queued[0])).unwrap();
    request(&mut server, 1, recv_msg("dup", false, None));
    let (messages, _, _) = expect_messages(reply(&mut rx));
    assert_eq!(messages[0].id, id);
    // The removal from new/ failed (or the server stopped right after
    // the rename): the original is back next to its seen/ copy.
    fs::write(new_dir.join(&queued[0]), &original).unwrap();

    // Not counted as unread, not listed twice.
    request(&mut server, 1, ClientMessage::PeerList);
    let ServerMessage::PeerListReply { peers, .. } = reply(&mut rx) else {
        panic!("expected PeerListReply");
    };
    let dup = peers.iter().find(|p| p.name == "dup").expect("dup listed");
    assert_eq!(dup.unread, 0);
    let entries = log_entries(&mut server, &mut rx, 1, Some("dup"));
    assert_eq!(states(&entries), [PeerMsgState::Delivered]);
    // A send's unread count leaves it out too: only the new message.
    let (next, _, status) = send(&mut server, &mut rx, 1, send_msg("dup", "a", "", "x"));
    assert!(matches!(status, PeerDelivery::Queued { unread: 1, .. }));
    let next_file: Vec<String> = files_in(&new_dir)
        .into_iter()
        .filter(|f| *f != queued[0])
        .collect();
    assert_eq!(next_file.len(), 1);

    // Not handed out again, and the leftover is cleaned up.
    request(&mut server, 1, recv_msg("dup", false, None));
    let (messages, remaining, reason) = expect_messages(reply(&mut rx));
    let ids: Vec<&str> = messages.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, [next.as_str()]);
    assert_eq!((remaining, reason), (0, PeerRecvReason::Messages));
    assert!(files_in(&new_dir).is_empty());
    let mut seen = queued.clone();
    seen.extend(next_file);
    seen.sort();
    assert_eq!(files_in(&tmp.path().join("dup").join("seen")), seen);

    // Behind a fresh message, the leftover is neither delivered nor
    // counted in `remaining`.
    let (fresh, _, _) = send(&mut server, &mut rx, 1, send_msg("dup", "a", "", "fresh"));
    fs::write(new_dir.join(&queued[0]), &original).unwrap();
    request(&mut server, 1, recv_msg("dup", false, None));
    let (messages, remaining, _) = expect_messages(reply(&mut rx));
    let ids: Vec<&str> = messages.iter().map(|m| m.id.as_str()).collect();
    assert_eq!((ids, remaining), (vec![fresh.as_str()], 0));
    assert!(files_in(&new_dir).is_empty());
}

#[test]
fn log_limit_skips_unparsable_files_among_the_newest() {
    let tmp = TempDir::new().unwrap();
    let mut server = server_in(tmp.path());
    let mut rx = connect(&mut server, 1);
    let subjects = ["one", "two", "three"];
    for s in subjects {
        send(&mut server, &mut rx, 1, send_msg("main", "a", s, "b"));
    }
    request(&mut server, 1, recv_msg("main", false, None));
    drain(&mut rx);
    send(&mut server, &mut rx, 1, send_msg("main", "a", "four", "b"));
    // Newer than everything else, and unreadable.
    let seen_dir = tmp.path().join("main").join("seen");
    fs::write(seen_dir.join("9999999999998-aaaaaa-bbbbbb.md"), "no header").unwrap();
    fs::write(seen_dir.join("9999999999999-aaaaaa-cccccc.md"), b"\xff").unwrap();

    let log = |server: &mut Server, rx: &mut mpsc::Receiver<Bytes>, limit| {
        request(
            server,
            1,
            ClientMessage::PeerLog {
                name: Some("main".into()),
                limit,
            },
        );
        match reply(rx) {
            ServerMessage::PeerLogReply { entries } => {
                entries.into_iter().map(|e| e.subject).collect::<Vec<_>>()
            }
            other => panic!("{other:?}"),
        }
    };
    // The queued "four" arrived after the delivered three; the bad files
    // do not use up the limit.
    assert_eq!(log(&mut server, &mut rx, 2), ["three", "four"]);
    assert_eq!(
        log(&mut server, &mut rx, 10),
        ["one", "two", "three", "four"]
    );
    assert!(log(&mut server, &mut rx, 0).is_empty());
}

#[test]
fn header_parsing_rules() {
    let text = "id: aaaaaa-bbbbbb\nfrom: laptop:main\nto: main\nsubject:\nsent: 7\nreply_to: zzzzzz-yyyyyy\ndelivered: 9\ndelivered: 11\n---\nbody\n---\nmore";
    let p = parse_message(text).unwrap();
    assert_eq!(p.header.thread, "aaaaaa");
    assert_eq!(p.header.from, "laptop:main");
    assert_eq!(p.header.subject, "");
    assert_eq!(p.header.reply_to.as_deref(), Some("zzzzzz-yyyyyy"));
    assert_eq!(p.header.delivered_ms, Some(11), "last value wins");
    assert_eq!(p.body, "body\n---\nmore");
    assert_eq!(&text[p.separator_at..p.separator_at + 3], "---");

    let header = Header {
        id: "aaaaaa-bbbbbb".into(),
        thread: "aaaaaa".into(),
        from: "main".into(),
        to: "x".into(),
        subject: "s: t".into(),
        reply_to: None,
        sent_ms: 3,
        delivered_ms: None,
    };
    let round = render_message(&header, "");
    assert_eq!(parse_message(&round).unwrap().header, header);
    assert_eq!(parse_message(&round).unwrap().body, "");

    for bad in [
        "",
        "---",
        "id: aaaaaa-bbbbbb\n",
        "id: aaaaaa-bbbbbb\nfrom: a\nto: b\n---\n",
    ] {
        assert!(parse_message(bad).is_err(), "{bad:?}");
    }
    assert_eq!(parse_file_name("0000000000042-aaaaaa-bbbbbb.md"), Some(42));
    for bad in [
        "000000000042-aaaaaa-bbbbbb.md",
        "0000000000042-aaaaaa-bbbbbb.txt",
        "000000000004x-aaaaaa-bbbbbb.md",
        "0000000000042_aaaaaa-bbbbbb.md",
        "0000000000042-aaaaaa-bbbbb.md",
        "é000000000042-aaaaaa-bbbbbb.md",
    ] {
        assert_eq!(parse_file_name(bad), None, "{bad:?}");
    }
}

// ── Log / list states ───────────────────────────────────────────────

#[test]
fn log_states_follow_last_active() {
    let tmp = TempDir::new().unwrap();
    let mut server = server_in(tmp.path());
    server.peer.host = "laptop".into();
    let mut rx = connect(&mut server, 1);

    send(
        &mut server,
        &mut rx,
        1,
        send_msg("main", "reviewer", "first", "1"),
    );
    let entries = log_entries(&mut server, &mut rx, 1, Some("main"));
    assert_eq!(states(&entries), [PeerMsgState::Queued]);
    assert_eq!(entries[0].delivered_ms, None);
    let queued_path = Path::new(&entries[0].path);
    assert_eq!(queued_path.parent().unwrap().file_name().unwrap(), "new");

    request(&mut server, 1, recv_msg("main", false, None));
    drain(&mut rx);
    let entries = log_entries(&mut server, &mut rx, 1, Some("main"));
    assert_eq!(states(&entries), [PeerMsgState::Delivered]);
    assert!(entries[0].delivered_ms.is_some());

    // ls and log do not count as activity.
    let before = server.last_active("main");
    request(&mut server, 1, ClientMessage::PeerList);
    drain(&mut rx);
    log_entries(&mut server, &mut rx, 1, None);
    assert_eq!(server.last_active("main"), before);
    let entries = log_entries(&mut server, &mut rx, 1, Some("main"));
    assert_eq!(states(&entries), [PeerMsgState::Delivered]);

    // A same-named sender on another host is someone else.
    send(
        &mut server,
        &mut rx,
        1,
        send_msg("other", "build:main", "", "x"),
    );
    assert_eq!(server.last_active("main"), before);
    let entries = log_entries(&mut server, &mut rx, 1, Some("main"));
    assert_eq!(states(&entries), [PeerMsgState::Delivered]);

    // This host's own identity sending counts.
    send(
        &mut server,
        &mut rx,
        1,
        send_msg("other", "laptop:main", "", "x"),
    );
    assert!(server.last_active("main") > before);
    let entries = log_entries(&mut server, &mut rx, 1, Some("main"));
    assert_eq!(states(&entries), [PeerMsgState::Read]);

    // Merged log of all mailboxes, newest last, limited to the most recent.
    send(
        &mut server,
        &mut rx,
        1,
        send_msg("main", "reviewer", "second", "2"),
    );
    let all = log_entries(&mut server, &mut rx, 1, None);
    let subjects: Vec<&str> = all.iter().map(|e| e.subject.as_str()).collect();
    assert_eq!(subjects, ["first", "", "", "second"]);
    request(
        &mut server,
        1,
        ClientMessage::PeerLog {
            name: None,
            limit: 2,
        },
    );
    match reply(&mut rx) {
        ServerMessage::PeerLogReply { entries } => {
            assert_eq!(entries.len(), 2);
            assert_eq!(entries[1].subject, "second");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn bare_local_sender_counts_without_a_host_name() {
    let tmp = TempDir::new().unwrap();
    let mut server = server_in(tmp.path());
    let mut rx = connect(&mut server, 1);
    send(
        &mut server,
        &mut rx,
        1,
        send_msg("main", "reviewer", "", "1"),
    );
    request(&mut server, 1, recv_msg("main", false, None));
    drain(&mut rx);
    // With no [peer] host, "host:main" is never local.
    send(
        &mut server,
        &mut rx,
        1,
        send_msg("reviewer", "laptop:main", "", "x"),
    );
    let entries = log_entries(&mut server, &mut rx, 1, Some("main"));
    assert_eq!(states(&entries), [PeerMsgState::Delivered]);
    send(
        &mut server,
        &mut rx,
        1,
        send_msg("reviewer", "main", "", "x"),
    );
    let entries = log_entries(&mut server, &mut rx, 1, Some("main"));
    assert_eq!(states(&entries), [PeerMsgState::Read]);
}

#[test]
fn a_waiter_fed_later_does_not_mark_its_message_read() {
    let tmp = TempDir::new().unwrap();
    let mut server = server_in(tmp.path());
    let mut waiter = connect(&mut server, 1);
    let mut sender = connect(&mut server, 2);
    request(&mut server, 1, recv_msg("main", true, None));
    let (_, _, status) = send(&mut server, &mut sender, 2, send_msg("main", "x", "", "1"));
    assert_eq!(status, PeerDelivery::Delivered);
    drain(&mut waiter);
    let entries = log_entries(&mut server, &mut sender, 2, Some("main"));
    assert_eq!(states(&entries), [PeerMsgState::Delivered]);
    // The next recv is the activity that marks it read.
    request(&mut server, 1, recv_msg("main", false, None));
    drain(&mut waiter);
    let entries = log_entries(&mut server, &mut sender, 2, Some("main"));
    assert_eq!(states(&entries), [PeerMsgState::Read]);
}

#[test]
fn list_reports_mailboxes_waiters_and_host() {
    let tmp = TempDir::new().unwrap();
    let mut server = server_in(tmp.path());
    server.peer.host = "laptop".into();
    let mut rx = connect(&mut server, 1);
    let _waiter = connect(&mut server, 2);
    send(
        &mut server,
        &mut rx,
        1,
        send_msg("reviewer", "build:builder", "", "1"),
    );
    send(
        &mut server,
        &mut rx,
        1,
        send_msg("reviewer", "build:builder", "", "2"),
    );
    request(&mut server, 2, recv_msg("main", true, None));
    fs::create_dir_all(tmp.path().join("Not-A-Name")).unwrap();

    request(&mut server, 1, ClientMessage::PeerList);
    let ServerMessage::PeerListReply { host, peers } = reply(&mut rx) else {
        panic!("expected PeerListReply");
    };
    assert_eq!(host, "laptop");
    let names: Vec<&str> = peers.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["main", "reviewer"]);
    assert!(peers[0].waiting && peers[0].last_seen_ms.is_some() && peers[0].unread == 0);
    assert!(!peers[1].waiting && peers[1].last_seen_ms.is_none() && peers[1].unread == 2);
}

// ── Restart ─────────────────────────────────────────────────────────

#[test]
fn a_fresh_server_sees_mail_and_activity_from_disk() {
    let tmp = TempDir::new().unwrap();
    let last_seen;
    let queued_id;
    {
        let mut server = server_in(tmp.path());
        let mut rx = connect(&mut server, 1);
        send(&mut server, &mut rx, 1, send_msg("main", "x", "", "old"));
        request(&mut server, 1, recv_msg("main", false, None));
        drain(&mut rx);
        queued_id = send(&mut server, &mut rx, 1, send_msg("main", "x", "", "queued")).0;
        last_seen = server.last_active("main");
        // A waiter does not survive a restart.
        request(&mut server, 1, recv_msg("other", true, None));
    }

    // A restart takes longer than a millisecond; the fresh server has no
    // in-memory floors.
    std::thread::sleep(Duration::from_millis(5));
    let mut server = server_in(tmp.path());
    let mut rx = connect(&mut server, 1);
    request(&mut server, 1, ClientMessage::PeerList);
    let ServerMessage::PeerListReply { peers, .. } = reply(&mut rx) else {
        panic!("expected PeerListReply");
    };
    let main = peers.iter().find(|p| p.name == "main").unwrap();
    assert_eq!((main.unread, main.last_seen_ms), (1, last_seen));
    assert!(peers.iter().all(|p| !p.waiting));

    // New arrivals still sort after what is on disk.
    let (later, _, _) = send(&mut server, &mut rx, 1, send_msg("main", "x", "", "later"));
    request(&mut server, 1, recv_msg("main", false, None));
    let (messages, _, _) = expect_messages(reply(&mut rx));
    let ids: Vec<&str> = messages.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, [queued_id.as_str(), later.as_str()]);
    let entries = log_entries(&mut server, &mut rx, 1, Some("main"));
    assert_eq!(
        states(&entries),
        [
            PeerMsgState::Read,
            PeerMsgState::Delivered,
            PeerMsgState::Delivered
        ]
    );
}

#[cfg(unix)]
#[test]
fn mailbox_files_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new().unwrap();
    let mut server = server_in(&tmp.path().join("mail"));
    let mut rx = connect(&mut server, 1);
    send(&mut server, &mut rx, 1, send_msg("main", "x", "", "secret"));
    request(&mut server, 1, recv_msg("main", false, None));
    drain(&mut rx);
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let mailbox = tmp.path().join("mail").join("main");
    assert_eq!(mode(&tmp.path().join("mail")), 0o700);
    assert_eq!(mode(&mailbox), 0o700);
    assert_eq!(mode(&mailbox.join("seen")), 0o700);
    assert_eq!(mode(&mailbox.join(LAST_ACTIVE_FILE)), 0o600);
    let seen = files_in(&mailbox.join("seen"));
    assert_eq!(mode(&mailbox.join("seen").join(&seen[0])), 0o600);
}
