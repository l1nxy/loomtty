//! One host's `loomtty run` conversation: `RunStart`, then `RunStarted`
//! and (unless `--no-wait`) `RunFinished`, then the output with
//! `RunLogRead` on the same connection. `loomtty runs wait` is the same
//! from `RunFinished` on, after a `RunWait`. A `--pipe` run's output is
//! its two streams, read with `RunPipeRead` instead.

use super::render::{Finished, HostOutcome, Output, PipeOutput};
use crate::rpc::{Conversation, ExchangeError, within};
use loom_protocol::message::{ClientMessage, RunLogRange, RunSpec, RunStream, ServerMessage};
use loom_session::run::{RUN_LOG_CHUNK_MAX, validate_run_id};
use std::time::Duration;

/// How much output to fetch after a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutputMode {
    /// The last N lines (0 = none).
    Tail(u32),
    /// Everything, in chunks.
    All,
}

/// What [`drive`] came to. When `error` is set the connection failed;
/// the caller turns the error into a message (which ends the connection)
/// and completes `outcome` with [`Driven::with_error`].
#[derive(Debug)]
pub(crate) struct Driven {
    pub outcome: HostOutcome,
    pub error: Option<ExchangeError>,
}

impl Driven {
    fn done(outcome: HostOutcome) -> Driven {
        Driven {
            outcome,
            error: None,
        }
    }

    /// Fill in the description of `error` (see [`Conversation::fail`]).
    pub(crate) fn with_error(self, message: String) -> HostOutcome {
        match self.outcome {
            HostOutcome::Failed { id, .. } => HostOutcome::Failed { id, message },
            HostOutcome::Finished(mut f) => {
                f.output = None;
                f.output_error = Some(message);
                HostOutcome::Finished(f)
            }
            started @ HostOutcome::Started { .. } => started,
        }
    }
}

fn unexpected(reply: &ServerMessage) -> String {
    let name = format!("{reply:?}");
    let name = name
        .split([' ', '{', '('])
        .next()
        .unwrap_or("?")
        .to_string();
    format!("unexpected {name} reply from the server")
}

/// Start `spec` and follow it. `start_deadline` bounds the handshake,
/// the wait for the first reply and each log read after the end; while
/// the run goes on there is no limit.
/// `on_started` is called with the run id as soon as `RunStarted` arrives,
/// `on_finished` once the run has ended and its output is being read.
pub(crate) async fn drive(
    conv: &mut Conversation,
    spec: RunSpec,
    wait: bool,
    mode: OutputMode,
    start_deadline: Option<Duration>,
    on_started: impl FnMut(&str),
    on_finished: impl FnOnce(&str),
) -> Driven {
    let start = ClientMessage::RunStart { spec, wait };
    let first = within(start_deadline, async {
        conv.handshake().await?;
        conv.send(&start).await?;
        conv.recv().await
    })
    .await;
    let reply = match first {
        Ok(reply) => reply,
        Err(e) => {
            return Driven {
                outcome: HostOutcome::Failed {
                    id: None,
                    message: String::new(),
                },
                error: Some(e),
            };
        }
    };
    follow(
        conv,
        None,
        reply,
        wait,
        mode,
        start_deadline,
        on_started,
        on_finished,
    )
    .await
}

/// `runs wait`: send `RunWait` for `id` and follow the run like
/// [`drive`] from `RunFinished` on. `deadline` bounds the handshake, the
/// request and each log read; the wait for the end has no limit.
pub(crate) async fn wait_run(
    conv: &mut Conversation,
    id: &str,
    mode: OutputMode,
    deadline: Option<Duration>,
    on_finished: impl FnOnce(&str),
) -> Driven {
    let request = ClientMessage::RunWait { id: id.to_string() };
    let sent = within(deadline, async {
        conv.handshake().await?;
        conv.send(&request).await
    })
    .await;
    let reply = match sent {
        Ok(()) => conv.recv().await,
        Err(e) => Err(e),
    };
    let reply = match reply {
        Ok(reply) => reply,
        Err(e) => {
            return Driven {
                outcome: HostOutcome::Failed {
                    id: Some(id.to_string()),
                    message: String::new(),
                },
                error: Some(e),
            };
        }
    };
    follow(
        conv,
        Some(id.to_string()),
        reply,
        true,
        mode,
        deadline,
        |_| {},
        on_finished,
    )
    .await
}

/// From the first reply on: `RunStarted` (only while `id` is unknown),
/// `RunFinished`, then the output.
#[allow(clippy::too_many_arguments)]
async fn follow(
    conv: &mut Conversation,
    mut id: Option<String>,
    mut reply: ServerMessage,
    wait: bool,
    mode: OutputMode,
    reply_limit: Option<Duration>,
    mut on_started: impl FnMut(&str),
    on_finished: impl FnOnce(&str),
) -> Driven {
    let (info, changed_files) = loop {
        match reply {
            ServerMessage::RunStarted { id: started } if id.is_none() => {
                if let Err(e) = validate_run_id(&started) {
                    return Driven::done(HostOutcome::Failed {
                        id: None,
                        message: format!("the server sent a bad run id: {e}"),
                    });
                }
                on_started(&started);
                if !wait {
                    return Driven::done(HostOutcome::Started { id: started });
                }
                id = Some(started);
            }
            ServerMessage::RunFinished {
                info,
                changed_files,
            } => break (info, changed_files),
            ServerMessage::Error { message } => {
                return Driven::done(HostOutcome::Failed { id, message });
            }
            other => {
                return Driven::done(HostOutcome::Failed {
                    id,
                    message: unexpected(&other),
                });
            }
        }
        reply = match conv.recv().await {
            Ok(r) => r,
            Err(e) => {
                return Driven {
                    outcome: HostOutcome::Failed {
                        id,
                        message: String::new(),
                    },
                    error: Some(e),
                };
            }
        };
    };

    let mut finished = Finished {
        info,
        changed_files,
        output: None,
        output_error: None,
        pipe: None,
    };
    if finished.info.id.is_empty() || validate_run_id(&finished.info.id).is_err() {
        return Driven::done(HostOutcome::Finished(Box::new(finished)));
    }
    // A `--pipe` run: both streams, whole.
    if let Some(streams) = finished.info.streams {
        on_finished(&finished.info.id);
        let read = read_pipes(
            conv,
            &finished.info.id,
            reply_limit,
            |stream| match stream {
                RunStream::Stdout => streams.stdout_bytes,
                RunStream::Stderr => streams.stderr_bytes,
            },
        )
        .await;
        match read {
            Ok(Ok(pipe)) => finished.pipe = Some(pipe),
            Ok(Err(message)) => finished.output_error = Some(message),
            Err(e) => {
                return Driven {
                    outcome: HostOutcome::Finished(Box::new(finished)),
                    error: Some(e),
                };
            }
        }
        return Driven::done(HostOutcome::Finished(Box::new(finished)));
    }
    if finished.info.output_bytes == 0 || mode == OutputMode::Tail(0) {
        return Driven::done(HostOutcome::Finished(Box::new(finished)));
    }
    on_finished(&finished.info.id);
    match read_log(conv, &finished.info.id, mode, reply_limit).await {
        Ok(Ok(output)) => finished.output = Some(output),
        Ok(Err(message)) => finished.output_error = Some(message),
        Err(e) => {
            return Driven {
                outcome: HostOutcome::Finished(Box::new(finished)),
                error: Some(e),
            };
        }
    }
    Driven::done(HostOutcome::Finished(Box::new(finished)))
}

/// Read a run's log over `conv`: the tail in one round trip, or the
/// whole log in chunks, each round trip bounded by `reply_limit`. The
/// inner error is the server's answer (an `Error` reply); the outer one is
/// the connection.
pub(crate) async fn read_log(
    conv: &mut Conversation,
    id: &str,
    mode: OutputMode,
    reply_limit: Option<Duration>,
) -> Result<Result<Output, String>, ExchangeError> {
    read_log_with(conv, id, mode, reply_limit, |_| Ok(())).await
}

/// [`read_log`], handing each chunk's text to `sink` as it arrives
/// (`runs log --all` prints as it reads). The text is still collected.
pub(crate) async fn read_log_with(
    conv: &mut Conversation,
    id: &str,
    mode: OutputMode,
    reply_limit: Option<Duration>,
    mut sink: impl FnMut(&str) -> Result<(), String>,
) -> Result<Result<Output, String>, ExchangeError> {
    let mut range = match mode {
        OutputMode::Tail(lines) => RunLogRange::Tail {
            lines,
            max_bytes: RUN_LOG_CHUNK_MAX,
        },
        OutputMode::All => RunLogRange::Bytes {
            offset: 0,
            max_bytes: RUN_LOG_CHUNK_MAX,
        },
    };
    let mut text = String::new();
    let mut from_start = None;
    loop {
        let request = ClientMessage::RunLogRead {
            id: id.to_string(),
            range,
        };
        let reply = within(reply_limit, async {
            conv.send(&request).await?;
            conv.recv().await
        })
        .await?;
        match reply {
            ServerMessage::RunLogChunk {
                offset,
                next_offset,
                data,
                eof,
                ..
            } => {
                from_start.get_or_insert(offset == 0);
                if let Err(e) = sink(&data) {
                    return Ok(Err(e));
                }
                text.push_str(&data);
                let done = match mode {
                    OutputMode::Tail(_) => true,
                    // `next_offset` not moving on would loop forever.
                    OutputMode::All => eof || next_offset <= offset,
                };
                if done {
                    return Ok(Ok(Output {
                        text,
                        from_start: from_start.unwrap_or(true),
                    }));
                }
                range = RunLogRange::Bytes {
                    offset: next_offset,
                    max_bytes: RUN_LOG_CHUNK_MAX,
                };
            }
            ServerMessage::Error { message } => return Ok(Err(message)),
            other => return Ok(Err(unexpected(&other))),
        }
    }
}

/// Read both streams of the `--pipe` run `id` from the start, in chunks;
/// a stream whose size (`size`) is 0 is not asked for. Errors as for
/// [`read_log`].
pub(crate) async fn read_pipes(
    conv: &mut Conversation,
    id: &str,
    reply_limit: Option<Duration>,
    size: impl Fn(RunStream) -> u64,
) -> Result<Result<PipeOutput, String>, ExchangeError> {
    let mut out = PipeOutput::default();
    for stream in [RunStream::Stdout, RunStream::Stderr] {
        if size(stream) == 0 {
            continue;
        }
        let bytes = match stream {
            RunStream::Stdout => &mut out.stdout,
            RunStream::Stderr => &mut out.stderr,
        };
        loop {
            let request = ClientMessage::RunPipeRead {
                id: id.to_string(),
                stream,
                offset: bytes.len() as u64,
                max_bytes: RUN_LOG_CHUNK_MAX,
            };
            let reply = within(reply_limit, async {
                conv.send(&request).await?;
                conv.recv().await
            })
            .await?;
            match reply {
                ServerMessage::RunPipeChunk {
                    offset, data, eof, ..
                } if offset == bytes.len() as u64 => {
                    let stuck = data.is_empty();
                    bytes.extend(data);
                    // An empty chunk short of the end would loop forever.
                    if eof || stuck {
                        break;
                    }
                }
                ServerMessage::Error { message } => return Ok(Err(message)),
                other => return Ok(Err(unexpected(&other))),
            }
        }
    }
    Ok(Ok(out))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::rpc::tests::{current_version, write_server_hello};
    use crate::rpc::{RUN, RUN_PIPE, RUN_WAIT, Target, describe_local_error};
    use loom_protocol::codec::{self, Frame};
    use loom_protocol::message::{RunEnd, RunInfo};
    use tokio::io::AsyncWriteExt;

    const ID: &str = "k3f9a2b8c1d0";

    /// What the fake server does after the hello.
    #[derive(Clone)]
    #[allow(clippy::large_enum_variant)]
    pub(crate) enum Step {
        /// Read one request and keep it.
        Read,
        /// Send this reply.
        Send(ServerMessage),
        /// Close the connection.
        Hangup,
    }

    /// Run `client` against an in-memory server announcing `version`
    /// that follows `steps`. Returns the client's result and the requests
    /// the server read.
    pub(crate) async fn with_fake_server<T>(
        version: u32,
        steps: Vec<Step>,
        client: impl AsyncFnOnce(&mut Conversation) -> T,
    ) -> (T, Vec<ClientMessage>) {
        with_fake_server_for(&RUN, version, steps, client).await
    }

    /// [`with_fake_server`] for the protocol `proto`.
    async fn with_fake_server_for<T>(
        proto: &'static crate::rpc::Protocol,
        version: u32,
        steps: Vec<Step>,
        client: impl AsyncFnOnce(&mut Conversation) -> T,
    ) -> (T, Vec<ClientMessage>) {
        let (c, s) = tokio::io::duplex(1 << 20);
        let server = tokio::spawn(async move {
            let (mut sr, mut sw) = tokio::io::split(s);
            if codec::read_client_hello(&mut sr).await.is_err() {
                return Vec::new();
            }
            write_server_hello(&mut sw, version).await;
            let mut seen = Vec::new();
            for step in steps {
                match step {
                    Step::Read => match codec::read_frame(&mut sr).await {
                        Ok(Frame::ClientMsg(m)) => seen.push(m),
                        _ => return seen,
                    },
                    Step::Send(m) => {
                        codec::encode_server_msg(&mut sw, &m).await.unwrap();
                        sw.flush().await.unwrap();
                    }
                    Step::Hangup => return seen,
                }
            }
            // Stay open until the client is done.
            let _ = codec::read_frame(&mut sr).await;
            seen
        });
        let (cr, cw) = tokio::io::split(c);
        let mut conv = Conversation::over(Box::new(cr), Box::new(cw), proto, Target::Local, None);
        let result = client(&mut conv).await;
        conv.close().await;
        (result, server.await.unwrap())
    }

    fn spec() -> RunSpec {
        RunSpec {
            argv: vec!["cargo".into(), "test".into()],
            cwd: None,
            env: vec![],
            session: String::new(),
            timeout_ms: None,
            tree: None,
            pipe: None,
        }
    }

    pub(crate) fn finished_info(output_bytes: u64) -> RunInfo {
        let mut i = super::super::render::tests::info(ID, Some(RunEnd::Exited), Some(0));
        i.output_bytes = output_bytes;
        i
    }

    fn chunk(offset: u64, next: u64, data: &str, eof: bool) -> ServerMessage {
        ServerMessage::RunLogChunk {
            id: ID.into(),
            offset,
            next_offset: next,
            data: data.into(),
            eof,
            running: false,
        }
    }

    async fn drive_fake(
        version: u32,
        steps: Vec<Step>,
        wait: bool,
        mode: OutputMode,
    ) -> (Driven, Vec<String>, Vec<ClientMessage>) {
        let mut started = Vec::new();
        let (driven, seen) = with_fake_server(version, steps, async |conv| {
            drive(
                conv,
                spec(),
                wait,
                mode,
                Some(Duration::from_secs(5)),
                |id| started.push(id.to_string()),
                |_| {},
            )
            .await
        })
        .await;
        (driven, started, seen)
    }

    #[tokio::test]
    async fn started_then_finished_then_the_tail() {
        let steps = vec![
            Step::Read,
            Step::Send(ServerMessage::RunStarted { id: ID.into() }),
            Step::Send(ServerMessage::RunFinished {
                info: finished_info(10),
                changed_files: vec!["x".into()],
            }),
            Step::Read,
            Step::Send(chunk(1000, 1010, "last line\n", true)),
        ];
        let (driven, started, seen) =
            drive_fake(current_version(), steps, true, OutputMode::Tail(200)).await;
        assert!(driven.error.is_none());
        assert_eq!(started, [ID]);
        assert!(matches!(
            &seen[0],
            ClientMessage::RunStart { wait: true, spec } if spec.argv == ["cargo", "test"]
        ));
        assert!(matches!(
            &seen[1],
            ClientMessage::RunLogRead {
                id,
                range: RunLogRange::Tail {
                    lines: 200,
                    max_bytes: RUN_LOG_CHUNK_MAX
                }
            } if id == ID
        ));
        match driven.outcome {
            HostOutcome::Finished(f) => {
                assert_eq!(f.changed_files, ["x"]);
                let out = f.output.unwrap();
                assert_eq!(out.text, "last line\n");
                assert!(!out.from_start);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn all_reads_every_chunk() {
        let steps = vec![
            Step::Read,
            Step::Send(ServerMessage::RunStarted { id: ID.into() }),
            Step::Send(ServerMessage::RunFinished {
                info: finished_info(6),
                changed_files: vec![],
            }),
            Step::Read,
            Step::Send(chunk(0, 3, "ab\n", false)),
            Step::Read,
            Step::Send(chunk(3, 6, "cd\n", true)),
        ];
        let (driven, _, seen) = drive_fake(current_version(), steps, true, OutputMode::All).await;
        assert_eq!(seen.len(), 3);
        assert!(matches!(
            &seen[2],
            ClientMessage::RunLogRead {
                id,
                range: RunLogRange::Bytes {
                    offset: 3,
                    max_bytes: RUN_LOG_CHUNK_MAX
                }
            } if id == ID
        ));
        match driven.outcome {
            HostOutcome::Finished(f) => {
                let out = f.output.unwrap();
                assert_eq!(out.text, "ab\ncd\n");
                assert!(out.from_start);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_direct_run_finished_is_a_start_failure_without_a_log_read() {
        let mut info = finished_info(0);
        info.id = String::new();
        info.reason = Some(RunEnd::StartFailed);
        info.message = "program not found".into();
        for wait in [true, false] {
            let steps = vec![
                Step::Read,
                Step::Send(ServerMessage::RunFinished {
                    info: info.clone(),
                    changed_files: vec![],
                }),
            ];
            let (driven, started, seen) =
                drive_fake(current_version(), steps, wait, OutputMode::Tail(200)).await;
            assert!(started.is_empty());
            assert_eq!(seen.len(), 1, "no RunLogRead after a refused start");
            match driven.outcome {
                HostOutcome::Finished(f) => {
                    assert_eq!(f.info.reason, Some(RunEnd::StartFailed));
                    assert!(f.output.is_none());
                }
                other => panic!("unexpected {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn no_output_means_no_log_read() {
        let steps = vec![
            Step::Read,
            Step::Send(ServerMessage::RunStarted { id: ID.into() }),
            Step::Send(ServerMessage::RunFinished {
                info: finished_info(0),
                changed_files: vec![],
            }),
        ];
        let (driven, _, seen) =
            drive_fake(current_version(), steps, true, OutputMode::Tail(200)).await;
        assert_eq!(seen.len(), 1);
        assert!(matches!(driven.outcome, HostOutcome::Finished(f) if f.output.is_none()));
    }

    #[tokio::test]
    async fn no_wait_returns_at_run_started() {
        let steps = vec![
            Step::Read,
            Step::Send(ServerMessage::RunStarted { id: ID.into() }),
        ];
        let (driven, started, seen) =
            drive_fake(current_version(), steps, false, OutputMode::Tail(200)).await;
        assert!(matches!(
            &seen[0],
            ClientMessage::RunStart { wait: false, .. }
        ));
        assert_eq!(started, [ID]);
        assert_eq!(driven.outcome, HostOutcome::Started { id: ID.into() });
    }

    #[tokio::test]
    async fn an_old_server_gets_nothing_after_the_hello() {
        let (driven, started, seen) = drive_fake(
            codec::pack_version(0, 3, 0),
            vec![Step::Read],
            true,
            OutputMode::Tail(200),
        )
        .await;
        assert!(started.is_empty());
        assert!(seen.is_empty());
        let e = driven.error.expect("an error");
        assert!(matches!(e, ExchangeError::TooOld(_)));
        assert_eq!(
            describe_local_error(&e, &RUN),
            "the server on this machine is loomtty 0.3.0; run needs 0.4.0 or newer"
        );
        assert!(matches!(
            driven.outcome,
            HostOutcome::Failed { id: None, .. }
        ));
    }

    #[tokio::test]
    async fn a_drop_after_run_started_keeps_the_id() {
        let steps = vec![
            Step::Read,
            Step::Send(ServerMessage::RunStarted { id: ID.into() }),
            Step::Hangup,
        ];
        let (driven, started, _) =
            drive_fake(current_version(), steps, true, OutputMode::Tail(200)).await;
        assert_eq!(started, [ID]);
        assert!(matches!(
            driven.error,
            Some(ExchangeError::ClosedBeforeReply)
        ));
        let outcome = driven.with_error("connection closed".into());
        assert_eq!(
            outcome,
            HostOutcome::Failed {
                id: Some(ID.into()),
                message: "connection closed".into()
            }
        );
    }

    #[tokio::test]
    async fn a_silent_server_ends_a_log_read_at_the_reply_limit() {
        let (result, seen) = with_fake_server(current_version(), vec![Step::Read], async |conv| {
            conv.handshake().await.unwrap();
            let read = read_log(
                conv,
                ID,
                OutputMode::Tail(10),
                Some(Duration::from_millis(200)),
            );
            tokio::time::timeout(Duration::from_secs(10), read).await
        })
        .await;
        let result = result.expect("bounded by the reply limit");
        assert!(matches!(result, Err(ExchangeError::TimedOut(_))));
        assert_eq!(seen.len(), 1);
    }

    #[tokio::test]
    async fn a_drop_while_reading_the_log_keeps_the_result() {
        let steps = vec![
            Step::Read,
            Step::Send(ServerMessage::RunStarted { id: ID.into() }),
            Step::Send(ServerMessage::RunFinished {
                info: finished_info(10),
                changed_files: vec![],
            }),
            Step::Hangup,
        ];
        let (driven, _, _) =
            drive_fake(current_version(), steps, true, OutputMode::Tail(200)).await;
        assert!(driven.error.is_some());
        match driven.with_error("closed".into()) {
            HostOutcome::Finished(f) => {
                assert_eq!(f.output_error.as_deref(), Some("closed"));
                assert_eq!(f.info.exit_code, Some(0));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn server_errors_and_bad_ids_end_the_run_as_failed() {
        let steps = vec![
            Step::Read,
            Step::Send(ServerMessage::Error {
                message: "run: not implemented".into(),
            }),
        ];
        let (driven, _, _) =
            drive_fake(current_version(), steps, true, OutputMode::Tail(200)).await;
        assert_eq!(
            driven.outcome,
            HostOutcome::Failed {
                id: None,
                message: "run: not implemented".into()
            }
        );
        let steps = vec![
            Step::Read,
            Step::Send(ServerMessage::RunStarted {
                id: "../../x".into(),
            }),
        ];
        let (driven, started, _) =
            drive_fake(current_version(), steps, true, OutputMode::Tail(200)).await;
        assert!(started.is_empty());
        assert!(matches!(
            driven.outcome,
            HostOutcome::Failed { id: None, .. }
        ));
    }

    async fn wait_fake(version: u32, steps: Vec<Step>) -> (Driven, Vec<ClientMessage>) {
        with_fake_server_for(&RUN_WAIT, version, steps, async |conv| {
            wait_run(
                conv,
                ID,
                OutputMode::Tail(200),
                Some(Duration::from_secs(5)),
                |_| {},
            )
            .await
        })
        .await
    }

    #[tokio::test]
    async fn runs_wait_follows_a_run_like_run_does() {
        let steps = vec![
            Step::Read,
            Step::Send(ServerMessage::RunFinished {
                info: finished_info(10),
                changed_files: vec![],
            }),
            Step::Read,
            Step::Send(chunk(0, 10, "last line\n", true)),
        ];
        let (driven, seen) = wait_fake(current_version(), steps).await;
        assert!(driven.error.is_none());
        assert!(matches!(&seen[0], ClientMessage::RunWait { id } if id == ID));
        assert!(matches!(&seen[1], ClientMessage::RunLogRead { id, .. } if id == ID));
        match driven.outcome {
            HostOutcome::Finished(f) => {
                assert_eq!(f.info.exit_code, Some(0));
                assert_eq!(f.output.unwrap().text, "last line\n");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn runs_wait_reports_an_unknown_run_and_a_drop() {
        let steps = vec![
            Step::Read,
            Step::Send(ServerMessage::Error {
                message: "run: no run k3f9a2b8c1d0".into(),
            }),
        ];
        let (driven, _) = wait_fake(current_version(), steps).await;
        assert_eq!(
            driven.outcome,
            HostOutcome::Failed {
                id: Some(ID.into()),
                message: "run: no run k3f9a2b8c1d0".into()
            }
        );
        let (driven, _) = wait_fake(current_version(), vec![Step::Read, Step::Hangup]).await;
        assert!(matches!(
            driven.error,
            Some(ExchangeError::ClosedBeforeReply)
        ));
        assert!(matches!(
            driven.outcome,
            HostOutcome::Failed { id: Some(_), .. }
        ));
    }

    #[tokio::test]
    async fn runs_wait_needs_a_0_5_server() {
        let (driven, seen) = wait_fake(codec::pack_version(0, 4, 0), vec![Step::Read]).await;
        assert!(seen.is_empty(), "nothing after the hello");
        let e = driven.error.expect("an error");
        assert_eq!(
            describe_local_error(&e, &RUN_WAIT),
            "the server on this machine is loomtty 0.4.0; runs wait needs 0.5.0 or newer"
        );
    }

    fn pipe_chunk(stream: RunStream, offset: u64, data: &[u8], eof: bool) -> ServerMessage {
        ServerMessage::RunPipeChunk {
            id: ID.into(),
            stream,
            offset,
            data: data.to_vec(),
            eof,
        }
    }

    #[tokio::test]
    async fn a_pipe_run_reads_both_streams_whole() {
        let mut info = finished_info(0);
        info.streams = Some(loom_protocol::message::RunStreams {
            stdout_bytes: 4,
            stderr_bytes: 2,
        });
        let steps = vec![
            Step::Read,
            Step::Send(ServerMessage::RunStarted { id: ID.into() }),
            Step::Send(ServerMessage::RunFinished {
                info,
                changed_files: vec![],
            }),
            Step::Read,
            Step::Send(pipe_chunk(RunStream::Stdout, 0, &[0xff, b'a'], false)),
            Step::Read,
            Step::Send(pipe_chunk(RunStream::Stdout, 2, &[0x00, 0x80], true)),
            Step::Read,
            Step::Send(pipe_chunk(RunStream::Stderr, 0, b"e\n", true)),
        ];
        let mut piped = spec();
        piped.pipe = Some(true);
        let (driven, seen) =
            with_fake_server_for(&RUN_PIPE, current_version(), steps, async |conv| {
                drive(
                    conv,
                    piped,
                    true,
                    // Ignored for a pipe run.
                    OutputMode::Tail(0),
                    Some(Duration::from_secs(5)),
                    |_| {},
                    |_| {},
                )
                .await
            })
            .await;
        assert!(driven.error.is_none());
        assert!(matches!(&seen[0], ClientMessage::RunStart { spec, .. } if spec.is_pipe()));
        assert!(matches!(
            &seen[2],
            ClientMessage::RunPipeRead {
                stream: RunStream::Stdout,
                offset: 2,
                ..
            }
        ));
        match driven.outcome {
            HostOutcome::Finished(f) => {
                assert!(f.output.is_none());
                let pipe = f.pipe.unwrap();
                assert_eq!(pipe.stdout, [0xff, b'a', 0x00, 0x80]);
                assert_eq!(pipe.stderr, b"e\n");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_empty_stream_is_not_read() {
        let mut info = finished_info(0);
        info.streams = Some(loom_protocol::message::RunStreams {
            stdout_bytes: 0,
            stderr_bytes: 1,
        });
        let steps = vec![
            Step::Read,
            Step::Send(ServerMessage::RunFinished {
                info,
                changed_files: vec![],
            }),
            Step::Read,
            Step::Send(pipe_chunk(RunStream::Stderr, 0, b"x", true)),
        ];
        let (driven, seen) = wait_fake(current_version(), steps).await;
        assert_eq!(seen.len(), 2);
        assert!(matches!(
            &seen[1],
            ClientMessage::RunPipeRead {
                stream: RunStream::Stderr,
                ..
            }
        ));
        match driven.outcome {
            HostOutcome::Finished(f) => {
                let pipe = f.pipe.unwrap();
                assert!(pipe.stdout.is_empty());
                assert_eq!(pipe.stderr, b"x");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn pipe_needs_a_0_5_server() {
        let (driven, seen) = with_fake_server_for(
            &RUN_PIPE,
            codec::pack_version(0, 4, 0),
            vec![Step::Read],
            async |conv| {
                drive(
                    conv,
                    spec(),
                    true,
                    OutputMode::Tail(200),
                    Some(Duration::from_secs(5)),
                    |_| {},
                    |_| {},
                )
                .await
            },
        )
        .await;
        assert!(seen.is_empty(), "nothing after the hello");
        assert_eq!(
            describe_local_error(&driven.error.expect("an error"), &RUN_PIPE),
            "the server on this machine is loomtty 0.4.0; --pipe needs 0.5.0 or newer"
        );
    }
}
