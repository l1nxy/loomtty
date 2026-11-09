# KCP/UDP transport for remote attach — design

Status: implemented on branch `feat/kcp-transport` (steps 1–10 of §13);
deviations and decisions on the open questions are recorded in §15.

## 1. Motivation

Remote attach today carries the loomtty byte stream over
`ssh -W localhost:<remote port>` (see `crates/loom/src/connection.rs`,
`SshTunnel`). On a long, lossy path that is a poor fit for an interactive
terminal:

Measured with a standalone prototype (16 B "key" every 50 ms, 1 KB reply,
n = 1200 per run, ~180 ms RTT, 3–6 % packet loss, times in ms):

| transport                                   | p50     | p90  | p99      | > 250 ms |
| ------------------------------------------- | ------- | ---- | -------- | -------- |
| TCP via `ssh -W` (loomtty today)            | 229–238 | ~505 | 700–1800 | 28–40 %  |
| TCP direct (no ssh)                         | 180     | 431  | 566      | 27 %     |
| KCP, `nodelay(1, 10, 2, 1)`                 | 180     | 366  | ~640     | 27 %     |
| KCP + every datagram re-sent after 15 ms    | 179     | 195  | 360–410  | 2–3 %    |

With a background server stream of 1.5 KB every 33 ms (~45 KB/s, a TUI
streaming output) the `ssh -W` run collapsed (p50 ≈ 19 s: a single TCP flow
cannot sustain that rate at this loss, so the sender's buffers bloat); plain
KCP stayed at p50 ≈ 342 ms; KCP duplicating *every* datagram congested itself
(p99 ≈ 2.4 s).

Lessons that drive this design:

1. KCP in nodelay mode fixes the tail that TCP's loss recovery creates.
2. Duplicate only **small, latency-critical** datagrams (keys, acks, small
   frames), never bulk.
3. The server must not let a slow link build an unbounded queue: when the
   transport backs up it must coalesce damage instead of queueing stale
   frames.
4. `ssh -W` itself costs ~50 ms per round trip on Windows, so taking it off
   the data path is worth it on its own.

## 2. Goals and non-goals

Goals

- mosh-style split: **SSH remains the trust and bootstrap channel**; terminal
  data moves to an encrypted, authenticated UDP flow carrying KCP.
- No inbound firewall rule required on either host when the two hosts can
  reach each other directly (same LAN, public addresses, or an overlay VPN):
  both ends send first ("punch") so stateful host firewalls admit the peer.
- Transparent fallback to the SSH stream when UDP does not come up.
- Bounded server-side buffering for slow-but-alive clients, on every
  transport, with coalescing instead of disconnects.
- Off by default on the server; zero behaviour change for existing users.
- An isolation hook (pipe-name override) so a second server can run next to a
  user's production server for review and benchmarking.

Non-goals (v1)

- NAT traversal beyond "the client can reach the server's UDP port after
  punching" (no STUN/relay). A client behind NAT works when the server is
  reachable; two hosts both behind NAT without a VPN fall back to SSH.
- IPv6 data path (bootstrap is unaffected; v1 uses IPv4 UDP only, see §14).
- Migrating a live loomtty protocol stream between transports. A transport
  switch is always a reconnect (new `ClientHello`, full sync) — the client
  already handles that path.
- Changing the local (pipe / unix socket) or web gateway transports.

## 3. Current architecture (what we build on)

- Server accept loop: `crates/loom-server/src/daemon/mod.rs`,
  `run_daemon_loop`. The optional remote listener (`bind_remote_listener`)
  binds **127.0.0.1:`[remote] port`** with no authentication; reachability is
  provided by `ssh -W`. Every accepted stream is handed to
  `connection::handle_client(reader, writer, …)`, which is generic over
  `AsyncRead + AsyncWrite` (the web gateway already adapts a WebSocket into
  this shape in `daemon/web.rs`, `ws_handler` → `AxumWsStream`).
- Handshake: `loom-protocol/src/codec/handshake.rs`. The client speaks first:
  `ClientHello` begins with the 4-byte magic `LOOM`; the server answers with
  an 8-byte `ServerHello`. Frames after that are `[u8 tag][u32 LE len][payload]`
  (`codec/frame.rs`).
- Client: `connect_remote` spawns `ssh -p <ssh_port> -W localhost:<port> -- <host>`
  and runs `run_protocol_io` over the child's stdio. Disconnects are
  classified (`classify_disconnect`) and drive the existing reconnect state
  machine in `loom-app/src/app/mod.rs` (`mark_disconnected_for_reconnect`,
  10 attempts with backoff; permanent reasons stop immediately).
- Server per-client output path (details in §8): tick loop
  (`daemon/tick.rs`) → `ClientState.tx` (`mpsc::channel::<Bytes>(256)`) →
  writer task in `handle_client` → socket.

## 4. Overview

```
client                                   server (loomtty-server)
──────                                   ───────────────────────
ssh -W localhost:<port> ─── TCP ───────▶ remote listener (127.0.0.1)
  │  UpgradeRequest(candidates)  ───────▶  hub.create_session()
  │  ◀───── UpgradeReply(sid, key, udp port, params)
  │
UDP socket ◀═══ PING/PONG punch ═══════▶ UDP hub socket (one per server)
  │  (both sides send first)
  │  Select('K') ──── TCP ─────────────▶  spawn handle_client on KCP stream
  │  close ssh                              drop TCP stream
  │
run_protocol_io  ◀══ sealed KCP ═══════▶ handle_client (unchanged)
```

If the server has KCP disabled the reply says so and the same SSH stream
continues with the normal `ClientHello` — one extra round trip, no new ssh
process. If punching does not complete in time the client sends `Select('S')`
and continues on the SSH stream.

## 5. Wire protocol

All integers are little-endian, matching the rest of `loom-protocol`.

### 5.1 Bootstrap over the SSH stream

The server's remote listener reads the first 4 bytes of every accepted TCP
connection:

- `LOOM` → existing path: the 4 bytes are chained in front of the stream and
  `handle_client` runs unchanged.
- `LKCP` → upgrade request (below).
- anything else → close (as today: bad magic).

Only the **remote TCP listener** accepts `LKCP`; the local pipe / unix socket
and the web gateway do not (they have no use for it and should not grow
attack surface).

**UpgradeRequest** (client → server)

| field             | size | notes                                             |
| ----------------- | ---- | ------------------------------------------------- |
| magic             | 4    | `LKCP`                                            |
| version           | 1    | `1`                                               |
| body_len          | 2    | u16, ≤ 512; lets a server skip a body it does not understand |
| flags             | 1    | reserved, 0                                       |
| n_candidates      | 1    | ≤ 4                                               |
| candidates        | 7·n  | `family u8 (4)`, `ipv4 [4]`, `port u16`           |

`candidates` are the client's UDP endpoints the server should punch toward
(normally exactly one; §6.2).

**UpgradeReply** (server → client)

| field             | size | notes                                            |
| ----------------- | ---- | ------------------------------------------------ |
| magic             | 4    | `LKCP`                                           |
| version           | 1    | `1`                                              |
| status            | 1    | 0 OK, 1 DISABLED, 2 BUSY (session cap), 3 UNSUPPORTED_VERSION, 4 ERROR |
| body_len          | 2    | u16; 0 unless status = OK                        |
| session_id        | 8    | u64, random                                      |
| key               | 32   | ChaCha20-Poly1305 key, random                    |
| udp_port          | 2    | server hub port                                  |
| dup_delay_ms      | 2    | 0 = duplication off                              |
| dup_max_bytes     | 2    | plaintext size limit for duplication             |
| keepalive_ms      | 2    | idle keepalive interval (default 1000)           |
| dead_after_ms     | 4    | liveness timeout (default 15000)                 |

The server is authoritative for session parameters; both ends use the values
in the reply.

For any status other than OK the server immediately continues on the same
stream by reading a `ClientHello` (`handle_client` with no prefix). An
UNSUPPORTED_VERSION reply is possible because `body_len` lets the server skip
the body.

**Select** (client → server, only after status OK): one byte.

- `K` (0x4B): UDP path established, the loomtty protocol runs over KCP. The
  client then closes the SSH stream; the server stops reading it.
- `S` (0x53): stay on this stream. The normal `ClientHello` follows on the
  same SSH stream and the server discards the pending UDP session.

The server waits for Select at most `HANDSHAKE_GRACE` (30 s, the constant the
client already uses for the hello); on timeout it discards the pending
session and closes the stream.

**Old server / new client.** A pre-KCP server reads `LKCP` as a bad
`ClientHello` magic and closes the stream. The client treats "EOF before
UpgradeReply" in `auto` mode as *legacy server*: it shuts that tunnel down,
spawns a fresh plain `ssh -W` and remembers the host as non-KCP for the
negative-cache period (§9.3). Client and server are expected to be the same
build (pre-release wire policy), so this is a one-time cost, not a hot path.

Such a server also cannot decode `ClientMessage::FlowAck` (§8.4) and would
drop the client on it, so the client sends `FlowAck` only to a server that
has answered an upgrade request (any status, including `DISABLED`/`BUSY`)
in this process, or over KCP. With `transport = "ssh"`, or a host that has
never answered, the SSH path runs without the window (as before this
branch); EOF before an `UpgradeReply` clears the remembered capability.

### 5.2 Datagram format

Every UDP datagram in either direction is sealed. There are no plaintext
packet types, not even for punching.

```
offset  size  field
0       1     version       = 1
1       8     session_id    u64, from UpgradeReply
9       8     packet_number u64, per direction, starts at 1, +1 per sealed datagram
17      n     ciphertext    ChaCha20-Poly1305(plaintext)
17+n    16    tag
```

- **AEAD**: ChaCha20-Poly1305 (RFC 8439), one 256-bit key per session.
- **Nonce** (96 bit) = `direction u32` ‖ `packet_number u64`, where direction
  is 1 for client→server and 2 for server→client. The same key serves both
  directions; distinct direction labels guarantee nonces never collide
  between them and make a reflected datagram fail authentication.
- **AAD** = header bytes 0..17 (version, session id, packet number).
- **Plaintext** = `kind u8` ‖ body. Putting the kind inside the ciphertext
  keeps packet types invisible to observers (sizes still leak, §11).

| kind | name  | body                                                        |
| ---- | ----- | ----------------------------------------------------------- |
| 1    | DATA  | one KCP output buffer (one or more KCP segments)            |
| 2    | PING  | `send_time_us u64`, `flags u8` (bit0 = punch)               |
| 3    | PONG  | echoed `send_time_us u64`                                   |
| 4    | CLOSE | `reason u8` (0 normal, 1 server shutdown, 2 error)          |

Sizes: overhead = 17 header + 1 kind + 16 tag = 34 bytes. The datagram limit
is 1200 bytes (safe under common path MTUs including VPN encapsulation), so
the KCP MTU is **1166**.

Packet numbers never wrap in practice; a sender that reaches 2^62 closes the
session.

### 5.3 Receive path and replay protection

For each datagram:

1. Length ≥ 34 and version = 1, else drop.
2. Look up `session_id` (server: hub table; client: its single session).
   Unknown → drop. No response is ever sent to a datagram that fails a check.
3. Replay pre-check against the receive window (cheap, before crypto).
4. Open with the session key and the receive-direction nonce. Failure → drop
   (count it; log at debug, rate-limited).
5. Commit the packet number to the window.

**Replay window**: highest accepted packet number `max_pn` plus a 1024-bit
bitmap. Accept `pn > max_pn` (shift the window) or
`max_pn − 1024 < pn ≤ max_pn` with its bit clear. Everything else is dropped.
1024 packets comfortably covers reordering plus the duplication delay at
terminal data rates. A KCP retransmission is a *new* datagram with a new
packet number, so dropping a stale duplicate never loses data.

Duplicated datagrams (§6.5) are byte-identical copies, including the packet
number, so the window discards the second copy before it reaches KCP.

## 6. Session lifecycle

### 6.1 Server: the UDP hub

One UDP socket per server process (`UdpHub`), created at startup when
`[remote] enabled` and `[remote.kcp] enabled` are both true. Binding failure
disables KCP only (logged), exactly as `bind_remote_listener` failures
disable only the remote listener today.

The hub owns a table `session_id → SessionHandle`. A receive task reads
datagrams, performs §5.3 steps 1–2, and forwards the datagram to that
session's driver task over a bounded channel (64 datagrams); a full channel
drops the datagram (to KCP that is just loss). Crypto runs in the session
task so one busy session cannot stall the hub.

Limits: at most 16 sessions in total and 4 *pending* (bootstrapped but not
yet selected); requests beyond that get `BUSY`. A pending session expires
after `HANDSHAKE_GRACE`.

### 6.2 Client: endpoint and candidates

Before sending the UpgradeRequest the client determines:

- **Server UDP address.** The SSH target is often an alias, so the client asks
  ssh for the effective host name: `ssh -G -p <ssh_port> -- <host>`, field
  `hostname`. This runs locally (no network) and honours `~/.ssh/config`. The
  name is resolved with `tokio::net::lookup_host`; IPv4 results are kept. A
  per-host `udp_host` setting (§10) overrides this for setups where the SSH
  name is not UDP-reachable (jump hosts, `ProxyCommand`). `ssh -G` runs in
  parallel with spawning the tunnel, so it adds no latency.
- **Local endpoint.** One UDP socket bound to `0.0.0.0:0` (unconnected, so it
  can accept a roaming peer). The address to advertise is learned by
  `connect()`ing a throwaway UDP socket toward the server address and reading
  `local_addr()` (no packet is sent); the advertised candidate is that IP
  plus the bound port.

If no IPv4 server address can be found, `auto` skips the upgrade entirely and
behaves like `ssh`.

### 6.3 Punching

After UpgradeReply(OK):

- **Server** sends a sealed `PING{punch}` to each client candidate every
  100 ms until the first authenticated datagram arrives from the client, or
  `HANDSHAKE_GRACE` expires. These outbound packets create the state that
  lets a stateful host firewall on the server admit the client's packets.
- **Client** sends a sealed `PING{punch}` to every server address at the hub
  port every 100 ms. This creates the matching state in the client's
  firewall/NAT.
- The server answers every authenticated `PING` with a `PONG` to the source
  address, and on the first authenticated datagram binds the session's peer
  address to that source (this also handles a client behind NAT: the
  advertised private address is useless but the observed source works).
- The client considers the path **established** when it receives an
  authenticated `PONG` — proof of a full round trip. It then sends `Select('K')`.

Early server punches may reach the client before the client has read the
UpgradeReply; the client drops them (it cannot authenticate them yet) and the
next ones succeed. Punching uses the session key from the first packet, so
nothing about the session is visible on the wire.

Client punch timeout: `[remote] kcp_punch_timeout_ms` (default 3000). On
timeout: `auto` → `Select('S')`, continue on SSH; `kcp` (forced) → fail with a
permanent `TransportUnavailable` reason.

**Windows note.** A `send_to` toward an unreachable candidate can make a later
`recv_from` fail with `WSAECONNRESET` (ICMP port unreachable). Both the hub
and the client socket must disable this with `SIO_UDP_CONNRESET = FALSE`
(`WSAIoctl`), and the receive loops must additionally treat
`ConnectionReset` as "continue", never as fatal.

### 6.4 Steady state: the KCP driver

One driver task per session (same code on both sides, parameterised by
direction) owns:

- the `kcp::Kcp` instance, in **stream mode** (`Kcp::new_stream`) because the
  loomtty protocol is a byte stream whose frames reach 16 MiB,
- the sealer (send key/nonce state) and opener (replay window),
- the duplication scheduler,
- an app-side pipe: one end of a `tokio::io::duplex(64 KiB)`; the other end is
  split and handed to `handle_client` (server) or `run_protocol_io` (client).
  Neither of those functions changes.

Loop (`tokio::select!`):

- datagram in → open → by kind: `DATA` → `kcp.input`; `PING` → reply `PONG`;
  `PONG` → RTT sample; `CLOSE` → end session. After a batch: drain
  `kcp.recv` into the app pipe (only as much as the pipe accepts), then
  `kcp.flush()` so acks leave promptly.
- app bytes out → **only while `kcp.wait_snd() < KCP_SEND_HIGH_WATER`**
  (§8.3): read from the pipe, `kcp.send`, `kcp.flush()` immediately (nodelay:
  keystrokes and small frames must not wait for the next update tick).
- timer → `kcp.update(now_ms)`; send due duplicates; send keepalive; check
  liveness. The next wake-up is the minimum of `kcp.check(now)`, the next due
  duplicate, the next keepalive and the liveness deadline.

KCP's output callback writes into a scratch buffer; the driver seals each
output buffer as one `DATA` datagram and sends it.

### 6.5 KCP parameters

| parameter        | value              | why                                                   |
| ---------------- | ------------------ | ----------------------------------------------------- |
| mode             | stream             | byte stream, frames larger than KCP's message limit   |
| nodelay          | `(true, 10, 2, true)` | nodelay RTO, 10 ms interval, fast resend after 2 dup acks, no congestion window — the measured configuration |
| snd_wnd / rcv_wnd | 128 / 256         | in-flight cap ≈ 150 KB (≈ 0.8 MB/s at 180 ms RTT); see §8.3 |
| mtu              | 1166               | 1200-byte datagrams minus 34 bytes sealing overhead   |
| dead_link        | 1000               | effectively off; liveness is ours (§6.7), not KCP's   |
| conv             | low 32 bits of session id | KCP needs one; it carries no security meaning |

**Timer resolution.** On Windows the default timer granularity (~15.6 ms)
would stretch the 10 ms KCP interval and the 15 ms duplication delay. While
at least one KCP session is active, the process holds `timeBeginPeriod(1)`
(released with `timeEndPeriod(1)` when the last session ends). The prototype
did the same. Keystrokes and received datagrams are processed immediately
regardless; this only affects retransmission and duplicate timing.

### 6.6 Selective duplication

A datagram is sent a second time, `dup_delay_ms` (default 15 ms) after the
first, when **all** of these hold:

- `dup_delay_ms > 0`,
- plaintext length ≤ `dup_max_bytes` (default 300) — keys, acks, cursor-only
  and small cell deltas, PING/PONG, CLOSE,
- the duplication token bucket has budget: 16 KiB/s sustained, 4 KiB burst,
  per session per direction — so a stream of small datagrams during bulk
  output (e.g. ack trains) cannot turn duplication into self-congestion,
- the session is not backlogged (`kcp.wait_snd() < KCP_SEND_HIGH_WATER / 2`);
  when bulk data is queued, retransmission is KCP's job, not duplication's.

The copy is the identical sealed datagram (same packet number), sent to the
current peer address. The delay de-correlates the copy from a loss burst
while costing far less than a KCP retransmission (RTO ≥ RTT).

### 6.7 Liveness, keepalive and teardown

- **Keepalive**: an endpoint that has sent nothing for `keepalive_ms`
  (default 1000) sends `PING`; the peer answers with `PONG`. This keeps
  firewall/NAT state alive in both directions and supplies RTT samples for
  logs and future rate control.
- **Dead**: no authenticated datagram for `dead_after_ms` (default 15000).
  - Client: the app pipe is closed with an error → `run_protocol_io` ends →
    `DisconnectReason::Timeout` (non-permanent) → the existing reconnect loop
    bootstraps again over SSH with a new session and key, and the server
    sends a full sync as on any reconnect.
  - Server: the driver closes its app pipe → `handle_client` sees EOF →
    `cleanup_client`. Sessions (shells) are unaffected.
- **Normal close**: when `handle_client` returns (detach, `RemoveClient`) or
  `run_protocol_io` ends (client exit/cancel), the driver flushes pending KCP
  data for up to 2 s, sends `CLOSE` three times 20 ms apart (each a fresh
  sealed datagram, so the replay window does not discard the repeats), and
  removes the session.
- **Server shutdown**: `graceful_shutdown` already queues `ServerShutdown` to
  every client; the hub then closes all sessions with `CLOSE{1}` after a
  flush of two measured round trips plus 100 ms (300 ms to 1 s). A receiver
  that gets `CLOSE` still hands the stream data it already reassembled (for
  example that final `ServerShutdown`) to the application, for up to 1 s,
  before closing its pipe.
- **Roaming**: an authenticated datagram whose packet number is greater than
  every packet number seen so far, arriving from a new source address,
  moves the session's peer address there (mosh semantics). Replays and
  in-window reordered packets never move it.

The SSH tunnel is closed once `K` is selected. Keeping it open would buy
nothing in v1 (it carries no data) and would tie the UDP session to a TCP
connection that is exactly what fails first on a bad path; a later version
could keep it as a control channel for in-place re-keying or migration.

## 7. Fallback and reconnect

| situation                                     | `auto`                                            | `kcp`                          | `ssh` |
| --------------------------------------------- | ------------------------------------------------- | ------------------------------ | ----- |
| server KCP disabled / BUSY                    | continue on SSH stream (1 extra RTT)              | permanent error                | n/a   |
| pre-KCP server (EOF before reply)             | respawn plain ssh; negative-cache host            | permanent error                | n/a   |
| no IPv4 address for the host                  | plain ssh (no upgrade request)                    | permanent error                | n/a   |
| punch timeout                                 | `Select('S')`, continue on SSH; negative-cache    | permanent error                | n/a   |
| KCP session dies mid-session                  | reconnect via the existing loop; tries KCP again unless negative-cached | reconnect loop | n/a |

**Negative cache**: process-wide `host → until` map; a host that fell back is
attempted over plain SSH for 10 minutes, so a host whose UDP is blocked does
not pay the punch timeout on every reconnect.

**Permanent errors in forced mode** use a new
`DisconnectReason::TransportUnavailable(String)` whose `is_permanent()` is
true, so the user sees a banner instead of ten doomed retries.

Probing and session queries (`probe_remote`, `query_remote_sessions`) stay on
plain SSH: they are short-lived control connections.

## 8. Backpressure and coalescing

### 8.1 Current behaviour (as found on `dev`)

Per client the server has `ClientState.tx: mpsc::Sender<Bytes>` created in
`handle_client` as `mpsc::channel::<Bytes>(256)` — bounded by **frame count**,
not bytes; a single frame can be up to `MAX_DATA_FRAME_LEN` (16 MiB).

The writer task in `handle_client` loops `rx.recv()`, `write_all`s each frame
into a `BufWriter` and flushes once per drained batch. For a remote client the
socket is a loopback TCP connection to sshd, so writes succeed until sshd's
channel window and the kernel socket buffers on the WAN side are full
(megabytes). loomtty itself sees no backpressure until then — this is where
the 19 s p50 in the measurements comes from.

Producers all use `try_send` (never block under the server lock):

- `tick.rs`, Phase 2 send loop: on success `send_failures = 0` and, for
  `FullPaneSync`, the client's `history_sent` watermark advances. On failure
  `send_failures += 1`; at **100 consecutive failures the client is
  disconnected** ("disconnecting slow client"). A failed **FullPaneSync**
  re-marks the pane full (`mark_full` / `mark_full_with_scrollback_replace`)
  and sets `frame_pending`, so it is retried next frame. A failed
  **CellDelta** is simply dropped: its damage was already removed with
  `acc.take()` in Phase 1 and is not re-merged — **the client keeps stale
  cells for those lines** until something else repaints them. This is a
  latent bug today (the channel rarely fills because OS/ssh buffers absorb
  everything first); with a bounded transport it would trigger routinely.
- `server/mod.rs`: `send_to_client`, `broadcast_to_session` and
  `dispatch_responses(SendFullPaneSync)` log a warning and drop the frame on
  failure (a lost `LayoutUpdate` or `FullPaneSync` desynchronises the client).
- `tick.rs` clipboard (OSC 52), pane-closed/layout broadcasts and
  `run-command --wait` replies: failure ignored or logged.
- `connection.rs`: `ServerShutdown` via `try_send`; the initial state sync in
  `handle_client` uses `tx.send().await` (may wait).
- `switch_client_session_affinity` resets `send_failures`.

There is no byte accounting, no notion of "client is congested" in the tick
loop, and no end-to-end acknowledgement of delivered bytes (the client's
`ClientMessage::Ack { generation }` is sent per applied data frame via
`send_lossy`, carries a per-pane generation, and the server only stores it in
`last_acked_generation`).

### 8.2 New server rules (all transports)

Add to `ClientState`:

- `queued: Arc<AtomicUsize>` — bytes accepted into `tx` but not yet flushed
  to the transport by the writer task.
- `written: Arc<AtomicU64>` — total bytes the writer has flushed (progress
  counter), plus `stalled_since: Option<Instant>` maintained by the tick.

Rules:

1. **Tracked enqueue.** All producers go through one helper,
   `ClientState::try_send_frame(&self, Bytes) -> Result<(), Bytes>`, which
   increments `queued` on success. The writer decrements `queued` by the batch
   size after each successful `flush()` and adds it to `written`.
2. **Congestion.** `is_congested()` ⇔ `queued > DATA_HIGH_WATER` (64 KiB) or
   `tx.capacity() < CONTROL_RESERVE` (32 permits).
3. **Coalesce, don't queue.** In Phase 1 of the tick loop, a congested client's
   damage is **not taken**: it stays in its `DamageAccumulator`, which already
   coalesces (`merge_ranges`, `mark_full`). No frame is built for it, and it
   does not set `frame_pending` (no polling).
4. **Event-driven resume.** When the writer brings `queued` from above
   `DATA_HIGH_WATER` to below `DATA_LOW_WATER` (16 KiB) it calls
   `input_notify.notify_one()`. The next tick sends one frame with the
   *latest* state of everything that changed meanwhile.
5. **Never lose damage.** A failed CellDelta `try_send` re-merges the frame's
   regions into the client's accumulator (the regions are kept alongside the
   encoded buffer in `EncodedFrame`) and sets `cursor_dirty`; a failed
   FullPaneSync re-marks full as today; a failed
   `dispatch_responses(SendFullPaneSync)` re-marks the pane full instead of
   dropping the sync. Control messages keep the `CONTROL_RESERVE` headroom, so
   they fail only if a client is not draining at all.
6. **Disconnect only on stall, not on slowness.** Replace "100 consecutive
   `try_send` failures" with: if `queued > 0` and `written` has not advanced
   for `STALL_TIMEOUT` (60 s), disconnect. A slow but alive client is
   coalesced indefinitely; a dead one is reaped. `send_failures` remains as a
   diagnostic counter.

### 8.3 KCP coupling

The KCP driver reads from the app pipe only while
`kcp.wait_snd() < KCP_SEND_HIGH_WATER`, with `KCP_SEND_HIGH_WATER = snd_wnd`
(128 segments). Since `nc = true`, KCP moves queued segments into flight as
soon as the window allows, so this keeps KCP's *unsent* queue near zero and
bounds in-flight data to one window. When the link is slow:
KCP window full → driver stops reading → 64 KiB duplex fills → the writer's
`write_all` blocks → `queued` exceeds `DATA_HIGH_WATER` → the tick coalesces.
Worst-case data between the terminal state and the wire is therefore
≈ 64 KiB (`tx`) + 64 KiB (duplex) + one KCP window, and it is all *recent*:
nothing older than the moment the pipeline last drained.

### 8.4 SSH path, and end-to-end flow control (phase 2)

§8.2 alone helps the SSH path only once sshd stops reading, i.e. after its
channel window and kernel buffers are full, which is far too late. The fix
that helps every remote transport is end-to-end flow control:

- New `ClientMessage::FlowAck { received: u64 }`: cumulative bytes of server
  frames received, sent by the client **IO thread** (not the UI thread) every
  16 KiB received or 50 ms after the last unacknowledged byte.
- Server: `unacked = written − received`; `is_congested()` additionally
  becomes true when `unacked > FLOW_WINDOW` (start with 128 KiB; later sized
  from RTT samples).
- Clients that never send `FlowAck` (the web client until it is updated,
  older builds) are not flow-controlled: the rule activates per client on the
  first `FlowAck` it receives.
- The client only sends `FlowAck` to servers known to decode it (§5.1, "Old
  server / new client"): servers that predate the message drop the
  connection on an unknown variant.

This is a wire change (new message variant). The wire version is pre-release
and unfrozen, so no version ladder is needed. It is scheduled as a separate
step (§13, step 9) after the KCP path works, so its effect can be measured on
its own.

## 9. Client behaviour summary

1. Resolve the transport: CLI `--transport` > `[[remote.hosts]] transport` >
   `[remote] transport` > `auto`. `auto` with a negative-cached host → `ssh`.
2. Spawn the SSH tunnel; in parallel run `ssh -G` and bind the UDP endpoint.
3. Send UpgradeRequest; read UpgradeReply (bounded by `HANDSHAKE_GRACE`).
4. Punch until established or `kcp_punch_timeout_ms`.
5. `K`: close the tunnel, run `run_protocol_io` over the KCP pipe.
   `S`/DISABLED/BUSY: run `run_protocol_io` over the tunnel's stdio as today.
6. Log the chosen transport and the time to establish; RTT from PING/PONG is
   logged periodically (every 60 s) with datagram, duplicate and drop
   counters.

## 10. Configuration

Server side (on the host running `loomtty-server`):

```toml
[remote]
enabled = true
port = 7890

[remote.kcp]
enabled = false        # opt-in; nothing listens on UDP unless true
bind = ""              # "" = 0.0.0.0; set to one interface address
                       # (e.g. a VPN address) to limit exposure
udp_port = 0           # 0 = OS-assigned at server start; set a fixed port
                       # only if you want to add a firewall rule for it
dup_delay_ms = 15      # 0 disables duplication
dup_max_bytes = 300    # only datagrams up to this plaintext size are duplicated
```

Client side:

```toml
[remote]
transport = "auto"            # "auto" | "kcp" | "ssh" — default for all hosts
kcp_punch_timeout_ms = 3000

[[remote.hosts]]
name = "devbox"
host = "user@devbox.example.com"
port = 7890
ssh_port = 22
transport = "auto"            # optional per-host override
udp_host = ""                 # optional: address to send UDP to, if the SSH
                              # name is not reachable over UDP
```

CLI: `loomtty remote <host> [session] --transport auto|kcp|ssh`.

Validation (garde, `loom-config/src/schema.rs`): `bind` empty or a parseable
IPv4 address; `dup_delay_ms ≤ 200`; `dup_max_bytes ≤ 1166`;
`kcp_punch_timeout_ms` in 500..=30000; `transport` one of the three values;
`udp_host` empty or a host name / IP literal without whitespace (it is never
passed to a shell or to ssh). `RemoteHostConfig` fields are added with serde
defaults so existing config files keep parsing. Keepalive (1000 ms) and dead
timeout (15 s) are constants in v1, carried in the UpgradeReply so they can
become configurable without a wire change.

Defaults are safe: with `[remote.kcp] enabled = false` (the default) the
server opens no UDP socket and answers upgrade requests with DISABLED.

## 11. Security analysis

**Trust anchor.** The session key is 256 bits from the OS CSPRNG
(`getrandom`), generated per session, sent only inside the SSH channel
(confidential, and the server end authenticated by the SSH host key), never
logged, and zeroized on drop. Reconnects always create a new session and key;
there is no resumption with an old key, so packet numbers never repeat under
a key.

**Who can obtain a session.** Anyone who can open a connection to the
loopback remote listener: any user who can SSH to the host, and any local
user on the server host. This is **unchanged from today** — the loopback
listener has no authentication, and such a user can already attach to every
session over TCP. KCP does not widen access; it inherits the existing
property. (Authenticating the loopback listener is a separate, pre-existing
issue; see §14.)

**On-path attacker on the UDP path** (can read, drop, delay, inject, replay):

- cannot read terminal data or keystrokes (ChaCha20-Poly1305 confidentiality);
- cannot inject or modify data: every datagram is authenticated, including
  header fields via AAD; forgeries are dropped without a response;
- cannot replay: per-direction packet numbers + 1024-entry window; reflecting
  a server datagram back to the server fails because the nonce direction
  differs;
- can drop or delay traffic (denial of service), as with TCP/SSH;
- can redirect the session by racing a copy of a genuine, newest datagram
  from another address (roaming rule). This yields only a relay position —
  still no plaintext, no injection — i.e. the same capability as dropping;
  mosh has the same property;
- learns traffic metadata: packet timing and sizes. Keystrokes are
  recognisable as small periodic datagrams (and duplication makes them
  slightly more distinctive). Recent OpenSSH clients obscure keystroke timing
  with chaff on the SSH path; the UDP path does not. This is a known
  trade-off of the faster path; padding/chaff can be added later (§14).

**Off-path attacker / scanners**: the hub never answers an unauthenticated
datagram, so it cannot be fingerprinted by probing, used for amplification,
or made to allocate state. Unknown session ids are dropped after a table
lookup, before any crypto. A flood with a *valid* session id (observed on
path) costs one Poly1305 verification per datagram and is bounded by the
per-session channel (excess is dropped as loss).

**Reflection via bootstrap**: a user with listener access can make the server
send punch datagrams to arbitrary IPv4 endpoints: ≤ 4 candidates × 10 small
datagrams/s for ≤ 30 s, ≤ 4 pending sessions. Low volume, and only available
to users who already have shell-level access to the server.

**Local user on the server host**: can send datagrams to the hub like any
remote attacker (same analysis). Cannot read the key: it exists only in the
server process memory and inside the SSH stream on loopback, which other
non-privileged users cannot observe.

**Resource exhaustion**: ≤ 16 sessions, ≤ 4 pending, bounded per-session
channels, bounded app pipes and KCP windows (§8.3), pending sessions expire.

**Exposure**: with `bind = ""` the UDP socket listens on all IPv4 interfaces
(it must accept the client's real source address). Users can restrict it to
one interface with `bind`. Because nothing is answered without a valid key,
exposure is limited to the crypto/parsing code. On Windows, binding a
socket on all interfaces may trigger the firewall's "allow access" prompt;
whether dismissing it blocks the punched flow must be checked in the review
environment (§12.4).

## 12. Testing

### 12.1 Unit tests

`crates/loom-kcp`:

- seal/open round trip; flipping any bit of header, ciphertext or tag →
  rejected; wrong key → rejected; a client→server datagram fed to the client
  opener (direction swap) → rejected.
- replay window: in-order, out-of-order within window, duplicate, too old,
  large forward jump, window shift across word boundaries.
- bootstrap codec: request/reply/select round trips; truncated input;
  candidate count > 4; `body_len` > 512; unknown version →
  UNSUPPORTED_VERSION with the body skipped and the stream still usable.
- duplication policy: ≤ `dup_max_bytes` duplicated exactly once after the
  delay; larger never; token bucket exhaustion; no duplication while
  backlogged; `dup_delay_ms = 0` disables.
- driver (with an in-memory datagram sink and `tokio::time::pause`):
  app writes stop being read once `wait_snd` reaches the high water and resume
  after acks; keepalive sent after `keepalive_ms` idle; no datagrams for
  `dead_after_ms` → app pipe closed with an error; CLOSE ends the session.
- roaming: newest authenticated datagram from a new address moves the peer;
  a replayed or reordered one does not; unauthenticated datagrams never do.

`crates/loom-server`:

- remote-stream branch: `LOOM` prefix reaches `handle_client` unchanged (reuse
  the duplex-based tests in `daemon/server/tests.rs`); `LKCP` with KCP disabled
  → DISABLED reply, then a normal `ClientHello` on the same stream works;
  BUSY when the pending cap is reached; Select timeout discards the session.
- backpressure: with `queued` above high water, Phase 1 leaves damage in the
  accumulator; after the writer drains below low water a single frame carries
  the merged damage; no disconnect while `written` advances; disconnect after
  `STALL_TIMEOUT` without progress (paused time).
- regression for the current bug: a CellDelta whose `try_send` fails has its
  regions re-merged and is repainted on the next frame.

`crates/loom-protocol`: `server_pipe_name()` / `runtime_dir()` honour
`LOOM_PIPE_NAME` / `LOOM_RUNTIME_DIR` (prefixing, empty value ignored).

`crates/loom-config`: defaults (`kcp.enabled = false`, `transport = "auto"`),
validation bounds, old configs without the new fields still parse.

`crates/loom`: `ssh -G` output parsing (`hostname`, IPv6/IPv4 literals,
missing field); transport resolution precedence; forced-KCP failure is
permanent; negative cache expiry.

### 12.2 In-process integration test: lossy relay

`crates/loom-server` test (it needs `handle_client` and a real `Server`), plus a
transport-only variant in `crates/loom-kcp`:

- **Relay**: two UDP sockets on 127.0.0.1 forwarding client↔hub with a seeded
  RNG: 5 % independent loss plus occasional 3-packet loss bursts, 40 ms ± 10 ms
  one-way delay, rare reordering. The client advertises the relay's
  client-facing address as its candidate and uses the relay's hub-facing
  address as the server address (test hooks on the candidate lists), so every
  datagram crosses the relay.
- **Bootstrap**: a `tokio::io::duplex` pair stands in for the SSH stream and is
  served by the real remote-stream handler, so upgrade, punching, Select and
  session spawn are exercised end to end — only `ssh` itself is absent.
- **Key echo**: transport variant — an echo task on the server pipe replies
  1 KB per 16 B key; 300 keys at 20 ms; a background task streams 1.5 KB every
  33 ms. Server variant — `Input` keys to a pane, measured until a frame's
  `received_ack` covers the key's `input_seq`, with a pane producing ~45 KB/s
  of output in the background.
- **Assertions** (generous, to be robust on loaded CI): all keys answered;
  p99 < 1 s and max < 2 s at 80 ms base RTT (TCP-style collapse and
  buffer bloat produce multi-second values, so the bound still separates
  "works" from "regressed"); the server's `queued` for the client never
  exceeds `DATA_HIGH_WATER` + one frame after the initial sync; the client is
  never disconnected. Reported (not asserted) to the test log: percentiles
  with duplication on vs off.

### 12.3 Benchmark tool

`crates/loom/examples/remote_echo.rs`: connects with the real client code
(`connect_remote` with a chosen transport), attaches to a dedicated session,
sends one printable key + Backspace every 50 ms (n = 1200), and records the
time until a frame's `received_ack` / `echo_ack` covers each key. Optional
`--background` runs a command in the pane that prints ~45 KB/s. Prints
p50/p90/p99/max and the share above 250 ms, matching the prototype's report
so results are directly comparable.

### 12.4 Review environment

The change must be reviewable against a real long-haul path without touching
a user's running server. On the server host:

1. Build the branch (release).
2. Write a separate config file with `[remote] enabled = true`, a **port not
   used by any existing server**, and `[remote.kcp] enabled = true`
   (`udp_port = 0`).
3. Start the built `loomtty-server` with `LOOM_CONFIG_FILE`, `LOOM_STATE_DIR`,
   `LOOM_RUNTIME_DIR` (separate `server.log`, shell-integration dir) and
   `LOOM_PIPE_NAME` all pointing at review-only values. On Windows, start it
   in the interactive desktop session (the tray needs a desktop) or pass
   `--headless`, using a launcher that outlives the shell that started it.
4. Check the existing server still owns its pipe and port and its log shows
   nothing from the review instance.

On the client host, run the review build of `loomtty` (or the `remote_echo`
example) with its own `LOOM_CONFIG_FILE` / `LOOM_STATE_DIR` / `LOOM_PIPE_NAME`
so it can neither attach to nor spawn the user's local server:
`--transport ssh`, `--transport kcp` and `--transport auto`, each idle and
with `--background`. Tear down with
`LOOM_PIPE_NAME=<review pipe> loomtty kill-server` on the server host.

Acceptance on a path comparable to §1 (~180 ms RTT, 3–6 % loss), KCP with
duplication: idle p90 < 250 ms and < 5 % of keys above 250 ms; with the
background stream p50 < 400 ms, no disconnect, no growing lag; the
`--transport ssh` run must be no worse than `dev`; `auto` against a server
with KCP disabled must connect over SSH with one extra round trip.

## 13. Implementation plan

Each step is one commit (or a few), builds, and passes
`cargo test --workspace` and `cargo clippy --workspace --all-targets` relative
to the `dev` baseline.

1. **Isolation hooks** — `loom-protocol/src/transport.rs`:
   `server_pipe_name()` reads `LOOM_PIPE_NAME` (non-empty; prefixed with
   `\\.\pipe\` when missing); `runtime_dir()` reads `LOOM_RUNTIME_DIR`
   (covers `server.log`, the shell-integration dir and the unix socket path).
   All pipe users already go through `server_pipe_name()`
   (`daemon/mod.rs`, `loom/src/connection.rs`, `loom/src/control.rs`). Tests.
   Lands first so the review environment exists from the start.
2. **Backpressure and coalescing** (transport-independent, §8.2) —
   `daemon/client.rs` (`queued`, `written`, `stalled_since`,
   `try_send_frame`, `is_congested`); `daemon/connection.rs` (writer
   accounting and low-water notify, `ServerShutdown` and initial sync through
   the helper); `daemon/tick.rs` (skip congested clients in Phase 1, keep
   regions in `EncodedFrame` and re-merge on failure, stall-based disconnect
   replacing the 100-failure rule, clipboard/broadcast sends through the
   helper); `daemon/server/mod.rs` (`send_to_client`,
   `broadcast_to_session`, `dispatch_responses` through the helper;
   `SendFullPaneSync` failure re-marks full); also the `SendFullPaneSync` arm
   in `connection.rs`'s reader loop. Update `ClientState` constructors in
   `session.rs`, `tray/mod.rs`, tests. Tests from §12.1.
3. **`crates/loom-kcp`** (new crate, used by `loomtty-server` and `loomtty`).
   Dependencies: `kcp = "0.6"`, `chacha20poly1305 = { version = "0.10.1",
   default-features = false }` (in-place detached API, no alloc needed),
   `getrandom = "0.4"` (already used by `crates/loom`), `tokio`, `bytes`,
   `log`, `zeroize` (workspace); Windows: `windows-sys 0.59` (already in the
   lock) with `Win32_Networking_WinSock` and `Win32_Media`. Modules:
   - `seal.rs` — `SessionKey`, `Sealer::seal(kind, body) -> datagram`,
     `Opener::open(datagram) -> (kind, body)`, nonce/AAD layout.
   - `replay.rs` — `ReplayWindow::{precheck, commit}`.
   - `bootstrap.rs` — `UpgradeRequest`, `UpgradeReply`, `Select`, async
     `read_*`/`write_*` helpers with size limits.
   - `dup.rs` — duplication scheduler and token bucket.
   - `driver.rs` — `KcpDriver` (§6.4) generic over a `DatagramSink`, owning
     the app-side duplex end; liveness and keepalive.
   - `hub.rs` — `UdpHub::bind(&KcpServerConfig)`,
     `UdpHub::create_session(candidates) -> Result<PendingSession, Busy>`,
     `PendingSession::{reply(), activate() -> (ReadHalf, WriteHalf), discard()}`,
     punching, roaming, limits, `close_all()`.
   - `client.rs` — `ClientEndpoint::bind()`, `advertise_for(server_ip)`,
     `establish(reply, server_addrs, timeout) -> Result<KcpStream>`.
   - `sys.rs` — `SIO_UDP_CONNRESET` off, `timeBeginPeriod` guard (no-ops off
     Windows).
   Unit tests and the transport-level lossy-relay test.
   Rejected alternative: `tokio_kcp` (0.9.x) owns its own session/listener
   model and output path, leaving no hook for sealing or selective
   duplication; `kcp` 0.6 (pure Rust, `Kcp<impl Write>`) is what the prototype
   used and builds on the pinned toolchain. `ring` was not chosen for the
   AEAD because it adds a native build step; neither crate is in the lock
   today, and `chacha20poly1305` is pure Rust.
4. **Config** — `loom-config/src/schema.rs`: `KcpServerConfig`
   (`RemoteConfig.kcp`), `RemoteConfig.transport`,
   `RemoteConfig.kcp_punch_timeout_ms`, `RemoteHostConfig.{transport,
   udp_host}` with serde defaults and garde validation; `loom-app`
   `RemoteConnectionConfig` gains `transport` and `udp_host`; settings panel
   schema only if remote options are already listed there.
5. **Server wiring** — `daemon/mod.rs`: create `UdpHub` in `run_daemon_loop`
   when `remote.enabled && remote.kcp.enabled` (failure → log, KCP disabled);
   the remote TCP accept arms (unix and windows) call
   `connection::handle_remote_stream(stream, hub.clone(), …)` instead of
   `handle_client`. `daemon/connection.rs`: `handle_remote_stream` reads the
   4-byte magic; `LOOM` → `handle_client(Cursor(prefix).chain(reader), …)`;
   `LKCP` → `serve_upgrade` (read request, create session or reply
   DISABLED/BUSY, write reply, await Select, then spawn `handle_client` on
   the KCP halves or continue on the stream). `graceful_shutdown`: hub
   `close_all()` after the `ServerShutdown` frames are queued.
6. **Client wiring** — `loom/src/connection.rs`: `RemoteTransport` enum;
   `connect_remote(…, transport, udp_host)`; `resolve_udp_targets` (`ssh -G`,
   DNS, `udp_host`); `negotiate(stdin, stdout, endpoint, targets, transport)
   -> Negotiated::{Kcp(KcpStream), Stream(stdin, stdout), Legacy}`;
   `Legacy` → `tunnel.shutdown()` and respawn plain; negative cache.
   `loom-app`: `DisconnectReason::TransportUnavailable` (permanent).
   `loom/src/app/mod.rs` `connect()` passes the resolved transport;
   `loom/src/cli.rs` `--transport`; `lib.rs` / palette plumbing for saved
   hosts.
7. **Integration test** — the server-level lossy-relay test (§12.2).
8. **Docs** — `docs/guide/remote-attach.md` (UDP transport section: what it
   is, enabling it, firewall expectations, fallback, troubleshooting),
   `docs/reference/configuration.md` (`[remote.kcp]`, `transport`,
   `kcp_punch_timeout_ms`, per-host fields), `docs/reference/cli.md`
   (`--transport`).
9. **End-to-end flow control** (§8.4) — `ClientMessage::FlowAck`, client IO
   thread accounting in `run_protocol_io`, server per-client `unacked`
   window in `is_congested`. Measured separately with `remote_echo
   --transport ssh --background`.
10. **Benchmark example and review run** — `crates/loom/examples/remote_echo.rs`;
    run the review environment (§12.4) and record results.

## 14. Open questions and future work

- **IPv6.** v1 sends UDP over IPv4 only. Dual-stack needs a second socket (or
  `IPV6_V6ONLY = false`, which Windows does not default to) and IPv6
  candidates in the request; the format already has a family byte.
- **Keystroke timing leakage** on the UDP path (§11). Optional padding of
  small datagrams to a fixed size and chaff while typing.
- **Capacity-limited links.** With `nc = true` KCP has no congestion control;
  v1 relies on the 128-segment window and damage coalescing. On a link slower
  than ~1 Mbit/s a full window queues in the network. A delay-based in-flight
  limit using the PING/PONG RTT samples (shrink the window when RTT rises
  well above its minimum) is the natural next step.
- **Keeping the SSH stream** as a control channel for re-keying or live
  transport migration, instead of reconnecting.
- **Loopback listener authentication** (pre-existing): any local user on the
  server host can attach over the loopback TCP listener, and therefore can
  also request a KCP session.
- **Default client transport.** `auto` costs one extra round trip against
  servers with KCP disabled. If that matters, the default can become `ssh`
  with `auto` opt-in per host.
- **Fixed vs ephemeral UDP port.** Ephemeral (default) avoids collisions
  between multiple servers; a fixed port is only useful for explicit firewall
  rules.
- **Windows firewall prompt** when the server first binds a UDP socket on all
  interfaces — to be verified in the review environment, with the outcome
  documented in the guide.

## 15. Implementation notes

### 15.1 Deviations from the plan

- **No `windows-sys` dependency in `loom-kcp`.** `WSAIoctl(SIO_UDP_CONNRESET)`
  and `timeBeginPeriod`/`timeEndPeriod` are declared in small `extern
  "system"` blocks (`sys.rs`), which avoids feature-flag churn on a shared
  dependency.
- **Sends bypass tokio.** Each UDP socket is split into a non-blocking
  `std::net::UdpSocket` clone used for immediate `send_to` from the driver (a
  full buffer is just loss) and a tokio handle for receiving.
- **`kcp` 0.6 `check()` returns a delay**, not an absolute time as in the C
  library; the driver uses it as such and clamps wake-ups to >= 1 ms.
- **Explicit close handle.** Closing the application pipe is not a reliable
  signal on the client: the protocol writer task can keep its half alive while
  blocked on the UI channel. `KcpStream` therefore carries a `KcpCloser`; the
  client calls it when the protocol loop ends or is cancelled and waits (<= 2.5
  s) for the driver to flush and send CLOSE before its runtime is dropped.
  Without it the review run showed every server-side session ending by the
  15 s liveness timeout instead of CLOSE.
- **Select delivery.** After `Select('K')` the client closes ssh's stdin and
  lets ssh exit on its own (<= 3 s) instead of killing it at once, which could
  drop the Select byte.
- **Tunnel target is `127.0.0.1`, not `localhost`.** The listener binds
  127.0.0.1 only; on a remote where `localhost` resolves to `::1` first,
  Win32-OpenSSH's sshd failed the forward silently (ssh exits 0, no stderr).
  This was a pre-existing problem for any Windows remote host, found in the
  review environment.
- **Transport resolution happens at connect time.** Instead of adding fields
  to `RemoteConnectionConfig` (constructed in many places), `App::connect`
  looks up the saved host (by host and port) in `[remote]`, and the CLI flag
  is a process-wide `App::transport_override`.
- **`DISABLED`/`BUSY` are not negative-cached.** Only a punch timeout and a
  pre-KCP server put a host on the 10-minute SSH list; a refusal costs one
  round trip per connect.
- **Pending sessions also end by liveness.** A bootstrapped session whose
  client never sends a datagram is dead after 15 s, before the 30 s Select
  grace; the Select timeout then only closes the TCP stream.
- **Test support is public.** The lossy relay lives in `loom_kcp::testing` so
  the transport test and the server-level test share it.
- **Server-level test isolation.** The server tests set `LOOM_TEST_STATE_DIR`
  to a scratch directory so the sessions they create are never autosaved into
  the real state directory.
- **Stats.** Duplicates and replays the receiver discards are counted
  separately (`dup_or_replay_rx`) from authentication failures (`dropped`).

### 15.2 Decisions on the open questions (§14)

- IPv6: not in v1 (IPv4 only; IPv6 literals and AAAA results are skipped).
- Client default: `transport = "auto"` (one extra round trip, ~0.3–0.6 s
  measured including `ssh -G`, against servers with KCP disabled).
- FlowAck (step 9): landed on this branch; the server honours it per client
  after the first FlowAck, window 128 KiB.
- Keystroke-timing chaff: not implemented; documented in the guide.
- Delay-based congestion control: not implemented (future work).
- The SSH tunnel is closed after `K`.
- Loopback listener authentication: unchanged (separate issue).
- The vitepress docs build accepts `docs/design/kcp-transport.md`.

### 15.3 Review run

Server: the branch's release build on a Windows host, started in the desktop
session with `LOOM_CONFIG_FILE`, `LOOM_STATE_DIR`, `LOOM_RUNTIME_DIR` and
`LOOM_PIPE_NAME` pointing at review-only values, a separate `[remote] port`
and `[remote.kcp] enabled = true` (`udp_port = 0`). Client: `remote_echo`
(release) on a second Windows host about 175 ms RTT away over an overlay VPN,
no inbound firewall rules on either side. n = 1200 keys at 50 ms, latency until
`received_ack` covers the key (ms):

| transport          | p50 | p90 | p99 | max | > 250 ms |
| ------------------ | --- | --- | --- | --- | -------- |
| ssh                | 227 | 355 | 470 | 578 | 24.2 %   |
| kcp                | 185 | 194 | 285 | 402 | 1.3 %    |
| auto (→ kcp)       | 185 | 195 | 297 | 397 | 1.5 %    |
| ssh + background   | 227 | 366 | 480 | 555 | 26.8 %   |
| kcp + background   | 186 | 196 | 230 | 387 | 0.6 %    |
| auto + background  | 187 | 198 | 242 | 389 | 0.8 %    |

"background" is a second pane printing a 1400-character line every 33 ms.
Punching completed in ~175 ms (one round trip) on every run; the UDP path
needed no firewall rule on either host. With the background stream the SSH
path did not collapse (the prototype's `ssh -W` TCP stream measured p50 ≈ 19 s
with a similar background load, §1): the bounded server queue plus FlowAck
keep it at the idle numbers. `dev` itself was not benchmarked side by side. `auto`
against the same server with `[remote.kcp] enabled = false` connected over SSH,
attaching 0.3–0.6 s later than `--transport ssh`. The user's own server on the
review host kept its pipe, port and log untouched throughout.

Not observed: whether Windows Firewall showed an "allow access" prompt on the
review host's desktop when the server bound its UDP socket; the punched flow
worked regardless.
