//! loomtty client core.
//!
//! This crate ships two binaries that share all of the logic below:
//! - `loomtty` (`src/main.rs`) — console subsystem, the CLI entry point.
//! - `loomtty-gui` (`src/bin/loomtty-gui.rs`) — Windows GUI subsystem, what
//!   Start Menu / desktop shortcuts launch so no console window appears.
//!
//! Both call [`init_logging`] then [`run`]. Keeping the GUI launcher in a
//! separate, console-less binary (the approach WezTerm uses) is what lets the
//! desktop shortcut open the window without flashing a terminal, while the CLI
//! binary keeps the console subsystem so `loomtty init` (interactive) and
//! `loomtty web` (foreground) behave correctly.

mod app;
pub mod cli;
mod connection;
mod control;
mod grid;
mod init;
#[cfg(target_os = "macos")]
mod macos;
mod peer;
mod recent_hosts;
mod remote_kcp;
mod rpc;
mod run;

/// Headless entry points for tools and benchmarks that drive a remote
/// connection with the real client code (e.g. `examples/remote_echo.rs`).
pub mod remote_tools {
    pub use crate::connection::connect_remote;
    pub use crate::remote_kcp::RemoteTransportOptions;
    pub use loom_app::app::{DisconnectReason, ServerEvent};
    pub use loom_config::schema::RemoteTransport;
}
use loom_ssh::validate as remote_validate;
mod web;

use anyhow::Result;
use app::App;
use cli::CliCommand;
use loom_config::config::LoomConfig;
use loom_protocol::message::{CapturePaneOpts, ClientMessage};
use std::path::PathBuf;
use winit::event_loop::EventLoop;

#[derive(Debug, Clone, PartialEq, Eq)]
struct SessionLaunchChoice {
    session_name: String,
    remembers_last_session: bool,
}

/// Initialize the env-logger. Shared by both binaries.
pub fn init_logging() {
    env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("info,wgpu_hal=warn,wgpu_core=warn,naga=warn"),
    )
    .init();
}

/// Run a resolved CLI command: dispatch non-GUI subcommands, otherwise launch
/// the GUI client (local session or remote attach).
pub fn run(cli: CliCommand) -> Result<()> {
    let explicit_window = !matches!(&cli, CliCommand::Default);
    // Handle non-GUI commands first
    match cli {
        #[cfg(target_os = "macos")]
        CliCommand::AppIntentsMetadata => {
            print!(
                "{}",
                macos::app_intents_metadata().map_err(anyhow::Error::msg)?
            );
            return Ok(());
        }
        CliCommand::Init => {
            return init::run_init();
        }
        CliCommand::List { all } => {
            return control::run_control_command(ClientMessage::ListSessions { all }, false);
        }
        CliCommand::Kill { session_name } => {
            return control::run_control_command(
                ClientMessage::KillSession { session_name },
                false,
            );
        }
        CliCommand::KillServer => {
            return control::run_control_command(ClientMessage::KillServer, false);
        }
        CliCommand::Msg { subcommand, json } => {
            use cli::MsgSubcommand;
            let msg = match subcommand {
                MsgSubcommand::SendKeys {
                    session_name,
                    pane_id,
                    keys,
                } => ClientMessage::SendKeys {
                    session_name,
                    pane_id,
                    keys: keys.into_bytes(),
                },
                MsgSubcommand::ListPanes { session_name } => {
                    ClientMessage::ListPanes { session_name }
                }
                MsgSubcommand::Info { session_name } => {
                    ClientMessage::GetSessionInfo { session_name }
                }
                MsgSubcommand::FocusPane {
                    session_name,
                    pane_id,
                } => ClientMessage::FocusPaneById {
                    session_name,
                    pane_id,
                },
                MsgSubcommand::ClosePane {
                    session_name,
                    pane_id,
                } => ClientMessage::ClosePaneById {
                    session_name,
                    pane_id,
                },
                MsgSubcommand::CreatePane { session_name } => {
                    ClientMessage::CreatePaneIn { session_name }
                }
                MsgSubcommand::GetLayout { session_name } => {
                    ClientMessage::GetLayout { session_name }
                }
                MsgSubcommand::RunCommand {
                    session_name,
                    command,
                    cwd,
                    wait,
                } => ClientMessage::RunCommand {
                    session_name,
                    command,
                    cwd,
                    wait,
                },
                MsgSubcommand::CapturePane {
                    session_name,
                    pane_id,
                    scrollback_rows,
                    join_wrapped,
                    preserve_trailing_spaces,
                } => ClientMessage::CapturePane {
                    session_name,
                    pane_id,
                    opts: CapturePaneOpts {
                        scrollback_rows,
                        join_wrapped,
                        preserve_trailing_spaces,
                    },
                },
                MsgSubcommand::ListPrompts {
                    session_name,
                    pane_id,
                } => ClientMessage::ListPrompts {
                    session_name,
                    pane_id,
                },
            };
            // `run-command --wait` blocks until the spawned process exits and
            // propagates its exit code, so it uses the dedicated wait-aware
            // path (no 10s cap) rather than the one-shot control command.
            if let ClientMessage::RunCommand { wait: true, .. } = &msg {
                return control::run_command_wait(msg, json);
            }
            return control::run_control_command(msg, json);
        }
        CliCommand::Peer { subcommand, json } => {
            let mut config = LoomConfig::load()?;
            sanitize_remote_hosts(&mut config);
            // `peer` owns its exit status (3 = empty / timeout, 4 =
            // preempted), so it reports its own errors and exits here.
            std::process::exit(peer::run(subcommand, json, &config));
        }
        CliCommand::Run(args) => {
            // `run` exits with the command's own status (or 124-126), so a
            // configuration error is a loomtty-side failure (125), never
            // an exit status the command could have returned.
            let mut config = run::load_config_or_exit(run::EXIT_LOOMTTY);
            sanitize_remote_hosts(&mut config);
            std::process::exit(run::run(args, &config));
        }
        CliCommand::Runs { subcommand } => {
            let mut config = run::load_config_or_exit(1);
            sanitize_remote_hosts(&mut config);
            std::process::exit(run::runs(subcommand, &config));
        }
        CliCommand::Delete { session_name } => {
            let dir = loom_protocol::transport::state_dir();
            match loom_session::restore::delete_session(&session_name, &dir) {
                Ok(()) => println!("deleted session '{session_name}'"),
                Err(e) => eprintln!("failed to delete session '{session_name}': {e}"),
            }
            return Ok(());
        }
        CliCommand::Template { subcommand } => {
            use cli::TemplateSubcommand;
            match subcommand {
                TemplateSubcommand::List => {
                    return control::run_control_command(ClientMessage::ListTemplates, false);
                }
                TemplateSubcommand::Apply {
                    template_name,
                    session_name,
                } => {
                    let session = session_name.unwrap_or_else(|| {
                        let existing = loom_session::restore::list_sessions(
                            &loom_protocol::transport::state_dir(),
                        )
                        .unwrap_or_default();
                        loom_session::names::unique_name(&existing)
                    });
                    return control::run_control_command(
                        ClientMessage::ApplyTemplate {
                            template_name,
                            session_name: session,
                        },
                        false,
                    );
                }
                TemplateSubcommand::Save {
                    template_name,
                    session_name,
                } => {
                    return control::run_control_command(
                        ClientMessage::SaveTemplate {
                            template_name,
                            session_name,
                        },
                        false,
                    );
                }
            }
        }
        CliCommand::Web {
            port,
            bind,
            token,
            static_dir,
            open,
        } => {
            return web::run_web(port, bind, token, static_dir, open);
        }
        _ => {}
    }

    // Handle remote connection separately (no local server spawn)
    if let CliCommand::Remote {
        host,
        session_name,
        port,
        ssh_port,
        transport,
    } = cli
    {
        let mut config = LoomConfig::load()?;
        sanitize_remote_hosts(&mut config);
        // Unspecified --port / --ssh-port come from the matching saved host,
        // so `loomtty remote <name>` or `loomtty remote user@host` honours
        // `[[remote.hosts]]` instead of silently dialing the default port.
        let (host, port, ssh_port) =
            resolve_remote_target(&config.remote.hosts, host, port, ssh_port);

        if let Err(e) = remote_validate::validate_fields(&host, port, ssh_port) {
            eprintln!("error: invalid remote target: {e}");
            std::process::exit(2);
        }

        let session_name = session_name.unwrap_or_else(|| {
            // For remote connections, probe the remote server for existing sessions
            // and attach to the most recently active one.  Generating a random local
            // name would create a new session on the remote every time.
            let remote_sessions =
                crate::connection::probe_remote_sessions_blocking(&host, port, ssh_port);
            if let Some(first) = remote_sessions.first() {
                log::info!("attaching to existing remote session: {}", first);
                first.clone()
            } else {
                // No sessions on remote — use "default" (deterministic, not random).
                "default".to_string()
            }
        });

        log::info!(
            "config: font={} size={}, remote={}:{}, session={}",
            config.font.family,
            config.font.size,
            host,
            port,
            session_name
        );
        remember_last_session(&session_name);

        let event_loop = create_event_loop()?;
        let mut app = App::new(config, session_name);
        app.event_loop_proxy = Some(event_loop.create_proxy());
        app.core.recent_hosts = recent_hosts::load();
        app.core
            .set_connection_target(Some(app::RemoteConnectionConfig {
                host,
                port,
                ssh_port,
            }));
        // `--transport` applies to every remote connection of this process.
        app.transport_override = transport.and_then(|t| t.parse().ok());
        // Recent-host recording is deferred to connect_remote_session()
        // so that only successfully initiated connections get persisted.
        run_gui(event_loop, app, explicit_window)?;
        return Ok(());
    }

    // Resolve session name
    let launch = resolve_session_launch(cli);
    let session_name = launch.session_name;

    if !loom_config::config::config_path().exists() {
        eprintln!(
            "warning: No config file found. Run `loomtty init` to set up your configuration."
        );
    }
    let mut config = LoomConfig::load()?;
    sanitize_remote_hosts(&mut config);
    log::info!(
        "config: font={} size={}, session={}",
        config.font.family,
        config.font.size,
        session_name
    );
    if launch.remembers_last_session {
        remember_last_session(&session_name);
    }

    let event_loop = create_event_loop()?;
    let mut app = App::new(config, session_name);
    app.event_loop_proxy = Some(event_loop.create_proxy());
    app.core.recent_hosts = recent_hosts::load();
    run_gui(event_loop, app, explicit_window)?;
    Ok(())
}

fn last_session_path() -> PathBuf {
    loom_protocol::transport::state_dir().join("last-session")
}

/// Drop any `[[remote.hosts]]` entries whose fields would be rejected at
/// connect time. We log a warning per bad entry but never refuse to start —
/// a broken config section shouldn't prevent local sessions from working.
fn sanitize_remote_hosts(config: &mut LoomConfig) {
    config.remote.hosts.retain(|h| {
        match remote_validate::validate_fields(&h.host, h.port, h.ssh_port) {
            Ok(()) => true,
            Err(e) => {
                log::warn!(
                    "config: dropping invalid [[remote.hosts]] entry {:?} ({}:{}): {e}",
                    h.name,
                    h.host,
                    h.port
                );
                false
            }
        }
    });
}

/// Resolve a `loomtty remote` target against the saved `[[remote.hosts]]`.
///
/// `host` may be a saved entry's `name` (replaced by its `host`) or an SSH
/// target matching an entry's `host`. Explicit `--port` / `--ssh-port` always
/// win; otherwise the matched entry's values are used, else the defaults.
fn resolve_remote_target(
    hosts: &[loom_config::schema::RemoteHostConfig],
    host: String,
    port: Option<u16>,
    ssh_port: Option<u16>,
) -> (String, u16, u16) {
    let saved = hosts
        .iter()
        .find(|h| h.name == host)
        .or_else(|| hosts.iter().find(|h| h.host == host));
    match saved {
        Some(h) => (
            h.host.clone(),
            port.unwrap_or(h.port),
            ssh_port.unwrap_or(h.ssh_port),
        ),
        None => (
            host,
            port.unwrap_or(loom_protocol::transport::DEFAULT_REMOTE_PORT),
            ssh_port.unwrap_or(22),
        ),
    }
}

fn resolve_session_launch(cli: CliCommand) -> SessionLaunchChoice {
    match cli {
        CliCommand::Default => choose_default_session(),
        CliCommand::New => choose_new_session(),
        CliCommand::OpenSession { session_name } => SessionLaunchChoice {
            session_name: validated_session_name(session_name),
            remembers_last_session: true,
        },
        CliCommand::Attach { session_name } => choose_existing_session(session_name),
        _ => unreachable!(),
    }
}

fn choose_default_session() -> SessionLaunchChoice {
    choose_local_session(None)
}

fn choose_local_session(preferred: Option<&str>) -> SessionLaunchChoice {
    let state_dir = loom_protocol::transport::state_dir();
    let saved = loom_session::restore::list_sessions(&state_dir).unwrap_or_default();
    let active = control::query_active_sessions();
    if let Some(name) = preferred
        && default_session_candidate(&state_dir, name)
        && active.iter().chain(&saved).any(|s| s == name)
    {
        return SessionLaunchChoice {
            session_name: name.to_string(),
            remembers_last_session: true,
        };
    }
    pick_default_session(&active, read_last_session(), &saved, |name| {
        default_session_candidate(&state_dir, name)
    })
}

/// The most recent running session (`active`, without ephemeral ones),
/// else the remembered last session if it is saved, else a new name.
///
/// A remembered session that only runs is not taken: a running ordinary
/// session is in `active` already, and what is left is an ephemeral one
/// (such as `loomtty run`'s, once attached by name), which is never
/// picked automatically.
fn pick_default_session(
    active: &[String],
    remembered: Option<String>,
    saved: &[String],
    candidate: impl Fn(&str) -> bool,
) -> SessionLaunchChoice {
    if let Some(name) = active.iter().find(|name| candidate(name)) {
        log::info!("attaching to most recent session: {name}");
        return SessionLaunchChoice {
            session_name: name.clone(),
            remembers_last_session: true,
        };
    }

    if let Some(name) = remembered
        .filter(|name| candidate(name) && saved.iter().any(|saved_name| saved_name == name))
    {
        log::info!("attaching to last local session: {name}");
        return SessionLaunchChoice {
            session_name: name,
            remembers_last_session: true,
        };
    }

    let session_name = loom_session::names::unique_name(saved);
    log::info!("creating new session: {session_name}");
    SessionLaunchChoice {
        session_name,
        remembers_last_session: true,
    }
}

fn default_session_candidate(_state_dir: &std::path::Path, _name: &str) -> bool {
    #[cfg(target_os = "macos")]
    {
        !macos::quick_terminal::session::is_quick_session(_state_dir, _name)
    }
    #[cfg(not(target_os = "macos"))]
    true
}

fn choose_new_session() -> SessionLaunchChoice {
    let existing = loom_session::restore::list_sessions(&loom_protocol::transport::state_dir())
        .unwrap_or_default();
    let session_name = loom_session::names::unique_name(&existing);
    log::info!("creating new session: {session_name}");
    SessionLaunchChoice {
        session_name,
        remembers_last_session: true,
    }
}

fn choose_existing_session(session_name: String) -> SessionLaunchChoice {
    let session_name = validated_session_name(session_name);
    let state_dir = loom_protocol::transport::state_dir();
    let saved = loom_session::restore::list_sessions(&state_dir).unwrap_or_default();
    let has_saved = saved.iter().any(|name| name == &session_name);
    let has_running = !has_saved && session_is_running(&session_name);
    if !has_saved && !has_running {
        if is_run_session(&session_name) {
            eprintln!(
                "no run is active: session '{session_name}' appears while `loomtty run` commands run.
Use `loomtty runs ls` to list runs."
            );
            std::process::exit(1);
        }
        eprintln!(
            "session '{}' does not exist.\nUse `loomtty ls` to list sessions, or `loomtty {}` to create it.",
            session_name, session_name
        );
        std::process::exit(1);
    }

    SessionLaunchChoice {
        session_name,
        remembers_last_session: true,
    }
}

fn validated_session_name(session_name: String) -> String {
    if let Err(e) = loom_session::names::validate_name(&session_name) {
        eprintln!("invalid session name: {e}");
        std::process::exit(2);
    }
    session_name
}

/// Whether `name` is the session `loomtty run` opens its panes in.
fn is_run_session(name: &str) -> bool {
    let run_session = LoomConfig::load()
        .map(|config| config.run.session)
        .unwrap_or_else(|_| loom_session::run::DEFAULT_RUN_SESSION.to_string());
    name == run_session
}

fn session_is_running(session_name: &str) -> bool {
    control::session_exists_on_server(session_name)
}

fn read_last_session() -> Option<String> {
    let path = last_session_path();
    let name = std::fs::read_to_string(path).ok()?.trim().to_string();
    if name.is_empty() { None } else { Some(name) }
}

fn remember_last_session(session_name: &str) {
    let path = last_session_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, session_name);
}

fn create_event_loop() -> Result<EventLoop<()>> {
    let mut builder = EventLoop::builder();
    #[cfg(target_os = "macos")]
    {
        use winit::platform::macos::EventLoopBuilderExtMacOS;
        builder.with_default_menu(false);
        // AppKit may launch us in the background for an App Intent query.
        // Foreground activation belongs to MacApplication's launch/action
        // handling, after it knows why the application was launched.
        builder.with_activate_ignoring_other_apps(false);
    }
    Ok(builder.build()?)
}

fn run_gui(event_loop: EventLoop<()>, app: App, _explicit_window: bool) -> Result<()> {
    #[cfg(target_os = "macos")]
    macos::prepare_launch_directory();
    #[cfg(target_os = "macos")]
    let mut app = macos::MacApplication::new(app, event_loop.create_proxy(), _explicit_window);
    #[cfg(not(target_os = "macos"))]
    let mut app = app;
    event_loop.run_app(&mut app)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn saved_host(
        name: &str,
        host: &str,
        port: u16,
        ssh_port: u16,
    ) -> loom_config::schema::RemoteHostConfig {
        loom_config::schema::RemoteHostConfig::new(name, host, port, ssh_port)
    }

    #[test]
    fn remote_target_uses_saved_host_by_name() {
        let hosts = vec![saved_host("laptop", "me@10.0.0.2", 7898, 2222)];
        assert_eq!(
            resolve_remote_target(&hosts, "laptop".into(), None, None),
            ("me@10.0.0.2".to_string(), 7898, 2222)
        );
    }

    #[test]
    fn remote_target_uses_saved_host_by_address_and_flags_win() {
        let hosts = vec![saved_host("laptop", "me@10.0.0.2", 7898, 2222)];
        assert_eq!(
            resolve_remote_target(&hosts, "me@10.0.0.2".into(), None, None),
            ("me@10.0.0.2".to_string(), 7898, 2222)
        );
        assert_eq!(
            resolve_remote_target(&hosts, "me@10.0.0.2".into(), Some(7000), Some(22)),
            ("me@10.0.0.2".to_string(), 7000, 22)
        );
    }

    #[test]
    fn remote_target_falls_back_to_defaults() {
        assert_eq!(
            resolve_remote_target(&[], "me@host".into(), None, None),
            (
                "me@host".to_string(),
                loom_protocol::transport::DEFAULT_REMOTE_PORT,
                22
            )
        );
    }

    fn choose_default_session_for_test(
        active_sessions: Vec<&str>,
        remembered: Option<&str>,
        saved_sessions: Vec<&str>,
    ) -> SessionLaunchChoice {
        let owned = |names: Vec<&str>| names.into_iter().map(str::to_owned).collect::<Vec<_>>();
        pick_default_session(
            &owned(active_sessions),
            remembered.map(str::to_owned),
            &owned(saved_sessions),
            |_| true,
        )
    }

    #[test]
    fn default_launch_never_falls_back_to_a_remembered_run_session() {
        // `loomtty attach jobs` remembered the run session; it is running
        // but not saved and not in the (ephemeral-free) active list.
        let launch = choose_default_session_for_test(Vec::new(), Some("jobs"), vec!["main"]);
        assert_ne!(launch.session_name, "jobs");
        assert_ne!(launch.session_name, "main");
        let launch = choose_default_session_for_test(Vec::new(), Some("main"), vec!["main"]);
        assert_eq!(launch.session_name, "main");
    }

    #[test]
    fn validated_session_name_returns_input() {
        assert_eq!(validated_session_name("ops".into()), "ops");
    }

    #[test]
    fn run_launch_preserves_requested_name() {
        assert_eq!(
            resolve_session_launch(CliCommand::OpenSession {
                session_name: "ops".into(),
            }),
            SessionLaunchChoice {
                session_name: "ops".into(),
                remembers_last_session: true,
            }
        );
    }

    #[test]
    fn new_launch_remembers_last_session() {
        let launch = choose_new_session();
        assert!(launch.remembers_last_session);
        assert!(!launch.session_name.is_empty());
    }

    #[test]
    fn remember_choice_tracks_flag() {
        let launch = SessionLaunchChoice {
            session_name: "saved".into(),
            remembers_last_session: true,
        };
        assert!(launch.remembers_last_session);
    }

    #[test]
    fn default_launch_prefers_running_session_before_remembered_session() {
        assert_eq!(
            choose_default_session_for_test(
                vec!["running-now"],
                Some("remembered-old"),
                vec!["remembered-old"],
            ),
            SessionLaunchChoice {
                session_name: "running-now".into(),
                remembers_last_session: true,
            }
        );
    }
}
