pub(crate) mod client;
mod connection;
mod damage;
#[cfg(test)]
mod kcp_tests;
mod relay;
pub(crate) mod server;
pub(crate) mod session;
mod tick;
#[cfg(unix)]
mod unix_socket;
mod web;

use anyhow::{Context, Result};
use loom_protocol::transport;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(unix)]
use tokio::net::UnixListener;
#[cfg(windows)]
use tokio::net::windows::named_pipe::ServerOptions;
use tokio::sync::{Mutex, Notify};

use server::Server;

fn parse_cursor_shape_config(name: &str) -> u8 {
    use loom_protocol::message::{
        CURSOR_BEAM, CURSOR_BLOCK, CURSOR_HOLLOW_BLOCK, CURSOR_UNDERLINE,
    };
    match name.trim().to_ascii_lowercase().as_str() {
        "beam" | "bar" | "ibeam" => CURSOR_BEAM,
        "underline" | "underscore" => CURSOR_UNDERLINE,
        "hollow_block" | "hollow" => CURSOR_HOLLOW_BLOCK,
        // Empty string (or any unknown value) means "use the alacritty default".
        _ => CURSOR_BLOCK,
    }
}

/// Shared daemon state returned by `prepare_daemon_with`.
pub struct DaemonState {
    pub state: Arc<Mutex<Server>>,
    pub shutdown: Arc<Notify>,
    /// Set to true when the daemon loop exits (for any reason).
    /// The tray thread checks this to know when to exit.
    pub server_exited: Arc<AtomicBool>,
    input_notify: Arc<Notify>,
    #[cfg(unix)]
    listener: UnixListener,
    // Keep ownership through graceful shutdown and socket removal, including
    // after run_daemon_loop moves the listener out of this state.
    #[cfg(unix)]
    _socket_lock: std::fs::File,
    #[cfg(windows)]
    pipe_name: String,
    #[cfg(windows)]
    pipe_server: tokio::net::windows::named_pipe::NamedPipeServer,
    config: loom_config::config::LoomConfig,
    /// True when `[web]` came from explicit `--web*` flags (`loomtty web`)
    /// rather than the on-disk config. The gateway is then the point of the
    /// run, so failing to start it is fatal; otherwise it is an optional
    /// add-on and a failure only disables it.
    web_required: bool,
}

/// Initialize the server, bind the socket, start tick loop and signal
/// handlers. Returns shared state for `run_daemon_loop` or the tray.
///
/// `config_override` injects an already-built config instead of loading
/// from disk — used by the `loomtty web` command / `--web*` server flags
/// to override `[web]` settings in memory. `None` loads from disk.
pub async fn prepare_daemon_with(
    config_override: Option<loom_config::config::LoomConfig>,
) -> Result<DaemonState> {
    let web_required = config_override.is_some();
    let config = match config_override {
        Some(c) => c,
        None => loom_config::config::LoomConfig::load()?,
    };
    let shell = config.terminal.shell.clone();

    // Apply user's preferred cursor shape as alacritty's default. TUI apps
    // (vim/neovim/etc.) that send DECSCUSR will still override this per-mode;
    // it only fills in when no app override is active.
    loom_term::pane::set_default_cursor_shape(parse_cursor_shape_config(
        &config.terminal.cursor_shape,
    ));

    match crate::shell_integration::ensure_integration_dir() {
        Ok(dir) => {
            unsafe { std::env::set_var("LOOM_SHELL_INTEGRATION_DIR", &dir) };
            log::info!("shell integration scripts at {}", dir.display());
        }
        Err(e) => {
            log::warn!("failed to write shell integration scripts: {e}");
        }
    }

    let sock_path = transport::server_socket_path();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        // Create parent directory with restrictive permissions atomically:
        // set umask before mkdir so the directory is never world-accessible.
        if let Some(parent) = sock_path.parent() {
            let old_umask = unsafe { libc::umask(0o077) };
            let mkdir_result = std::fs::create_dir_all(parent);
            unsafe { libc::umask(old_umask) };
            mkdir_result?;

            // Verify permissions are correct (defense-in-depth against pre-existing dirs)
            let meta = std::fs::metadata(parent)?;
            let mode = meta.permissions().mode() & 0o777;
            if mode & 0o077 != 0 {
                std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
            }
        }
    }
    #[cfg(windows)]
    if let Some(parent) = sock_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    #[cfg(unix)]
    let (listener, socket_lock) = {
        let (listener, lock) = unix_socket::bind(&sock_path)
            .with_context(|| format!("cannot own server socket {}", sock_path.display()))?;
        (UnixListener::from_std(listener)?, lock)
    };
    #[cfg(windows)]
    let pipe_name = transport::server_pipe_name();
    #[cfg(windows)]
    let pipe_server = ServerOptions::new()
        .first_pipe_instance(true)
        .reject_remote_clients(true)
        .create(&pipe_name)?;

    #[cfg(unix)]
    log::info!("loomtty-server listening on {}", sock_path.display());
    #[cfg(windows)]
    log::info!("loomtty-server listening on {}", pipe_name);

    let theme = &config.theme;
    let parse = loom_term::pane::TerminalColors::parse_hex;
    let terminal_colors = loom_term::pane::TerminalColors {
        ansi: [
            parse(&theme.black),
            parse(&theme.red),
            parse(&theme.green),
            parse(&theme.yellow),
            parse(&theme.blue),
            parse(&theme.magenta),
            parse(&theme.cyan),
            parse(&theme.white),
            parse(&theme.bright_black),
            parse(&theme.bright_red),
            parse(&theme.bright_green),
            parse(&theme.bright_yellow),
            parse(&theme.bright_blue),
            parse(&theme.bright_magenta),
            parse(&theme.bright_cyan),
            parse(&theme.bright_white),
        ],
        foreground: parse(&theme.foreground),
        background: parse(&theme.background),
        cursor: parse(&theme.foreground),
    };
    let mut server = Server::new(&shell, config.appearance.column_gap, terminal_colors);
    // Resolve the new-pane sizing policy (explicit `default_column_width`
    // override, or the Fixed/Dynamic half-vs-full choice). Dynamic mode is
    // applied per-pane against the live viewport inside the session.
    server.column_sizing = config.layout.column_sizing();
    server.pane_inset = (config.appearance.padding + config.appearance.border_width) * 2.0;
    server.idle_timeout = std::time::Duration::from_secs(config.server.idle_timeout_secs);
    server.session_config = config.session.clone();
    server.peer.host = config.peer.host.clone();
    server
        .runs
        .configure(&config.run.session, config.run.keep_days);
    // Runs a previous server left unfinished are marked ServerRestarted;
    // expired logs and records go.
    server.runs.startup_scan();
    let shutdown = Arc::new(Notify::new());
    let input_notify = Arc::new(Notify::new());

    // Wire PTY output → tick loop wakeup via the same Notify
    let pty_wake = input_notify.clone();
    server.pty_notify = Some(Arc::new(move || pty_wake.notify_one()));

    let state = Arc::new(Mutex::new(server));
    // Run preparation and finishing threads report back through this.
    state.lock().await.runs.handle = Arc::downgrade(&state);

    // Spawn tick loop
    let tick_state = state.clone();
    let tick_shutdown = shutdown.clone();
    let tick_input_notify = input_notify.clone();
    let frame_interval = std::time::Duration::from_millis(config.render.frame_interval_ms.max(1));
    tokio::spawn(async move {
        tick::run_tick_loop(tick_state, tick_shutdown, tick_input_notify, frame_interval).await;
    });

    // Signal handling
    let signal_state = state.clone();
    let signal_shutdown = shutdown.clone();
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let mut sigterm =
                signal(SignalKind::terminate()).expect("failed to register SIGTERM handler");
            let mut sigint =
                signal(SignalKind::interrupt()).expect("failed to register SIGINT handler");
            let mut sighup =
                signal(SignalKind::hangup()).expect("failed to register SIGHUP handler");
            loop {
                tokio::select! {
                    _ = sigterm.recv() => {
                        log::info!("received SIGTERM");
                        break;
                    }
                    _ = sigint.recv() => {
                        log::info!("received SIGINT");
                        break;
                    }
                    _ = sighup.recv() => {
                        log::info!("received SIGHUP, ignoring");
                    }
                }
            }
            connection::graceful_shutdown(&signal_state).await;
            signal_shutdown.notify_one();
        }
        #[cfg(windows)]
        {
            let _ = tokio::signal::ctrl_c().await;
            log::info!("received Ctrl-C");
            connection::graceful_shutdown(&signal_state).await;
            signal_shutdown.notify_one();
        }
    });

    Ok(DaemonState {
        state,
        shutdown,
        server_exited: Arc::new(AtomicBool::new(false)),
        input_notify,
        #[cfg(unix)]
        listener,
        #[cfg(unix)]
        _socket_lock: socket_lock,
        #[cfg(windows)]
        pipe_name,
        #[cfg(windows)]
        pipe_server,
        config,
        web_required,
    })
}

/// Run the accept loop. Call after `prepare_daemon_with`.
pub async fn run_daemon_loop(mut ds: DaemonState) -> Result<()> {
    let state = ds.state;
    let shutdown = ds.shutdown;
    // Tell the tray thread we're gone on EVERY exit path — including an
    // early `?` — or a failed daemon leaves a live tray process behind with
    // no listener, which clients then mistake for "not running" and
    // respawn over.
    let _exited_guard = SetOnDrop(ds.server_exited);
    let input_notify = ds.input_notify;
    // Connections lent to `loomtty run` / `runs` / `peer` (`RelayOpen`).
    let pool = relay::Pool::new(relay::ssh_opener());
    #[cfg(unix)]
    let listener = ds.listener;
    #[cfg(windows)]
    let pipe_name = ds.pipe_name;
    #[cfg(windows)]
    let mut pipe_server = ds.pipe_server;

    // The local socket above is the core; the remote TCP listener and the
    // web gateway are optional add-ons. A failure to start one (typically a
    // port another program already holds) disables just that add-on and
    // logs why, instead of taking every local terminal down with it. The
    // exception is an explicitly requested gateway (`loomtty web`), where
    // the gateway is the whole point and failing loudly is correct.
    let tcp_listener = if ds.config.remote.enabled {
        match bind_remote_listener(ds.config.remote.port).await {
            Ok(tcp) => Some(tcp),
            Err(e) => {
                log::error!("remote listener disabled: {e:#}");
                None
            }
        }
    } else {
        None
    };

    // Optional UDP (KCP) data path for remote clients. Like the listeners
    // above it is an add-on: a bind failure disables only KCP (clients in
    // `auto` mode then stay on the SSH stream).
    let kcp_hub = if tcp_listener.is_some() && ds.config.remote.kcp.enabled {
        match start_kcp_hub(&ds.config.remote.kcp) {
            Ok(hub) => {
                state.lock().await.kcp_hub = Some(hub.clone());
                Some(hub)
            }
            Err(e) => {
                log::error!("kcp transport disabled: {e:#}");
                None
            }
        }
    } else {
        None
    };

    // Web gateway: serve the SPA + the authenticated `/ws` upgrade on the
    // `[web]` port via an axum app on its own task. Its graceful shutdown
    // rides a dedicated Notify (not the master `shutdown`, whose
    // `notify_one` would otherwise be stolen from the accept loop),
    // triggered when this function returns by ANY path — normal shutdown,
    // an early `?` from the accept loop, or an unwind — via the drop guard
    // below (so the serve task can never be left waiting on
    // `serve_shutdown.notified()`).
    let web_shutdown = Arc::new(Notify::new());
    let _web_shutdown_guard = NotifyOnDrop(web_shutdown.clone());
    if ds.config.web.enabled {
        // Port collision check (runtime gate; schema-level can't see across
        // RemoteConfig and WebConfig with derive-Validate).
        let started = if ds.config.remote.enabled && ds.config.remote.port == ds.config.web.port {
            Err(anyhow::anyhow!(
                "remote.port and web.port are both {} — pick distinct ports",
                ds.config.web.port,
            ))
        } else {
            start_web_gateway(
                &mut ds.config.web,
                state.clone(),
                shutdown.clone(),
                input_notify.clone(),
                web_shutdown.clone(),
            )
            .await
        };
        if let Err(e) = started {
            if ds.web_required {
                return Err(e);
            }
            log::error!("web gateway disabled: {e:#}");
        }
    }

    loop {
        #[cfg(unix)]
        {
            tokio::select! {
                result = listener.accept() => {
                    let (stream, _) = match result {
                        Ok(v) => v,
                        Err(e) => {
                            // Transient errors (EMFILE/ENFILE/ECONNABORTED)
                            // must not tear down the accept loop — log and
                            // keep accepting.
                            log::warn!("unix accept failed: {e}");
                            continue;
                        }
                    };
                    // Verify peer UID matches our UID (SO_PEERCRED / getpeereid)
                    match stream.peer_cred() {
                        Ok(cred) => {
                            let my_uid = unsafe { libc::getuid() };
                            if cred.uid() != my_uid {
                                log::warn!(
                                    "rejected Unix socket connection from uid {} (expected {})",
                                    cred.uid(),
                                    my_uid,
                                );
                                continue;
                            }
                        }
                        Err(e) => {
                            log::warn!("failed to get peer credentials, rejecting: {e}");
                            continue;
                        }
                    }
                    let state = state.clone();
                    let client_shutdown = shutdown.clone();
                    let client_input_notify = input_notify.clone();
                    let (reader, writer) = stream.into_split();
                    tokio::spawn(connection::handle_local_client(reader, writer, state, client_shutdown, client_input_notify, pool.clone()));
                }
                result = tcp_accept(&tcp_listener) => {
                    let (stream, addr) = match result {
                        Ok(v) => v,
                        Err(e) => {
                            // Transient accept errors must not tear down the
                            // loop — log and keep accepting.
                            log::warn!("tcp accept failed: {e}");
                            continue;
                        }
                    };
                    stream.set_nodelay(true).ok();
                    log::info!("TCP client connected from {addr}");
                    let state = state.clone();
                    let client_shutdown = shutdown.clone();
                    let client_input_notify = input_notify.clone();
                    let (reader, writer) = stream.into_split();
                    tokio::spawn(connection::handle_remote_stream(reader, writer, kcp_hub.clone(), state, client_shutdown, client_input_notify));
                }
                _ = shutdown.notified() => {
                    log::info!("accept loop shutting down");
                    connection::graceful_shutdown(&state).await;
                    break;
                }
            }
        }

        #[cfg(windows)]
        {
            tokio::select! {
                result = pipe_server.connect() => {
                    if let Err(e) = result {
                        log::error!("named pipe accept error: {e}");
                        // `connect()` is one-shot; once it fails, the
                        // existing pipe_server handle is unusable. Build
                        // a fresh one so the next loop iteration has a
                        // working listener (without this, the daemon
                        // silently stops accepting pipe clients).
                        pipe_server = ServerOptions::new()
                            .reject_remote_clients(true)
                            .create(&pipe_name)?;
                        continue;
                    }
                }
                result = tcp_accept(&tcp_listener) => {
                    let (stream, addr) = match result {
                        Ok(v) => v,
                        Err(e) => {
                            // Transient accept errors must not tear down the
                            // loop — log and keep accepting.
                            log::warn!("tcp accept failed: {e}");
                            continue;
                        }
                    };
                    stream.set_nodelay(true).ok();
                    log::info!("TCP client connected from {addr}");
                    let state = state.clone();
                    let client_shutdown = shutdown.clone();
                    let client_input_notify = input_notify.clone();
                    let (reader, writer) = stream.into_split();
                    tokio::spawn(connection::handle_remote_stream(reader, writer, kcp_hub.clone(), state, client_shutdown, client_input_notify));
                    continue;
                }
                _ = shutdown.notified() => {
                    log::info!("accept loop shutting down");
                    connection::graceful_shutdown(&state).await;
                    break;
                }
            }
            let connected = pipe_server;
            pipe_server = ServerOptions::new()
                .reject_remote_clients(true)
                .create(&pipe_name)?;
            let state = state.clone();
            let client_shutdown = shutdown.clone();
            let client_input_notify = input_notify.clone();
            let (reader, writer) = tokio::io::split(connected);
            tokio::spawn(connection::handle_local_client(
                reader,
                writer,
                state,
                client_shutdown,
                client_input_notify,
                pool.clone(),
            ));
        }
    }

    // The web server task and the tray's exit flag are both signalled by
    // their drop guards on the way out of this function.
    Ok(())
}

/// Bind the optional remote TCP listener (`[remote]`, for SSH tunnels).
async fn bind_remote_listener(port: u16) -> Result<tokio::net::TcpListener> {
    let addr = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port));
    let tcp = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| bind_error("remote.port", addr, e))?;
    log::warn!(
        "loomtty-server TCP listener on {addr} (remote enabled) — \
         WARNING: no authentication, intended for SSH tunnel use only"
    );
    Ok(tcp)
}

/// Bind the `[remote.kcp]` UDP hub.
fn start_kcp_hub(cfg: &loom_config::schema::KcpServerConfig) -> Result<Arc<loom_kcp::UdpHub>> {
    let bind: std::net::Ipv4Addr = if cfg.bind.is_empty() {
        std::net::Ipv4Addr::UNSPECIFIED
    } else {
        cfg.bind
            .parse()
            .with_context(|| format!("[remote.kcp] bind {:?} is not an IPv4 address", cfg.bind))?
    };
    let hub = loom_kcp::UdpHub::bind(loom_kcp::HubConfig {
        bind,
        udp_port: cfg.udp_port,
        dup_delay_ms: cfg.dup_delay_ms,
        dup_max_bytes: cfg.dup_max_bytes,
    })
    .map_err(|e| {
        bind_error(
            "remote.kcp.udp_port",
            std::net::SocketAddr::from((bind, cfg.udp_port)),
            e,
        )
    })?;
    log::info!(
        "loomtty-server KCP/UDP data path on {} (sessions are keyed via the SSH tunnel)",
        hub.local_addr()
    );
    Ok(hub)
}

/// Explain a listener bind failure in terms of the config key to change.
/// The bare OS error ("Address already in use") names neither the port nor
/// the setting, which is what the user actually needs.
fn bind_error(key: &str, addr: std::net::SocketAddr, e: std::io::Error) -> anyhow::Error {
    if e.kind() == std::io::ErrorKind::AddrInUse {
        anyhow::anyhow!(
            "cannot listen on {addr}: port {} is already in use by another program — \
             free it or change `{key}`",
            addr.port(),
        )
    } else {
        anyhow::anyhow!("cannot listen on {addr} (`{key}`): {e}")
    }
}

/// Validate `[web]`, bind its listener, and spawn the gateway task. Nothing
/// is spawned unless every step succeeds, so a failure leaves the daemon
/// exactly as it was.
async fn start_web_gateway(
    cfg: &mut loom_config::schema::WebConfig,
    state: Arc<Mutex<Server>>,
    shutdown: Arc<Notify>,
    input_notify: Arc<Notify>,
    serve_shutdown: Arc<Notify>,
) -> Result<()> {
    // `bind` has already passed schema validation (accepts empty or a
    // parseable IpAddr) — empty means "use loopback".
    let parsed_bind: std::net::IpAddr = if cfg.bind.is_empty() {
        std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
    } else {
        cfg.bind.parse().with_context(|| {
            format!(
                "[web] bind {:?} passed config validation but failed to parse here",
                cfg.bind,
            )
        })?
    };
    // An empty allowlist is only safe on loopback (only same-host pages
    // can reach the listener); on a non-loopback bind an unscoped
    // allowlist invites CSRF from any page in the browser — refuse.
    if !parsed_bind.is_loopback() && cfg.allowed_origins.is_empty() {
        anyhow::bail!(
            "[web] bind={parsed_bind} is not loopback but allowed_origins is empty. \
             Add the browser origin(s) you intend to serve (e.g. \
             allowed_origins = [\"https://terminal.example.com\"]) before exposing \
             the gateway."
        );
    }
    // Token: trimmed, zeroized-on-drop, refcounted. The helper enforces
    // the 16-byte floor and strips a trailing newline so a stray one in
    // the config does not silently break auth. `auth = "none"` (demo
    // mode) skips the token entirely — runtime backstop mirrors the
    // schema rule: never unauthenticated off-loopback.
    let token = if cfg.auth_disabled() {
        if !parsed_bind.is_loopback() {
            anyhow::bail!(
                "[web] auth=\"none\" requires a loopback bind (got {parsed_bind}) — \
                 set a real token before exposing the gateway."
            );
        }
        log::warn!(
            "[web] auth=\"none\" — the gateway accepts unauthenticated connections \
             from anything on this host; demo/local use only"
        );
        None
    } else {
        Some(web::prepare_web_token(&cfg.token)?)
    };
    // Construct the listener from the canonical IpAddr so the logged
    // address and the loopback check agree on one normalised form
    // (matters for IPv6: `::0001` and `::1` parse equal but compare as
    // different strings).
    let addr = std::net::SocketAddr::new(parsed_bind, cfg.port);
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| bind_error("web.port", addr, e))?;
    log::info!("loomtty-server web listener (HTTP + WS) on {addr}");
    if !parsed_bind.is_loopback() {
        log::warn!(
            "web bind={parsed_bind} is not loopback — terminate TLS upstream \
             and ensure the token is rotated; the gateway speaks plain http:// + ws://"
        );
        // `"null"` is the Origin every sandboxed iframe, `data:` URI,
        // `file://` page, and some redirected cross-origin request
        // shares — on a public bind, listing it is close to "no Origin
        // check at all" for anyone who can lure a victim into a local
        // file.
        if cfg.allowed_origins.iter().any(|o| o == "null") {
            log::warn!(
                "web allowed_origins contains \"null\" on a non-loopback bind — \
                 this admits any sandboxed/file:// page in the user's browser; \
                 remove it unless you intentionally accept that risk"
            );
        }
    }
    let origins = Arc::new(cfg.allowed_origins.clone());
    let static_dir = web::resolve_static_dir(&cfg.static_dir);
    // The loaded config still holds a plaintext copy of the secret; the
    // zeroized SharedToken now owns the live copy. Wipe the source so a
    // core dump or post-startup memory read can't recover it from
    // `cfg` (best-effort: the allocator may have reused the
    // buffer already, but it's free defense).
    use zeroize::Zeroize;
    cfg.token.zeroize();
    let web_state = web::WebState::new(token, origins, state, shutdown, input_notify);
    let app = web::build_router(web_state, static_dir);
    // Serve the SPA + `/ws` over hyper directly (with a header-read
    // timeout) rather than `axum::serve`, so stalled or idle pre-auth
    // sockets can't pin accept permits. `serve_web` stops accepting when
    // `serve_shutdown` fires (driven by the caller's drop guard on every
    // exit path of the accept loop). See `daemon::web::serve_web`.
    tokio::spawn(web::serve_web(listener, app, serve_shutdown));
    Ok(())
}

/// Fires a `Notify` exactly once on drop. Used to drive the web server's
/// graceful shutdown on EVERY exit path of the accept loop — the normal
/// `break`, an early `?` (e.g. a fatal listener error), or an unwind —
/// not just the happy path. `notify_one` (not `notify_waiters`) so the
/// signal is stored if the serve task hasn't yet reached `.notified()`.
struct NotifyOnDrop(Arc<Notify>);

impl Drop for NotifyOnDrop {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

/// Sets an `AtomicBool` on drop. Raises `DaemonState::server_exited` on
/// every exit path of the accept loop so the tray never outlives it.
struct SetOnDrop(Arc<AtomicBool>);

impl Drop for SetOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Prepare + run in one call (headless / daemonize mode).
/// `config_override` injects an already-built config (used by `loomtty
/// web` / `--web*` server flags to override `[web]` settings without
/// rewriting the user's TOML); `None` loads from disk.
pub async fn run_daemon_with(
    config_override: Option<loom_config::config::LoomConfig>,
) -> Result<()> {
    let ds = prepare_daemon_with(config_override).await?;
    run_daemon_loop(ds).await
}

/// Accept from an optional TCP listener, or pend forever if None.
async fn tcp_accept(
    listener: &Option<tokio::net::TcpListener>,
) -> std::io::Result<(tokio::net::TcpStream, std::net::SocketAddr)> {
    match listener {
        Some(l) => l.accept().await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod listener_tests {
    use super::*;

    #[test]
    fn bind_error_names_the_port_and_setting() {
        let addr: std::net::SocketAddr = "127.0.0.1:7891".parse().unwrap();
        let e = bind_error(
            "web.port",
            addr,
            std::io::Error::from(std::io::ErrorKind::AddrInUse),
        )
        .to_string();
        assert!(e.contains("127.0.0.1:7891"), "{e}");
        assert!(e.contains("already in use"), "{e}");
        assert!(e.contains("`web.port`"), "{e}");
    }

    #[tokio::test]
    async fn occupied_remote_port_is_reported_not_panicked() {
        let holder = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = holder.local_addr().unwrap().port();
        let e = bind_remote_listener(port).await.unwrap_err().to_string();
        assert!(e.contains(&format!("port {port} is already in use")), "{e}");
        assert!(e.contains("`remote.port`"), "{e}");
    }
}
