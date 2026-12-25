use clap::builder::styling::{AnsiColor, Effects, Styles};
use clap::{Parser, Subcommand};

const STYLES: Styles = Styles::styled()
    .header(AnsiColor::Green.on_default().effects(Effects::BOLD))
    .usage(AnsiColor::Green.on_default().effects(Effects::BOLD))
    .literal(AnsiColor::Cyan.on_default().effects(Effects::BOLD))
    .placeholder(AnsiColor::Cyan.on_default())
    .valid(AnsiColor::Cyan.on_default().effects(Effects::BOLD))
    .invalid(AnsiColor::Yellow.on_default().effects(Effects::BOLD))
    .error(AnsiColor::Red.on_default().effects(Effects::BOLD));

#[derive(Parser, Debug)]
#[command(
    name = "loomtty",
    about = "GPU-accelerated terminal multiplexer",
    version
)]
#[command(arg_required_else_help = false, styles = STYLES)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,

    /// Connect to session by name (create if needed)
    #[arg(value_name = "SESSION")]
    pub session_name: Option<String>,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    #[cfg(target_os = "macos")]
    #[command(name = "_app-intents-metadata", hide = true)]
    AppIntentsMetadata,
    /// Create a new session and connect
    New,

    /// Interactive setup wizard — generate config file
    Init,

    /// Attach to an existing session (error if not exists)
    #[command(visible_alias = "a")]
    Attach {
        /// Session name
        session_name: String,
    },

    /// List sessions
    #[command(visible_alias = "ls")]
    List {
        /// Include saved (inactive) sessions
        #[arg(short, long)]
        all: bool,
    },

    /// Kill a session
    #[command(visible_alias = "k")]
    Kill {
        /// Session name
        session_name: String,
    },

    /// Kill the server
    #[command(visible_alias = "ks")]
    KillServer,

    /// Delete saved session
    #[command(visible_alias = "rm")]
    Delete {
        /// Session name
        session_name: String,
    },

    /// Connect to remote server via SSH tunnel
    Remote {
        /// Host (user@host), or the `name` of a saved `[[remote.hosts]]` entry
        host: String,

        /// Session name
        session_name: Option<String>,

        /// Remote TCP port (default: the matching `[[remote.hosts]]` entry's
        /// port, else 7890)
        #[arg(long)]
        port: Option<u16>,

        /// SSH port (default: the matching `[[remote.hosts]]` entry's
        /// ssh_port, else 22)
        #[arg(long)]
        ssh_port: Option<u16>,

        /// Data transport: `auto` tries the encrypted UDP (KCP) path and falls
        /// back to the SSH stream, `kcp` requires UDP, `ssh` never tries it
        /// (default: the host's `transport`, else `[remote] transport`)
        #[arg(long, value_parser = ["auto", "kcp", "ssh"])]
        transport: Option<String>,
    },

    /// IPC commands for scripting
    Msg {
        #[command(subcommand)]
        subcommand: MsgCommand,

        /// Output as JSON
        #[arg(long, global = true)]
        json: bool,
    },

    /// Agent mailboxes: send and receive messages between named peers on
    /// this machine or on a saved `[[remote.hosts]]` machine
    Peer {
        #[command(subcommand)]
        subcommand: PeerCommand,

        /// Print the server's reply as JSON
        #[arg(long, global = true)]
        json: bool,
    },

    /// Run a command in a pane on this machine or on saved
    /// `[[remote.hosts]]` machines and print its output when it ends
    ///
    /// The command is an argument list after `--`, never a shell string.
    /// Exit status: the command's own code (several hosts: the first
    /// non-zero one in --on order), 124 timed out, 125 loomtty-side
    /// failure, 126 the program could not start.
    Run(RunArgs),

    /// Look at the runs `loomtty run` started: list, read output, stop
    Runs {
        #[command(subcommand)]
        subcommand: RunsCommand,
    },

    /// Layout template management
    #[command(visible_alias = "tpl")]
    Template {
        #[command(subcommand)]
        subcommand: TemplateCommand,
    },

    /// Serve the browser web UI (HTTP + WebSocket) and run the server in
    /// the foreground. Enables `[web]` and mints a token on first run,
    /// persisting both to your config so the desktop app shares them.
    Web {
        /// Listen port (default: web.port from config, else 7891)
        #[arg(long)]
        port: Option<u16>,
        /// Bind address (default: 127.0.0.1). Use 0.0.0.0 to expose on
        /// the LAN — then also set web.allowed_origins in your config.
        #[arg(long)]
        bind: Option<String>,
        /// Auth token. Default: reuse the configured one, or generate a
        /// fresh 32-hex-char token. Either way it's saved to your config.
        /// NOTE: a value passed here is visible to other users in process
        /// listings — on a shared host prefer the LOOMTTY_WEB_TOKEN env var.
        #[arg(long)]
        token: Option<String>,
        /// Directory of the built web bundle (default: <server-dir>/web)
        #[arg(long)]
        static_dir: Option<String>,
        /// Open the URL in your default browser after starting
        #[arg(long)]
        open: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum MsgCommand {
    /// Send keystrokes to a pane
    SendKeys {
        session_name: String,
        pane_id: u64,
        keys: String,
    },
    /// List all panes in a session
    ListPanes { session_name: String },
    /// Get session info
    Info { session_name: String },
    /// Focus a pane by ID
    FocusPane { session_name: String, pane_id: u64 },
    /// Close a pane by ID
    ClosePane { session_name: String, pane_id: u64 },
    /// Create a new pane
    CreatePane { session_name: String },
    /// Get the full layout state
    GetLayout { session_name: String },
    /// Run a command in a new pane
    RunCommand {
        session_name: String,
        command: String,
        /// Working directory for the command (default: inherited by the new pane).
        #[arg(long)]
        cwd: Option<String>,
        /// Block until the command's process exits, then print its exit code
        /// and exit with the same status.
        #[arg(long)]
        wait: bool,
    },
    /// Capture a pane's active grid (and optional scrollback) as text to stdout.
    ///
    /// Note: when an alt-screen TUI is foregrounded (vim/less/htop), the alt
    /// buffer is captured and `--scrollback-rows` has no effect (the primary
    /// buffer's history is not reachable). Only ASCII spaces are trimmed
    /// from row tails by default; pass `--preserve-trailing-spaces` to keep them.
    CapturePane {
        session_name: String,
        pane_id: u64,
        /// Include this many rows of scrollback above the viewport (0 = viewport only).
        /// Clamped to: the pane's actual history, an absolute row cap (100k),
        /// and a byte budget (~900 KiB) to fit a single control frame. Wide panes
        /// with deep scrollback get fewer rows than requested.
        /// Intentionally an unsigned count, NOT the signed `start-line` semantics
        /// of `tmux capture-pane -S`.
        #[arg(long, default_value_t = 0)]
        scrollback_rows: u32,
        /// Join soft-wrapped lines (omit the newline between rows that the
        /// terminal soft-wrapped). Equivalent to tmux's `capture-pane -J`:
        /// trailing spaces on wrapping rows are kept (so content connects
        /// correctly across the join), while non-wrap rows still get trimmed.
        #[arg(long)]
        join_wrapped: bool,
        /// Keep trailing ASCII-space cells on each row (default trims them).
        /// Only ASCII U+0020 is trimmed; tabs, NBSP, U+3000 and other
        /// non-ASCII whitespace are preserved either way.
        #[arg(long)]
        preserve_trailing_spaces: bool,
    },
    /// List recorded OSC 133 prompt boundaries (shell-integration history).
    ///
    /// Each entry reports the absolute line of OSC 133;A (prompt start),
    /// OSC 133;C (output start), and OSC 133;D (done), plus exit code and
    /// duration. Empty when the pane has never observed OSC 133 — that's
    /// the signal that shell integration isn't active in this pane.
    ListPrompts { session_name: String, pane_id: u64 },
}

#[derive(Subcommand, Debug)]
pub enum PeerCommand {
    /// Send a message to a mailbox
    ///
    /// The body is read from `-f FILE`, else from stdin. Prints the
    /// delivery status and the new message id.
    Send {
        /// Recipient: `name` (this machine) or `host:name`, where `host` is
        /// a saved `[[remote.hosts]]` name or this machine's `[peer] host`
        to: String,
        /// Your mailbox name (default: $LOOM_PEER_NAME)
        #[arg(long, value_name = "NAME")]
        from: Option<String>,
        /// Subject line (default: the first non-empty line of the body)
        #[arg(short, long)]
        subject: Option<String>,
        /// Read the body from FILE instead of stdin
        #[arg(short = 'f', long = "file", value_name = "FILE")]
        file: Option<std::path::PathBuf>,
        /// Id of the message this one answers (continues its thread)
        #[arg(long, value_name = "ID")]
        reply_to: Option<String>,
    },
    /// Take the messages queued in your mailbox
    ///
    /// Exit status: 0 messages printed, 3 mailbox empty or timed out,
    /// 4 a newer `recv --wait` for the same name took over, 1 error.
    Recv {
        /// Your mailbox name on this machine
        name: String,
        /// Wait until a message arrives instead of returning at once
        #[arg(long)]
        wait: bool,
        /// With --wait: give up after SECS seconds (exit status 3)
        #[arg(
            long,
            value_name = "SECS",
            requires = "wait",
            value_parser = clap::value_parser!(u64).range(1..=MAX_PEER_TIMEOUT_SECS)
        )]
        timeout: Option<u64>,
    },
    /// List the mailboxes on this machine or on HOST
    Ls {
        /// A saved `[[remote.hosts]]` name (default: this machine)
        host: Option<String>,
    },
    /// Show recent messages of a mailbox (default: every mailbox on this
    /// machine)
    Log {
        /// `name` or `host:name`
        #[arg(value_name = "[HOST:]NAME")]
        address: Option<String>,
        /// Number of entries to show (newest)
        #[arg(
            short = 'n',
            long = "limit",
            default_value_t = 20,
            value_parser = clap::value_parser!(u32).range(1..)
        )]
        limit: u32,
    },
}

/// Upper bound for `peer recv --timeout` (one week), so the millisecond
/// value sent to the server cannot overflow.
pub const MAX_PEER_TIMEOUT_SECS: u64 = 7 * 24 * 60 * 60;

/// `loomtty run` arguments.
#[derive(clap::Args, Debug, Clone, PartialEq, Eq)]
pub struct RunArgs {
    /// Saved `[[remote.hosts]]` names, comma-separated, run in parallel;
    /// `local` (the default) is this machine
    #[arg(long, value_name = "HOST[,HOST...]", value_delimiter = ',')]
    pub on: Vec<String>,
    /// Send this repository's working tree (a snapshot commit) and run in
    /// a per-tree build directory on each host
    #[arg(long)]
    pub tree: bool,
    /// With --tree: the tree name (default: the current branch, `/`
    /// replaced by `-`)
    #[arg(
        long,
        value_name = "TREE",
        requires = "tree",
        value_parser = parse_tree_name
    )]
    pub name: Option<String>,
    /// With --tree: the `[remote.hosts.repos.<NAME>]` entry to use
    /// (default: the repository root's directory name)
    #[arg(long, value_name = "NAME", requires = "tree", value_parser = parse_non_empty)]
    pub repo: Option<String>,
    /// With --tree: send untracked files over 50 MiB too
    #[arg(long, requires = "tree")]
    pub allow_large: bool,
    /// Working directory: an existing directory on the host, or with
    /// --tree a relative path inside the build directory (default: the
    /// current directory; with --tree its path relative to the repository
    /// root; on another host without --tree: the directory a Mutagen
    /// session syncs the current one to, else the server's choice)
    #[arg(long, value_name = "DIR")]
    pub cwd: Option<String>,
    /// On another host: do not look for a Mutagen session (no flush
    /// before the run, no working directory derived from the current one)
    #[arg(long)]
    pub no_sync: bool,
    /// Extra environment variable for the command (repeatable)
    #[arg(long = "env", value_name = "K=V", value_parser = parse_env_pair)]
    pub env: Vec<(String, String)>,
    /// Session the pane opens in (default: the server's `[run] session`,
    /// `jobs`); it must exist unless it is the default
    #[arg(long, value_name = "NAME", value_parser = parse_session_name)]
    pub session: Option<String>,
    /// Stop the command (its whole process tree) after SECS seconds
    #[arg(
        long,
        value_name = "SECS",
        value_parser = clap::value_parser!(u64).range(1..=MAX_RUN_TIMEOUT_SECS)
    )]
    pub timeout: Option<u64>,
    /// Print each host's run address and return without waiting
    #[arg(long, conflicts_with_all = ["tail", "all"])]
    pub no_wait: bool,
    /// Lines of output to print per host (default 200)
    #[arg(long, value_name = "LINES", conflicts_with = "all")]
    pub tail: Option<u32>,
    /// Print the whole output
    #[arg(long)]
    pub all: bool,
    /// Print one JSON array with an object per host
    #[arg(long)]
    pub json: bool,
    /// Run without a terminal: the program's stdout and stderr come back
    /// as they were written, on this command's stdout and stderr (one host
    /// only; needs loomtty 0.5.0 there)
    #[arg(long, conflicts_with_all = ["json", "tail", "all", "session"])]
    pub pipe: bool,
    /// The program and its arguments, passed as they are
    #[arg(last = true, required = true, num_args = 1.., value_name = "PROGRAM [ARG]...")]
    pub argv: Vec<String>,
}

/// Upper bound for `run --timeout` (one week).
pub const MAX_RUN_TIMEOUT_SECS: u64 = 7 * 24 * 60 * 60;

/// Upper bound for `runs ls -n`.
pub const MAX_RUNS_LIST: u32 = 1000;

#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum RunsCommand {
    /// List recent runs on this machine or on HOST
    Ls {
        /// A saved `[[remote.hosts]]` name, or `local` (default)
        host: Option<String>,
        /// Number of runs to show (newest)
        #[arg(
            short = 'n',
            long = "limit",
            default_value_t = 20,
            value_parser = clap::value_parser!(u32).range(1..=MAX_RUNS_LIST as i64)
        )]
        limit: u32,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Print a run's output (default: the last 200 lines)
    Log {
        /// The run: `ID` (this machine) or `HOST:ID`
        #[arg(value_name = "[HOST:]ID")]
        address: String,
        /// Print the last LINES lines
        #[arg(long, value_name = "LINES", conflicts_with = "all")]
        tail: Option<u32>,
        /// Print the whole output
        #[arg(long)]
        all: bool,
    },
    /// Stop a run (exit status 3 if it had already ended)
    Stop {
        /// The run: `ID` (this machine) or `HOST:ID`
        #[arg(value_name = "[HOST:]ID")]
        address: String,
    },
    /// Wait for a run to end and print its result as `loomtty run` does
    ///
    /// Exit status as for `loomtty run`: the command's own code, 124 timed
    /// out, 125 loomtty-side failure, 126 the program could not start.
    Wait {
        /// The run: `ID` (this machine) or `HOST:ID`
        #[arg(value_name = "[HOST:]ID")]
        address: String,
        /// Lines of output to print (default 200)
        #[arg(long, value_name = "LINES", conflicts_with = "all")]
        tail: Option<u32>,
        /// Print the whole output
        #[arg(long)]
        all: bool,
        /// Print a JSON array with one object, as `loomtty run --json`
        #[arg(long)]
        json: bool,
    },
}

fn parse_tree_name(s: &str) -> Result<String, String> {
    loom_session::run::validate_tree_name(s)?;
    Ok(s.to_string())
}

fn parse_non_empty(s: &str) -> Result<String, String> {
    if s.is_empty() {
        return Err("must not be empty".to_string());
    }
    Ok(s.to_string())
}

fn parse_session_name(s: &str) -> Result<String, String> {
    loom_session::names::validate_name(s)?;
    Ok(s.to_string())
}

/// `K=V`: a non-empty name without `=`, no NUL anywhere.
fn parse_env_pair(s: &str) -> Result<(String, String), String> {
    let (key, value) = s
        .split_once('=')
        .ok_or_else(|| format!("expected K=V, got {s:?}"))?;
    if key.is_empty() {
        return Err("the variable name is empty".to_string());
    }
    if s.contains('\0') {
        return Err("NUL is not allowed".to_string());
    }
    Ok((key.to_string(), value.to_string()))
}

#[derive(Subcommand, Debug)]
pub enum TemplateCommand {
    /// List layout templates
    #[command(visible_alias = "ls")]
    List,
    /// Apply a template
    Apply {
        template_name: String,
        session_name: Option<String>,
    },
    /// Save session layout as template
    Save {
        template_name: String,
        session_name: String,
    },
}

/// Resolve the CLI into the internal command enum used by main.rs.
pub fn resolve(cli: Cli) -> CliCommand {
    match cli.command {
        #[cfg(target_os = "macos")]
        Some(Command::AppIntentsMetadata) => CliCommand::AppIntentsMetadata,
        None => {
            if let Some(name) = cli.session_name {
                CliCommand::OpenSession { session_name: name }
            } else {
                CliCommand::Default
            }
        }
        Some(Command::New) => CliCommand::New,
        Some(Command::Init) => CliCommand::Init,
        Some(Command::Attach { session_name }) => CliCommand::Attach { session_name },
        Some(Command::List { all }) => CliCommand::List { all },
        Some(Command::Kill { session_name }) => CliCommand::Kill { session_name },
        Some(Command::KillServer) => CliCommand::KillServer,
        Some(Command::Delete { session_name }) => CliCommand::Delete { session_name },
        Some(Command::Remote {
            host,
            session_name,
            port,
            ssh_port,
            transport,
        }) => CliCommand::Remote {
            host,
            session_name,
            port,
            ssh_port,
            transport,
        },
        Some(Command::Msg { subcommand, json }) => {
            let sub = match subcommand {
                MsgCommand::SendKeys {
                    session_name,
                    pane_id,
                    keys,
                } => MsgSubcommand::SendKeys {
                    session_name,
                    pane_id,
                    keys,
                },
                MsgCommand::ListPanes { session_name } => MsgSubcommand::ListPanes { session_name },
                MsgCommand::Info { session_name } => MsgSubcommand::Info { session_name },
                MsgCommand::FocusPane {
                    session_name,
                    pane_id,
                } => MsgSubcommand::FocusPane {
                    session_name,
                    pane_id,
                },
                MsgCommand::ClosePane {
                    session_name,
                    pane_id,
                } => MsgSubcommand::ClosePane {
                    session_name,
                    pane_id,
                },
                MsgCommand::CreatePane { session_name } => {
                    MsgSubcommand::CreatePane { session_name }
                }
                MsgCommand::GetLayout { session_name } => MsgSubcommand::GetLayout { session_name },
                MsgCommand::RunCommand {
                    session_name,
                    command,
                    cwd,
                    wait,
                } => MsgSubcommand::RunCommand {
                    session_name,
                    command,
                    cwd,
                    wait,
                },
                MsgCommand::CapturePane {
                    session_name,
                    pane_id,
                    scrollback_rows,
                    join_wrapped,
                    preserve_trailing_spaces,
                } => MsgSubcommand::CapturePane {
                    session_name,
                    pane_id,
                    scrollback_rows,
                    join_wrapped,
                    preserve_trailing_spaces,
                },
                MsgCommand::ListPrompts {
                    session_name,
                    pane_id,
                } => MsgSubcommand::ListPrompts {
                    session_name,
                    pane_id,
                },
            };
            CliCommand::Msg {
                subcommand: sub,
                json,
            }
        }
        Some(Command::Peer { subcommand, json }) => {
            let sub = match subcommand {
                PeerCommand::Send {
                    to,
                    from,
                    subject,
                    file,
                    reply_to,
                } => PeerSubcommand::Send {
                    to,
                    from,
                    subject,
                    file,
                    reply_to,
                },
                PeerCommand::Recv {
                    name,
                    wait,
                    timeout,
                } => PeerSubcommand::Recv {
                    name,
                    wait,
                    timeout_secs: timeout,
                },
                PeerCommand::Ls { host } => PeerSubcommand::Ls { host },
                PeerCommand::Log { address, limit } => PeerSubcommand::Log { address, limit },
            };
            CliCommand::Peer {
                subcommand: sub,
                json,
            }
        }
        Some(Command::Run(args)) => CliCommand::Run(args),
        Some(Command::Runs { subcommand }) => CliCommand::Runs { subcommand },
        Some(Command::Template { subcommand }) => {
            let sub = match subcommand {
                TemplateCommand::List => TemplateSubcommand::List,
                TemplateCommand::Apply {
                    template_name,
                    session_name,
                } => TemplateSubcommand::Apply {
                    template_name,
                    session_name,
                },
                TemplateCommand::Save {
                    template_name,
                    session_name,
                } => TemplateSubcommand::Save {
                    template_name,
                    session_name,
                },
            };
            CliCommand::Template { subcommand: sub }
        }
        Some(Command::Web {
            port,
            bind,
            token,
            static_dir,
            open,
        }) => CliCommand::Web {
            port,
            bind,
            token,
            static_dir,
            open,
        },
    }
}

// Internal command types (unchanged interface for main.rs)

#[derive(Debug)]
pub enum CliCommand {
    #[cfg(target_os = "macos")]
    AppIntentsMetadata,
    /// No subcommand given: auto-attach to existing session or create new.
    Default,
    New,
    Init,
    /// A bare session name (`loomtty NAME`): open that session, creating
    /// it if needed.
    OpenSession {
        session_name: String,
    },
    /// `loomtty run`.
    Run(RunArgs),
    /// `loomtty runs`.
    Runs {
        subcommand: RunsCommand,
    },
    Attach {
        session_name: String,
    },
    List {
        all: bool,
    },
    Kill {
        session_name: String,
    },
    KillServer,
    Delete {
        session_name: String,
    },
    Remote {
        host: String,
        session_name: Option<String>,
        port: Option<u16>,
        ssh_port: Option<u16>,
        transport: Option<String>,
    },
    Msg {
        subcommand: MsgSubcommand,
        json: bool,
    },
    Peer {
        subcommand: PeerSubcommand,
        json: bool,
    },
    Template {
        subcommand: TemplateSubcommand,
    },
    Web {
        port: Option<u16>,
        bind: Option<String>,
        token: Option<String>,
        static_dir: Option<String>,
        open: bool,
    },
}

#[derive(Debug)]
pub enum MsgSubcommand {
    SendKeys {
        session_name: String,
        pane_id: u64,
        keys: String,
    },
    ListPanes {
        session_name: String,
    },
    Info {
        session_name: String,
    },
    FocusPane {
        session_name: String,
        pane_id: u64,
    },
    ClosePane {
        session_name: String,
        pane_id: u64,
    },
    CreatePane {
        session_name: String,
    },
    GetLayout {
        session_name: String,
    },
    RunCommand {
        session_name: String,
        command: String,
        cwd: Option<String>,
        wait: bool,
    },
    CapturePane {
        session_name: String,
        pane_id: u64,
        scrollback_rows: u32,
        join_wrapped: bool,
        preserve_trailing_spaces: bool,
    },
    ListPrompts {
        session_name: String,
        pane_id: u64,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum PeerSubcommand {
    Send {
        to: String,
        from: Option<String>,
        subject: Option<String>,
        file: Option<std::path::PathBuf>,
        reply_to: Option<String>,
    },
    Recv {
        name: String,
        wait: bool,
        timeout_secs: Option<u64>,
    },
    Ls {
        host: Option<String>,
    },
    Log {
        address: Option<String>,
        limit: u32,
    },
}

#[derive(Debug)]
pub enum TemplateSubcommand {
    List,
    Apply {
        template_name: String,
        session_name: Option<String>,
    },
    Save {
        template_name: String,
        session_name: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> CliCommand {
        let mut full_args = vec!["loomtty"];
        full_args.extend_from_slice(args);
        let cli = Cli::try_parse_from(full_args).expect("parse should succeed");
        resolve(cli)
    }

    #[test]
    fn no_args_creates_default() {
        assert!(matches!(parse(&[]), CliCommand::Default));
    }

    #[test]
    fn new_command() {
        assert!(matches!(parse(&["new"]), CliCommand::New));
    }

    #[test]
    fn positional_session_name() {
        assert!(
            matches!(parse(&["work"]), CliCommand::OpenSession { session_name } if session_name == "work")
        );
    }

    #[test]
    fn attach_with_name() {
        assert!(
            matches!(parse(&["attach", "ops"]), CliCommand::Attach { session_name } if session_name == "ops")
        );
        assert!(
            matches!(parse(&["a", "ops"]), CliCommand::Attach { session_name } if session_name == "ops")
        );
    }

    #[test]
    fn attach_rejects_positional_session_name() {
        let err = Cli::try_parse_from(["loomtty", "attach"])
            .expect_err("attach without a session name should fail");
        assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);
    }

    #[test]
    fn no_args_help_flag_stays_on_safe_help_path() {
        let cli = Cli::try_parse_from(["loomtty", "--help"])
            .expect_err("clap should exit after rendering help");
        assert_eq!(cli.kind(), clap::error::ErrorKind::DisplayHelp);
    }

    #[test]
    fn positional_session_name_then_help_stays_on_safe_help_path() {
        let cli = Cli::try_parse_from(["loomtty", "work", "--help"])
            .expect_err("clap should exit after rendering help");
        assert_eq!(cli.kind(), clap::error::ErrorKind::DisplayHelp);
    }

    #[test]
    fn list_command() {
        assert!(matches!(parse(&["list"]), CliCommand::List { all: false }));
        assert!(matches!(parse(&["ls"]), CliCommand::List { all: false }));
        assert!(matches!(
            parse(&["ls", "--all"]),
            CliCommand::List { all: true }
        ));
        assert!(matches!(
            parse(&["ls", "-a"]),
            CliCommand::List { all: true }
        ));
    }

    #[test]
    fn kill_command() {
        assert!(
            matches!(parse(&["kill", "dev"]), CliCommand::Kill { session_name } if session_name == "dev")
        );
        assert!(
            matches!(parse(&["k", "dev"]), CliCommand::Kill { session_name } if session_name == "dev")
        );
    }

    #[test]
    fn kill_server_command() {
        assert!(matches!(parse(&["kill-server"]), CliCommand::KillServer));
        assert!(matches!(parse(&["ks"]), CliCommand::KillServer));
    }

    #[test]
    fn delete_command() {
        assert!(
            matches!(parse(&["delete", "old"]), CliCommand::Delete { session_name } if session_name == "old")
        );
        assert!(
            matches!(parse(&["rm", "old"]), CliCommand::Delete { session_name } if session_name == "old")
        );
    }

    fn parse_peer(args: &[&str]) -> (PeerSubcommand, bool) {
        let mut full = vec!["peer"];
        full.extend_from_slice(args);
        match parse(&full) {
            CliCommand::Peer { subcommand, json } => (subcommand, json),
            other => panic!("expected a peer command, got {other:?}"),
        }
    }

    fn peer_parse_error(args: &[&str]) -> clap::error::ErrorKind {
        let mut full = vec!["loomtty", "peer"];
        full.extend_from_slice(args);
        Cli::try_parse_from(full)
            .expect_err("parse should fail")
            .kind()
    }

    #[test]
    fn peer_send_flags() {
        let (sub, json) = parse_peer(&[
            "send",
            "build:builder",
            "--from",
            "main",
            "-s",
            "hello",
            "-f",
            "notes.md",
            "--reply-to",
            "k3f9a2-x81mqd",
            "--json",
        ]);
        assert!(json);
        assert_eq!(
            sub,
            PeerSubcommand::Send {
                to: "build:builder".into(),
                from: Some("main".into()),
                subject: Some("hello".into()),
                file: Some("notes.md".into()),
                reply_to: Some("k3f9a2-x81mqd".into()),
            }
        );
        let (sub, json) = parse_peer(&["send", "builder"]);
        assert!(!json);
        assert_eq!(
            sub,
            PeerSubcommand::Send {
                to: "builder".into(),
                from: None,
                subject: None,
                file: None,
                reply_to: None,
            }
        );
    }

    #[test]
    fn peer_recv_flags() {
        assert_eq!(
            parse_peer(&["recv", "main"]).0,
            PeerSubcommand::Recv {
                name: "main".into(),
                wait: false,
                timeout_secs: None,
            }
        );
        assert_eq!(
            parse_peer(&["recv", "main", "--wait", "--timeout", "30"]).0,
            PeerSubcommand::Recv {
                name: "main".into(),
                wait: true,
                timeout_secs: Some(30),
            }
        );
    }

    #[test]
    fn peer_recv_timeout_needs_wait_and_a_positive_value() {
        use clap::error::ErrorKind;
        assert_eq!(
            peer_parse_error(&["recv", "main", "--timeout", "5"]),
            ErrorKind::MissingRequiredArgument
        );
        assert_eq!(
            peer_parse_error(&["recv", "main", "--wait", "--timeout", "0"]),
            ErrorKind::ValueValidation
        );
        assert_eq!(
            peer_parse_error(&["recv", "--wait"]),
            ErrorKind::MissingRequiredArgument
        );
    }

    #[test]
    fn peer_ls_and_log() {
        assert_eq!(parse_peer(&["ls"]).0, PeerSubcommand::Ls { host: None });
        assert_eq!(
            parse_peer(&["ls", "build", "--json"]),
            (
                PeerSubcommand::Ls {
                    host: Some("build".into())
                },
                true
            )
        );
        assert_eq!(
            parse_peer(&["log"]).0,
            PeerSubcommand::Log {
                address: None,
                limit: 20
            }
        );
        assert_eq!(
            parse_peer(&["log", "build:builder", "-n", "5"]).0,
            PeerSubcommand::Log {
                address: Some("build:builder".into()),
                limit: 5
            }
        );
        assert_eq!(
            peer_parse_error(&["log", "-n", "0"]),
            clap::error::ErrorKind::ValueValidation
        );
    }
    fn parse_run(args: &[&str]) -> RunArgs {
        let mut full = vec!["run"];
        full.extend_from_slice(args);
        match parse(&full) {
            CliCommand::Run(a) => a,
            other => panic!("expected a run command, got {other:?}"),
        }
    }

    fn run_parse_error(args: &[&str]) -> clap::error::ErrorKind {
        let mut full = vec!["loomtty"];
        full.extend_from_slice(args);
        Cli::try_parse_from(full)
            .expect_err("parse should fail")
            .kind()
    }

    #[test]
    fn run_takes_everything_after_the_separator_verbatim() {
        let a = parse_run(&[
            "--on",
            "build,mac",
            "--tree",
            "--name",
            "feat-x",
            "--repo",
            "proj",
            "--allow-large",
            "--cwd",
            "sub",
            "--env",
            "A=1",
            "--env",
            "B=",
            "--session",
            "work",
            "--timeout",
            "60",
            "--tail",
            "50",
            "--json",
            "--",
            "cargo",
            "test",
            "--",
            "--nocapture",
            "-p",
            "a b",
            "&",
            "中文",
        ]);
        assert_eq!(a.on, ["build", "mac"]);
        assert!(a.tree && a.allow_large && a.json && !a.no_wait && !a.all && !a.no_sync);
        assert!(parse_run(&["--on", "build", "--no-sync", "--", "make"]).no_sync);
        assert_eq!(a.name.as_deref(), Some("feat-x"));
        assert_eq!(a.repo.as_deref(), Some("proj"));
        assert_eq!(a.cwd.as_deref(), Some("sub"));
        assert_eq!(
            a.env,
            [
                ("A".to_string(), "1".to_string()),
                ("B".into(), String::new())
            ]
        );
        assert_eq!(a.session.as_deref(), Some("work"));
        assert_eq!(a.timeout, Some(60));
        assert_eq!(a.tail, Some(50));
        assert_eq!(
            a.argv,
            [
                "cargo",
                "test",
                "--",
                "--nocapture",
                "-p",
                "a b",
                "&",
                "中文"
            ]
        );

        let a = parse_run(&["--", "make"]);
        assert!(a.on.is_empty());
        assert_eq!(a.argv, ["make"]);
        // Options after `--` belong to the command.
        let a = parse_run(&["--", "ls", "--json", "--on", "x"]);
        assert!(!a.json);
        assert!(a.on.is_empty());
        assert_eq!(a.argv, ["ls", "--json", "--on", "x"]);
    }

    #[test]
    fn run_usage_errors() {
        use clap::error::ErrorKind;
        // The command must follow `--`.
        assert_eq!(
            run_parse_error(&["run", "make"]),
            ErrorKind::UnknownArgument
        );
        assert_eq!(
            run_parse_error(&["run", "--on", "build"]),
            ErrorKind::MissingRequiredArgument
        );
        assert_eq!(
            run_parse_error(&["run", "--name", "x", "--", "ls"]),
            ErrorKind::MissingRequiredArgument
        );
        assert_eq!(
            run_parse_error(&["run", "--allow-large", "--", "ls"]),
            ErrorKind::MissingRequiredArgument
        );
        assert_eq!(
            run_parse_error(&["run", "--tail", "5", "--all", "--", "ls"]),
            ErrorKind::ArgumentConflict
        );
        assert_eq!(
            run_parse_error(&["run", "--no-wait", "--all", "--", "ls"]),
            ErrorKind::ArgumentConflict
        );
        for other in [
            &["--json"][..],
            &["--tail", "5"],
            &["--all"],
            &["--session", "work"],
        ] {
            let mut args = vec!["run", "--pipe"];
            args.extend_from_slice(other);
            args.extend_from_slice(&["--", "ls"]);
            assert_eq!(
                run_parse_error(&args),
                ErrorKind::ArgumentConflict,
                "{other:?}"
            );
        }
        let a = parse_run(&["--pipe", "--on", "mac", "--no-wait", "--tree", "--", "ls"]);
        assert!(a.pipe && a.no_wait && a.tree);
        for bad in ["0", "604801", "x"] {
            assert_eq!(
                run_parse_error(&["run", "--timeout", bad, "--", "ls"]),
                ErrorKind::ValueValidation,
                "{bad}"
            );
        }
        assert_eq!(
            parse_run(&["--timeout", "604800", "--", "ls"]).timeout,
            Some(MAX_RUN_TIMEOUT_SECS)
        );
        for bad in ["NOEQUALS", "=v"] {
            assert_eq!(
                run_parse_error(&["run", "--env", bad, "--", "ls"]),
                ErrorKind::ValueValidation,
                "{bad}"
            );
        }
        assert_eq!(
            run_parse_error(&["run", "--tree", "--name", "a..b", "--", "ls"]),
            ErrorKind::ValueValidation
        );
        assert_eq!(
            run_parse_error(&["run", "--session", "__x", "--", "ls"]),
            ErrorKind::ValueValidation
        );
    }

    #[test]
    fn runs_subcommands() {
        assert_eq!(
            parse_runs(&["ls"]),
            RunsCommand::Ls {
                host: None,
                limit: 20,
                json: false
            }
        );
        assert_eq!(
            parse_runs(&["ls", "build", "-n", "5", "--json"]),
            RunsCommand::Ls {
                host: Some("build".into()),
                limit: 5,
                json: true
            }
        );
        assert_eq!(
            parse_runs(&["log", "build:k3f9a2b8c1d0"]),
            RunsCommand::Log {
                address: "build:k3f9a2b8c1d0".into(),
                tail: None,
                all: false
            }
        );
        assert_eq!(
            parse_runs(&["log", "k3f9a2b8c1d0", "--all"]),
            RunsCommand::Log {
                address: "k3f9a2b8c1d0".into(),
                tail: None,
                all: true
            }
        );
        assert_eq!(
            parse_runs(&["stop", "mac:k3f9a2b8c1d0"]),
            RunsCommand::Stop {
                address: "mac:k3f9a2b8c1d0".into()
            }
        );
        assert_eq!(
            parse_runs(&["wait", "mac:k3f9a2b8c1d0", "--tail", "50", "--json"]),
            RunsCommand::Wait {
                address: "mac:k3f9a2b8c1d0".into(),
                tail: Some(50),
                all: false,
                json: true
            }
        );
        use clap::error::ErrorKind;
        assert_eq!(
            run_parse_error(&["runs", "wait", "x", "--tail", "1", "--all"]),
            ErrorKind::ArgumentConflict
        );
        assert_eq!(
            run_parse_error(&["runs", "ls", "-n", "0"]),
            ErrorKind::ValueValidation
        );
        assert_eq!(
            run_parse_error(&["runs", "log", "x", "--tail", "1", "--all"]),
            ErrorKind::ArgumentConflict
        );
        assert_eq!(
            run_parse_error(&["runs", "log"]),
            ErrorKind::MissingRequiredArgument
        );
    }

    fn parse_runs(args: &[&str]) -> RunsCommand {
        let mut full = vec!["runs"];
        full.extend_from_slice(args);
        match parse(&full) {
            CliCommand::Runs { subcommand } => subcommand,
            other => panic!("expected a runs command, got {other:?}"),
        }
    }

    #[test]
    fn sessions_named_like_the_new_subcommands_open_with_attach() {
        for name in ["run", "runs"] {
            assert!(
                matches!(parse(&["attach", name]), CliCommand::Attach { session_name } if session_name == name)
            );
        }
        // A bare name is still a session.
        assert!(
            matches!(parse(&["jobs"]), CliCommand::OpenSession { session_name } if session_name == "jobs")
        );
    }
}
