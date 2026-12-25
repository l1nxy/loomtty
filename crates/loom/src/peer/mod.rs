//! `loomtty peer`: named, durable mailboxes in loomtty-server, so agents
//! can hand turns to each other on one machine or across machines.
//!
//! The server stores and hands out messages; this module is the CLI side:
//! argument checks, resolving `host:name` addresses against
//! `[[remote.hosts]]`, one request per invocation over [`crate::rpc`], and
//! rendering the reply. Long waits (`recv --wait`) are always local; the
//! cross-machine hop is the sender's ssh connection.

pub(crate) mod render;

use crate::cli::PeerSubcommand;
use crate::rpc::{self as transport, PEER, SshTarget, Target};
use loom_config::config::LoomConfig;
use loom_config::schema::RemoteHostConfig;
use loom_protocol::message::{ClientMessage, PeerDelivery, PeerLogEntry, ServerMessage};
use loom_session::names::validate_peer_name;
use loom_session::peer as rules;
use render::{EXIT_ERROR, EXIT_OK, EXIT_PREEMPTED};
use std::io::{self, IsTerminal, Read, Write};
use std::time::Duration;

/// Environment variable that supplies `peer send --from`.
pub(crate) const PEER_NAME_ENV: &str = "LOOM_PEER_NAME";

/// Deadline for requests that do not wait for a message: covers ssh
/// connect (10 s), login and a 512 KiB body on a slow link.
const REQUEST_TIMEOUT_LOCAL: Duration = Duration::from_secs(15);
const REQUEST_TIMEOUT_SSH: Duration = Duration::from_secs(60);

/// `recv --wait --timeout N`: the server answers at N; the client gives
/// up on its own only this much later.
const WAIT_FALLBACK_SLACK: Duration = Duration::from_secs(5);

type CmdResult<T> = Result<T, String>;

/// What a command needs from the config.
pub(crate) struct PeerEnv<'a> {
    /// This machine's `[peer] host` (empty = unset).
    pub own_host: &'a str,
    /// The saved hosts, already sanitised.
    pub hosts: &'a [RemoteHostConfig],
}

impl<'a> PeerEnv<'a> {
    fn from_config(config: &'a LoomConfig) -> Self {
        PeerEnv {
            own_host: &config.peer.host,
            hosts: &config.remote.hosts,
        }
    }

    /// The server that owns mailboxes on `host` (`None` = this machine).
    fn resolve(&self, host: Option<&str>) -> CmdResult<Target> {
        let Some(host) = host else {
            return Ok(Target::Local);
        };
        if !self.own_host.is_empty() && host == self.own_host {
            return Ok(Target::Local);
        }
        match self.hosts.iter().find(|h| h.name == host) {
            Some(h) => Ok(Target::Ssh(SshTarget {
                name: h.name.clone(),
                host: h.host.clone(),
                port: h.port,
                ssh_port: h.ssh_port,
            })),
            None => Err(self.unknown_host(host)),
        }
    }

    fn unknown_host(&self, host: &str) -> String {
        let mut known: Vec<&str> = self
            .hosts
            .iter()
            .map(|h| h.name.as_str())
            .filter(|n| validate_peer_name(n).is_ok())
            .collect();
        if !self.own_host.is_empty() {
            known.push(self.own_host);
        }
        let known = if known.is_empty() {
            "none: add a [[remote.hosts]] entry to your config".to_string()
        } else {
            known.join(", ")
        };
        format!(
            "unknown host {host:?}: not this machine's [peer] host and no \
             [[remote.hosts]] entry has that name (known hosts: {known})"
        )
    }

    /// How this server is called in messages ("on build ..." /
    /// "on this machine ...").
    fn server_label(&self, target: &Target) -> String {
        match target {
            Target::Local if self.own_host.is_empty() => "this machine".to_string(),
            Target::Local => self.own_host.to_string(),
            Target::Ssh(t) => t.name.clone(),
        }
    }
}

/// Run a `loomtty peer` subcommand and return the process exit code.
/// Errors are printed here, as `error: ...` on stderr.
pub fn run(sub: PeerSubcommand, json: bool, config: &LoomConfig) -> i32 {
    crate::rpc::use_pool(config.run.pool);
    let env = PeerEnv::from_config(config);
    match run_inner(sub, json, &env) {
        Ok(code) => code,
        Err(message) => {
            eprintln!("error: {message}");
            EXIT_ERROR
        }
    }
}

fn run_inner(sub: PeerSubcommand, json: bool, env: &PeerEnv<'_>) -> CmdResult<i32> {
    match sub {
        PeerSubcommand::Send {
            to,
            from,
            subject,
            file,
            reply_to,
        } => {
            let env_from = std::env::var(PEER_NAME_ENV)
                .ok()
                .filter(|name| !name.is_empty());
            let draft = plan_send(env, &to, from.or(env_from), subject, reply_to)?;
            let body = match &file {
                Some(path) => read_body_file(path)?,
                None => {
                    if io::stdin().is_terminal() {
                        eprintln!(
                            "loomtty: reading the message body from stdin (end it with {})",
                            if cfg!(windows) {
                                "Ctrl-Z then Enter"
                            } else {
                                "Ctrl-D"
                            }
                        );
                    }
                    read_body(io::stdin().lock(), "stdin")?
                }
            };
            let (target, msg) = draft.finish(body);
            let reply = transport::request(&target, &PEER, &msg, Some(request_timeout(&target)))?;
            handle_send_reply(reply, &draft_view(&to, &target, env), json)
        }
        PeerSubcommand::Recv {
            name,
            wait,
            timeout_secs,
        } => {
            let (msg, deadline) = plan_recv(&name, wait, timeout_secs)?;
            let target = Target::Local;
            let reply = transport::request(&target, &PEER, &msg, deadline)?;
            handle_recv_reply(reply, &target, json)
        }
        PeerSubcommand::Ls { host } => {
            if let Some(h) = &host {
                validate_peer_name(h).map_err(|e| format!("invalid host name: {e}"))?;
            }
            let target = env.resolve(host.as_deref())?;
            let reply = transport::request(
                &target,
                &PEER,
                &ClientMessage::PeerList,
                Some(request_timeout(&target)),
            )?;
            handle_list_reply(reply, &target, json)
        }
        PeerSubcommand::Log { address, limit } => {
            let (target, msg) = plan_log(env, address.as_deref(), limit)?;
            let reply = transport::request(&target, &PEER, &msg, Some(request_timeout(&target)))?;
            handle_log_reply(reply, &target, json)
        }
    }
}

fn request_timeout(target: &Target) -> Duration {
    match target {
        Target::Local => REQUEST_TIMEOUT_LOCAL,
        Target::Ssh(_) => REQUEST_TIMEOUT_SSH,
    }
}

/// A checked `send`, waiting for its body.
#[derive(Debug)]
struct SendDraft {
    target: Target,
    to_name: String,
    from: String,
    subject: Option<String>,
    reply_to: Option<String>,
}

impl SendDraft {
    /// Add the body (already size- and UTF-8-checked) and build the
    /// request. A missing subject comes from the body's first line.
    fn finish(self, body: String) -> (Target, ClientMessage) {
        let subject = self
            .subject
            .unwrap_or_else(|| rules::subject_from_body(&body));
        (
            self.target,
            ClientMessage::PeerSend {
                to: self.to_name,
                from: self.from,
                subject,
                body,
                reply_to: self.reply_to,
            },
        )
    }
}

/// Check everything about a `send` except its body, so a bad argument
/// fails before the user types (or pipes) the body.
fn plan_send(
    env: &PeerEnv<'_>,
    to: &str,
    from: Option<String>,
    subject: Option<String>,
    reply_to: Option<String>,
) -> CmdResult<SendDraft> {
    let address = rules::parse_peer_address(to).map_err(|e| format!("invalid recipient: {e}"))?;
    let target = env.resolve(address.host)?;

    let from = from
        .ok_or_else(|| format!("missing sender: pass --from <your-name> or set {PEER_NAME_ENV}"))?;
    if from.contains(':') {
        return Err(format!(
            "--from takes your bare mailbox name, not {from:?}: the host part comes from [peer] host"
        ));
    }
    validate_peer_name(&from).map_err(|e| format!("invalid sender name: {e}"))?;
    let from = match (env.own_host, &target) {
        ("", Target::Ssh(t)) => {
            return Err(format!(
                "set [peer] host = \"<this machine's name>\" in {} before sending to {}: \
                 without it {} cannot reply to you",
                loom_config::config::config_path().display(),
                t.name,
                to
            ));
        }
        ("", Target::Local) => from,
        (host, _) => format!("{host}:{from}"),
    };

    if let Some(s) = &subject {
        rules::validate_subject(s).map_err(|e| format!("invalid --subject: {e}"))?;
    }
    if let Some(id) = &reply_to {
        rules::message_thread(id).map_err(|e| format!("invalid --reply-to: {e}"))?;
    }
    Ok(SendDraft {
        target,
        to_name: address.name.to_string(),
        from,
        subject,
        reply_to,
    })
}

/// How a `send` result names its recipient.
struct SendView {
    /// The address as the user typed it.
    to_display: String,
    to_name: String,
    server_label: String,
}

fn draft_view(to: &str, target: &Target, env: &PeerEnv<'_>) -> SendView {
    let to_name = to.rsplit_once(':').map_or(to, |(_, n)| n).to_string();
    SendView {
        to_display: to.to_string(),
        to_name,
        server_label: env.server_label(target),
    }
}

fn plan_recv(
    name: &str,
    wait: bool,
    timeout_secs: Option<u64>,
) -> CmdResult<(ClientMessage, Option<Duration>)> {
    if name.contains(':') {
        return Err(format!(
            "recv takes a mailbox name on this machine, not {name:?}: waiting always happens \
             locally; senders on other machines reach this machine through ssh"
        ));
    }
    validate_peer_name(name).map_err(|e| format!("invalid mailbox name: {e}"))?;
    let deadline = match (wait, timeout_secs) {
        (false, _) => Some(REQUEST_TIMEOUT_LOCAL),
        (true, None) => None,
        (true, Some(secs)) => Some(Duration::from_secs(secs) + WAIT_FALLBACK_SLACK),
    };
    let msg = ClientMessage::PeerRecv {
        name: name.to_string(),
        wait,
        timeout_ms: timeout_secs.filter(|_| wait).map(|s| s * 1000),
    };
    Ok((msg, deadline))
}

fn plan_log(
    env: &PeerEnv<'_>,
    address: Option<&str>,
    limit: u32,
) -> CmdResult<(Target, ClientMessage)> {
    let (target, name) = match address {
        None => (Target::Local, None),
        Some(addr) => {
            let parsed =
                rules::parse_peer_address(addr).map_err(|e| format!("invalid address: {e}"))?;
            (env.resolve(parsed.host)?, Some(parsed.name.to_string()))
        }
    };
    Ok((target, ClientMessage::PeerLog { name, limit }))
}

/// Read a body from `path`, refusing oversized files before reading them.
fn read_body_file(path: &std::path::Path) -> CmdResult<String> {
    let source = path.display().to_string();
    let file = std::fs::File::open(path).map_err(|e| format!("cannot read {source}: {e}"))?;
    if let Ok(meta) = file.metadata()
        && meta.len() > rules::MAX_PEER_BODY_BYTES as u64
    {
        return Err(too_large(&source, Some(meta.len())));
    }
    read_body(file, &source)
}

/// Read a UTF-8 body of at most `MAX_PEER_BODY_BYTES` from `reader`.
fn read_body(reader: impl Read, source: &str) -> CmdResult<String> {
    let mut bytes = Vec::new();
    reader
        .take(rules::MAX_PEER_BODY_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("cannot read {source}: {e}"))?;
    if bytes.len() > rules::MAX_PEER_BODY_BYTES {
        return Err(too_large(source, None));
    }
    String::from_utf8(bytes).map_err(|e| {
        format!(
            "the message body from {source} is not valid UTF-8 (at byte {}); \
             peer carries text only",
            e.utf8_error().valid_up_to()
        )
    })
}

fn too_large(source: &str, size: Option<u64>) -> String {
    let size = size.map_or_else(String::new, |s| format!(" ({s} bytes)"));
    format!(
        "the message body from {source}{size} is over the {} KiB limit; \
         send a file path or a git ref instead",
        rules::MAX_PEER_BODY_BYTES / 1024
    )
}

// ── Replies ──────────────────────────────────────────────────────────

fn server_error(target: &Target, message: &str) -> String {
    match target {
        Target::Local => message.to_string(),
        Target::Ssh(t) => format!("{}: {message}", t.name),
    }
}

fn unexpected(reply: &ServerMessage) -> String {
    format!("unexpected reply from the server: {reply:?}")
}

/// Write `f`'s output to stdout and flush; a failed write is an error.
fn emit(f: impl FnOnce(&mut dyn Write) -> io::Result<()>) -> CmdResult<()> {
    let stdout = io::stdout();
    let mut lock = stdout.lock();
    f(&mut lock)
        .and_then(|()| lock.flush())
        .map_err(|e| format!("cannot write to stdout: {e}"))
}

fn emit_json(value: &serde_json::Value) -> CmdResult<()> {
    emit(|out| {
        serde_json::to_writer_pretty(&mut *out, value)?;
        out.write_all(b"\n")
    })
}

/// `send --json`: flat, with lowercase `status`; `unread` and
/// `last_seen_ms` only when the message was queued.
fn send_json(id: &str, thread: &str, status: &PeerDelivery) -> serde_json::Value {
    match *status {
        PeerDelivery::Delivered => serde_json::json!({
            "id": id,
            "thread": thread,
            "status": "delivered",
        }),
        PeerDelivery::Queued {
            unread,
            last_seen_ms,
        } => serde_json::json!({
            "id": id,
            "thread": thread,
            "status": "queued",
            "unread": unread,
            "last_seen_ms": last_seen_ms,
        }),
    }
}

/// `log --json`: the entries as the server sent them (oldest first), with
/// a lowercase `state`.
fn log_json(entries: &[PeerLogEntry]) -> serde_json::Value {
    let entries: Vec<serde_json::Value> = entries
        .iter()
        .map(|e| {
            serde_json::json!({
                "id": e.id,
                "thread": e.thread,
                "from": e.from,
                "to": e.to,
                "subject": e.subject,
                "sent_ms": e.sent_ms,
                "delivered_ms": e.delivered_ms,
                "state": render::state_label(e.state),
                "path": e.path,
            })
        })
        .collect();
    serde_json::json!({ "entries": entries })
}

fn handle_send_reply(reply: ServerMessage, view: &SendView, json: bool) -> CmdResult<i32> {
    match reply {
        ServerMessage::PeerSendResult { id, thread, status } => {
            if json {
                emit_json(&send_json(&id, &thread, &status))?;
            } else {
                let line = render::send_line(
                    &status,
                    &id,
                    &view.to_display,
                    &view.to_name,
                    &view.server_label,
                    render::now_ms(),
                );
                emit(|out| writeln!(out, "{line}"))?;
            }
            Ok(EXIT_OK)
        }
        ServerMessage::Error { message } => Err(message_for_send(view, &message)),
        other => Err(unexpected(&other)),
    }
}

fn message_for_send(view: &SendView, message: &str) -> String {
    if view.to_display.contains(':') {
        format!("{}: {message}", view.server_label)
    } else {
        message.to_string()
    }
}

fn handle_recv_reply(reply: ServerMessage, target: &Target, json: bool) -> CmdResult<i32> {
    match reply {
        ServerMessage::PeerMessages {
            messages,
            remaining,
            reason,
        } => {
            if json {
                emit_json(&serde_json::json!({
                    "messages": messages,
                    "remaining": remaining,
                    "reason": render::reason_label(reason),
                }))?;
            } else if !messages.is_empty() {
                let marker = render::random_marker();
                emit(|out| {
                    render::write_messages(
                        out,
                        &messages,
                        remaining,
                        &marker,
                        &render::format_local_time,
                    )
                })?;
            }
            let code = render::recv_exit_code(reason, messages.len());
            if code == EXIT_PREEMPTED {
                eprintln!("loomtty: a newer `peer recv --wait` for this name took over this one");
            }
            Ok(code)
        }
        ServerMessage::Error { message } => Err(server_error(target, &message)),
        other => Err(unexpected(&other)),
    }
}

fn handle_list_reply(reply: ServerMessage, target: &Target, json: bool) -> CmdResult<i32> {
    match reply {
        ServerMessage::PeerListReply { host, peers } => {
            if json {
                emit_json(&serde_json::json!({ "host": host, "peers": peers }))?;
            } else {
                let now = render::now_ms();
                emit(|out| render::write_list(out, &host, &peers, now))?;
            }
            Ok(EXIT_OK)
        }
        ServerMessage::Error { message } => Err(server_error(target, &message)),
        other => Err(unexpected(&other)),
    }
}

fn handle_log_reply(reply: ServerMessage, target: &Target, json: bool) -> CmdResult<i32> {
    match reply {
        ServerMessage::PeerLogReply { entries } => {
            if json {
                emit_json(&log_json(&entries))?;
            } else {
                emit(|out| render::write_log(out, &entries, &render::format_local_time))?;
            }
            Ok(EXIT_OK)
        }
        ServerMessage::Error { message } => Err(server_error(target, &message)),
        other => Err(unexpected(&other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use render::EXIT_EMPTY;

    fn hosts() -> Vec<RemoteHostConfig> {
        vec![
            RemoteHostConfig::new("build", "me@build.example", 7898, 2222),
            RemoteHostConfig::new("Odd Name", "me@odd.example", 7890, 22),
        ]
    }

    fn env<'a>(own_host: &'a str, hosts: &'a [RemoteHostConfig]) -> PeerEnv<'a> {
        PeerEnv { own_host, hosts }
    }

    fn build_target() -> Target {
        Target::Ssh(SshTarget {
            name: "build".into(),
            host: "me@build.example".into(),
            port: 7898,
            ssh_port: 2222,
        })
    }

    #[test]
    fn addresses_resolve_to_local_or_saved_hosts() {
        let hosts = hosts();
        let e = env("laptop", &hosts);
        assert_eq!(e.resolve(None).unwrap(), Target::Local);
        assert_eq!(e.resolve(Some("laptop")).unwrap(), Target::Local);
        assert_eq!(e.resolve(Some("build")).unwrap(), build_target());
        let err = e.resolve(Some("nope")).unwrap_err();
        assert!(err.contains("unknown host \"nope\""), "{err}");
        // Only names usable in an address are offered.
        assert!(err.contains("known hosts: build, laptop"), "{err}");

        let none = env("", &[]);
        let err = none.resolve(Some("build")).unwrap_err();
        assert!(err.contains("known hosts: none"), "{err}");
    }

    #[test]
    fn send_stamps_the_sender_with_this_machines_name() {
        let hosts = hosts();
        let draft = plan_send(
            &env("laptop", &hosts),
            "build:builder",
            Some("main".into()),
            None,
            None,
        )
        .unwrap();
        assert_eq!(draft.target, build_target());
        let (_, msg) = draft.finish("hello\n".into());
        match msg {
            ClientMessage::PeerSend {
                to,
                from,
                subject,
                body,
                reply_to,
            } => {
                assert_eq!(to, "builder");
                assert_eq!(from, "laptop:main");
                assert_eq!(subject, "hello");
                assert_eq!(body, "hello\n");
                assert_eq!(reply_to, None);
            }
            other => panic!("unexpected {other:?}"),
        }

        let local =
            plan_send(&env("", &hosts), "builder", Some("main".into()), None, None).unwrap();
        assert_eq!(local.target, Target::Local);
        assert_eq!(local.from, "main");
    }

    #[test]
    fn send_to_another_machine_needs_peer_host() {
        let hosts = hosts();
        let err = plan_send(
            &env("", &hosts),
            "build:builder",
            Some("main".into()),
            None,
            None,
        )
        .unwrap_err();
        assert!(err.contains("set [peer] host"), "{err}");
        assert!(err.contains("cannot reply"), "{err}");
    }

    #[test]
    fn send_argument_checks() {
        let hosts = hosts();
        let e = env("laptop", &hosts);
        let check = |to: &str, from: Option<&str>, subject: Option<&str>, reply: Option<&str>| {
            plan_send(
                &e,
                to,
                from.map(str::to_string),
                subject.map(str::to_string),
                reply.map(str::to_string),
            )
            .map(|_| ())
        };
        assert!(check("builder", Some("main"), Some("ok"), Some("k3f9a2-x81mqd")).is_ok());
        assert!(
            check("builder", None, None, None)
                .unwrap_err()
                .contains(PEER_NAME_ENV)
        );
        assert!(
            check("builder", Some("laptop:main"), None, None)
                .unwrap_err()
                .contains("bare mailbox name")
        );
        assert!(
            check("builder", Some("Main"), None, None)
                .unwrap_err()
                .contains("invalid sender name")
        );
        assert!(
            check("Builder", Some("main"), None, None)
                .unwrap_err()
                .contains("invalid recipient")
        );
        assert!(check("a:b:c", Some("main"), None, None).is_err());
        assert!(
            check("builder", Some("main"), Some("two\nlines"), None)
                .unwrap_err()
                .contains("invalid --subject")
        );
        let long = "x".repeat(rules::MAX_PEER_SUBJECT_BYTES + 1);
        assert!(check("builder", Some("main"), Some(&long), None).is_err());
        assert!(
            check("builder", Some("main"), None, Some("nope"))
                .unwrap_err()
                .contains("invalid --reply-to")
        );
    }

    #[test]
    fn explicit_subject_wins_and_missing_subject_is_derived() {
        let e = env("", &[]);
        let draft = plan_send(&e, "b", Some("a".into()), Some("given".into()), None).unwrap();
        let (_, msg) = draft.finish("first line\n".into());
        assert!(matches!(msg, ClientMessage::PeerSend { subject, .. } if subject == "given"));

        let draft = plan_send(&e, "b", Some("a".into()), None, None).unwrap();
        let (_, msg) = draft.finish("\r\n  \n\t# Title\twith tab\r\nmore".into());
        assert!(
            matches!(msg, ClientMessage::PeerSend { ref subject, .. } if subject == "# Title with tab"),
            "{msg:?}"
        );

        let draft = plan_send(&e, "b", Some("a".into()), None, None).unwrap();
        let body = "é".repeat(200); // 400 bytes on one line
        let (_, msg) = draft.finish(body);
        match msg {
            ClientMessage::PeerSend { subject, .. } => {
                assert!(subject.len() <= rules::MAX_PEER_SUBJECT_BYTES);
                assert!(rules::validate_subject(&subject).is_ok());
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn body_limits_and_encoding() {
        assert_eq!(read_body(&b"hi\n"[..], "stdin").unwrap(), "hi\n");
        let max = vec![b'a'; rules::MAX_PEER_BODY_BYTES];
        assert_eq!(read_body(&max[..], "stdin").unwrap().len(), max.len());
        let over = vec![b'a'; rules::MAX_PEER_BODY_BYTES + 1];
        let err = read_body(&over[..], "stdin").unwrap_err();
        assert!(err.contains("512 KiB limit"), "{err}");
        let err = read_body(&b"ok\xff"[..], "stdin").unwrap_err();
        assert!(err.contains("not valid UTF-8 (at byte 2)"), "{err}");
    }

    #[test]
    fn body_file_size_is_checked_before_reading() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.md");
        std::fs::write(&path, vec![b'a'; rules::MAX_PEER_BODY_BYTES + 10]).unwrap();
        let err = read_body_file(&path).unwrap_err();
        assert!(
            err.contains(&format!("({} bytes)", rules::MAX_PEER_BODY_BYTES + 10)),
            "{err}"
        );
        let ok = dir.path().join("ok.md");
        std::fs::write(&ok, "body").unwrap();
        assert_eq!(read_body_file(&ok).unwrap(), "body");
        assert!(read_body_file(&dir.path().join("missing.md")).is_err());
    }

    #[test]
    fn recv_requests() {
        let (msg, deadline) = plan_recv("main", false, None).unwrap();
        assert!(matches!(
            msg,
            ClientMessage::PeerRecv { ref name, wait: false, timeout_ms: None } if name == "main"
        ));
        assert_eq!(deadline, Some(REQUEST_TIMEOUT_LOCAL));
        let (msg, deadline) = plan_recv("main", true, None).unwrap();
        assert!(matches!(
            msg,
            ClientMessage::PeerRecv {
                wait: true,
                timeout_ms: None,
                ..
            }
        ));
        assert_eq!(deadline, None, "a plain --wait has no client-side limit");
        let (msg, deadline) = plan_recv("main", true, Some(30)).unwrap();
        assert!(matches!(
            msg,
            ClientMessage::PeerRecv {
                wait: true,
                timeout_ms: Some(30_000),
                ..
            }
        ));
        assert_eq!(deadline, Some(Duration::from_secs(35)));
        assert!(
            plan_recv("build:main", true, None)
                .unwrap_err()
                .contains("waiting always happens locally")
        );
        assert!(plan_recv("con", false, None).is_err());
    }

    #[test]
    fn log_requests() {
        let hosts = hosts();
        let e = env("laptop", &hosts);
        let (target, msg) = plan_log(&e, None, 20).unwrap();
        assert_eq!(target, Target::Local);
        assert!(matches!(
            msg,
            ClientMessage::PeerLog {
                name: None,
                limit: 20
            }
        ));
        let (target, msg) = plan_log(&e, Some("build:builder"), 5).unwrap();
        assert_eq!(target, build_target());
        assert!(
            matches!(msg, ClientMessage::PeerLog { name: Some(ref n), limit: 5 } if n == "builder")
        );
        let (target, _) = plan_log(&e, Some("laptop:main"), 5).unwrap();
        assert_eq!(target, Target::Local);
        assert!(plan_log(&e, Some("x:y:z"), 5).is_err());
    }

    #[test]
    fn json_output_is_flat_and_lowercase() {
        use loom_protocol::message::{PeerMsgState, PeerRecvReason};
        assert_eq!(
            send_json("k3f9a2-x81mqd", "k3f9a2", &PeerDelivery::Delivered),
            serde_json::json!({"id": "k3f9a2-x81mqd", "thread": "k3f9a2", "status": "delivered"})
        );
        assert_eq!(
            send_json(
                "k3f9a2-x81mqd",
                "k3f9a2",
                &PeerDelivery::Queued {
                    unread: 2,
                    last_seen_ms: None
                }
            ),
            serde_json::json!({
                "id": "k3f9a2-x81mqd",
                "thread": "k3f9a2",
                "status": "queued",
                "unread": 2,
                "last_seen_ms": null,
            })
        );
        let entry = PeerLogEntry {
            id: "k3f9a2-x81mqd".into(),
            thread: "k3f9a2".into(),
            from: "build:builder".into(),
            to: "main".into(),
            subject: "s".into(),
            sent_ms: 1,
            delivered_ms: Some(2),
            state: PeerMsgState::Read,
            path: "/x".into(),
        };
        assert_eq!(
            log_json(&[entry]),
            serde_json::json!({"entries": [{
                "id": "k3f9a2-x81mqd",
                "thread": "k3f9a2",
                "from": "build:builder",
                "to": "main",
                "subject": "s",
                "sent_ms": 1,
                "delivered_ms": 2,
                "state": "read",
                "path": "/x",
            }]})
        );
        let reasons = [
            PeerRecvReason::Messages,
            PeerRecvReason::Empty,
            PeerRecvReason::Timeout,
            PeerRecvReason::Preempted,
        ]
        .map(render::reason_label);
        assert_eq!(reasons, ["messages", "empty", "timeout", "preempted"]);
    }

    #[test]
    fn replies_map_to_exit_codes() {
        use loom_protocol::message::PeerRecvReason;
        let view = SendView {
            to_display: "build:builder".into(),
            to_name: "builder".into(),
            server_label: "build".into(),
        };
        let err = handle_send_reply(
            ServerMessage::Error {
                message: "peer: not implemented".into(),
            },
            &view,
            false,
        )
        .unwrap_err();
        assert_eq!(err, "build: peer: not implemented");
        assert!(
            handle_send_reply(
                ServerMessage::PeerListReply {
                    host: String::new(),
                    peers: vec![]
                },
                &view,
                false
            )
            .unwrap_err()
            .starts_with("unexpected reply")
        );
        // No messages: nothing on stdout, so these never touch a real one.
        for (reason, code) in [
            (PeerRecvReason::Empty, EXIT_EMPTY),
            (PeerRecvReason::Timeout, EXIT_EMPTY),
            (PeerRecvReason::Preempted, EXIT_PREEMPTED),
        ] {
            let reply = ServerMessage::PeerMessages {
                messages: vec![],
                remaining: 0,
                reason,
            };
            assert_eq!(
                handle_recv_reply(reply, &Target::Local, false).unwrap(),
                code
            );
        }
    }
}
