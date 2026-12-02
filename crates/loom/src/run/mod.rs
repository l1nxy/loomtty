//! `loomtty run` and `loomtty runs`: run a command in a real pane on this
//! machine or on saved `[[remote.hosts]]` machines, and read the result
//! when it ends.
//!
//! The server owns the run (pane, log, record); this module is the
//! caller's side: argument checks, resolving hosts, the `--tree` snapshot
//! and push ([`tree`]), the Mutagen sync ([`mutagen`]), one connection per
//! host held open for the whole run ([`conv`] over [`crate::rpc`]), and
//! the output ([`render`]). A `--pipe` run's output is written back as
//! the program wrote it ([`write_raw`]).

mod conv;
mod mutagen;
mod pathconv;
mod render;
mod tree;

use crate::cli::{RunArgs, RunsCommand};
use crate::rpc::{self, Conversation, ExchangeError, RUN, RUN_PIPE, RUN_WAIT, SshTarget, Target};
use conv::OutputMode;
use loom_config::config::LoomConfig;
use loom_config::schema::{RemoteHostConfig, RunRepoConfig};
use loom_protocol::message::{ClientMessage, RunSpec, RunStream, RunTree, ServerMessage};
use loom_session::run::{RUN_DEFAULT_TAIL_LINES, validate_run_id, validate_tree_cwd};
pub(crate) use render::EXIT_LOOMTTY;
use render::{EXIT_ERROR, EXIT_NOT_RUNNING, EXIT_OK, HostOutcome, PipeOutput};
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The name that means this machine in `--on` and in addresses.
pub(crate) const LOCAL: &str = "local";

/// Invalid command-line usage (clap's code).
const EXIT_USAGE: i32 = 2;

/// Deadline for connecting and for the server's first answer (like
/// `peer`): covers ssh connect (10 s) and login on a slow link.
const START_TIMEOUT_LOCAL: Duration = Duration::from_secs(15);
const START_TIMEOUT_SSH: Duration = Duration::from_secs(60);

/// Deadline for a `runs` request.
const REQUEST_TIMEOUT_LOCAL: Duration = Duration::from_secs(15);
const REQUEST_TIMEOUT_SSH: Duration = Duration::from_secs(60);

type CmdResult<T> = Result<T, String>;

/// A host a command runs on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Host {
    /// The `--on` name; `None` = this machine.
    pub name: Option<String>,
    pub target: Target,
    /// The saved entry's `[remote.hosts.repos.*]` (remote hosts only).
    pub repos: BTreeMap<String, RunRepoConfig>,
}

impl Host {
    fn label(&self) -> &str {
        self.name.as_deref().unwrap_or(LOCAL)
    }

    fn address(&self, id: &str) -> String {
        render::address(self.name.as_deref(), id)
    }
}

/// Resolve one host name: `local` or a saved `[[remote.hosts]]` name.
fn resolve_host(name: &str, hosts: &[RemoteHostConfig]) -> CmdResult<Host> {
    if name == LOCAL {
        return Ok(Host {
            name: None,
            target: Target::Local,
            repos: BTreeMap::new(),
        });
    }
    match hosts.iter().find(|h| h.name == name) {
        Some(h) => Ok(Host {
            name: Some(h.name.clone()),
            target: Target::Ssh(SshTarget {
                name: h.name.clone(),
                host: h.host.clone(),
                port: h.port,
                ssh_port: h.ssh_port,
            }),
            repos: h.repos.clone(),
        }),
        None => {
            let known: Vec<&str> = hosts.iter().map(|h| h.name.as_str()).collect();
            let known = if known.is_empty() {
                "none: add a [[remote.hosts]] entry to your config".to_string()
            } else {
                known.join(", ")
            };
            Err(format!(
                "unknown host {name:?}: no [[remote.hosts]] entry has that name \
                 (known hosts: {known}; `{LOCAL}` is this machine)"
            ))
        }
    }
}

/// Resolve `--on` (empty = this machine). Names must be distinct.
pub(crate) fn resolve_hosts(on: &[String], hosts: &[RemoteHostConfig]) -> CmdResult<Vec<Host>> {
    if on.is_empty() {
        return Ok(vec![resolve_host(LOCAL, hosts)?]);
    }
    let mut out: Vec<Host> = Vec::new();
    for name in on {
        let name = name.trim();
        if name.is_empty() {
            return Err("--on has an empty host name".to_string());
        }
        let host = resolve_host(name, hosts)?;
        if out.iter().any(|h| h.target == host.target) {
            return Err(format!("--on names {name:?} twice"));
        }
        out.push(host);
    }
    Ok(out)
}

/// Split `[HOST:]ID` and resolve the host.
pub(crate) fn resolve_address(
    address: &str,
    hosts: &[RemoteHostConfig],
) -> CmdResult<(Host, String)> {
    let (host, id) = match address.split_once(':') {
        Some((host, id)) => {
            if host.is_empty() {
                return Err(format!(
                    "invalid run address {address:?}: the host is empty"
                ));
            }
            (resolve_host(host, hosts)?, id)
        }
        None => (resolve_host(LOCAL, hosts)?, address),
    };
    validate_run_id(id).map_err(|e| format!("invalid run address {address:?}: {e}"))?;
    Ok((host, id.to_string()))
}

/// One host's part of a `run`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HostPlan {
    pub host: Host,
    pub spec: RunSpec,
    /// `--tree`: what to push before starting.
    pub push: Option<tree::Push>,
    /// The Mutagen session to flush before starting.
    pub sync: Option<mutagen::Sync>,
}

/// Where `--tree` comes from, found before anything is written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TreeSource {
    pub root: PathBuf,
    /// The current directory relative to the root (`/`-separated).
    pub prefix: String,
    pub repo_name: String,
    pub tree_name: String,
}

/// The `[remote.hosts.repos.<name>]` lines to add for a host that lacks
/// them.
fn missing_repo_config(host: &str, repo_name: &str) -> String {
    format!(
        "host {host:?} has no [remote.hosts.repos.{repo_name}] entry; add one after that \
         host's [[remote.hosts]] entry in {}:\n\n\
         [remote.hosts.repos.{repo_name}]\n\
         repo = \"<path of a clone of this repository on {host}>\"\n\
         builds = \"<directory on {host} that holds one build directory per tree>\"\n\n\
         (or pass --repo NAME to use another entry)",
        loom_config::config::config_path().display()
    )
}

/// Everything about a `run` except the snapshot commit. `cwd` is the
/// caller's current directory; `source` is set with `--tree`.
pub(crate) fn plan(
    args: &RunArgs,
    hosts: &[Host],
    cwd: &Path,
    source: Option<&TreeSource>,
) -> CmdResult<Vec<HostPlan>> {
    let timeout_ms = args.timeout.map(|s| s * 1000);
    if let Some(ms) = timeout_ms {
        loom_session::run::validate_timeout_ms(ms)
            .map_err(|e| format!("invalid --timeout: {e}"))?;
    }
    let session = args.session.clone().unwrap_or_default();
    let mut plans = Vec::with_capacity(hosts.len());
    for host in hosts {
        let mut env: Vec<(String, String)> = Vec::new();
        let (cwd, tree, push) = match source {
            None => {
                let cwd = match (&args.cwd, &host.target) {
                    (Some(dir), _) => Some(dir.clone()),
                    // On this machine the command runs where it was typed.
                    (None, Target::Local) => Some(cwd.to_string_lossy().into_owned()),
                    (None, Target::Ssh(_)) => None,
                };
                (cwd, None, None)
            }
            Some(src) => {
                let Target::Ssh(ssh) = &host.target else {
                    return Err(format!(
                        "--tree sends the working tree to another machine; it cannot run on \
                         {LOCAL} (drop --tree to run here)"
                    ));
                };
                let repo = host
                    .repos
                    .get(&src.repo_name)
                    .ok_or_else(|| missing_repo_config(&ssh.name, &src.repo_name))?;
                let rel = match &args.cwd {
                    Some(dir) => {
                        validate_tree_cwd(dir).map_err(|e| format!("invalid --cwd: {e}"))?;
                        dir.clone()
                    }
                    None => {
                        validate_tree_cwd(&src.prefix).map_err(|e| {
                            format!(
                                "the current directory cannot be used inside the build \
                                 directory ({e}); pass --cwd"
                            )
                        })?;
                        src.prefix.clone()
                    }
                };
                let rel = rel.replace('\\', "/");
                let rel = rel.trim_matches('/');
                let cwd = (!rel.is_empty() && rel != ".").then(|| rel.to_string());
                env.extend(repo.env.iter().map(|(k, v)| (k.clone(), v.clone())));
                let tree = RunTree {
                    repo: repo.repo.clone(),
                    dir: tree::build_dir(&repo.builds, &src.tree_name),
                    // Filled in after the snapshot.
                    commit: String::new(),
                };
                let push = tree::Push {
                    ssh_host: ssh.host.clone(),
                    ssh_port: ssh.ssh_port,
                    repo: repo.repo.clone(),
                    commit: String::new(),
                    tree: src.tree_name.clone(),
                };
                (cwd, Some(tree), Some(push))
            }
        };
        env.extend(args.env.iter().cloned());
        plans.push(HostPlan {
            host: host.clone(),
            spec: RunSpec {
                argv: args.argv.clone(),
                cwd,
                env,
                session: session.clone(),
                timeout_ms,
                tree,
                pipe: args.pipe.then_some(true),
            },
            push,
            sync: None,
        });
    }
    Ok(plans)
}

/// Point each remote plan at the Mutagen session that syncs its working
/// directory, if any: without `--cwd` the current directory `cwd` is
/// mapped to the remote one. `resolve` is `ssh -G` (see
/// [`mutagen::find`]).
fn apply_syncs(
    plans: &mut [HostPlan],
    sessions: &[mutagen::Session],
    cwd: &Path,
    cwd_arg: Option<&str>,
    resolve: &mut impl FnMut(&str, Option<u16>) -> Option<mutagen::HostPort>,
) {
    let local = cwd.to_string_lossy();
    for p in plans {
        let Target::Ssh(target) = &p.host.target else {
            continue;
        };
        let Some(sync) = mutagen::find(sessions, target, &local, cwd_arg, resolve) else {
            continue;
        };
        if let Some(dir) = &sync.derived_cwd {
            p.spec.cwd = Some(dir.clone());
        }
        p.sync = Some(sync);
    }
}

/// Find the repository and the names `--tree` uses.
fn tree_source(args: &RunArgs, cwd: &Path) -> CmdResult<TreeSource> {
    let info = tree::inspect(cwd)?;
    let repo_name = match &args.repo {
        Some(r) => r.clone(),
        None => tree::default_repo_name(&info.root).ok_or_else(|| {
            format!(
                "cannot name the repository at {}; pass --repo NAME",
                info.root.display()
            )
        })?,
    };
    let tree_name = match &args.name {
        Some(n) => n.clone(),
        None => {
            let name = tree::default_tree_name(info.branch.as_deref());
            loom_session::run::validate_tree_name(&name).map_err(|e| {
                format!("the tree name {name:?} from the current branch is not usable ({e}); pass --name TREE")
            })?;
            name
        }
    };
    Ok(TreeSource {
        root: info.root,
        prefix: info.prefix,
        repo_name,
        tree_name,
    })
}

/// Set the snapshot commit on every plan.
fn set_commit(plans: &mut [HostPlan], commit: &str) {
    for p in plans {
        if let Some(t) = &mut p.spec.tree {
            t.commit = commit.to_string();
        }
        if let Some(push) = &mut p.push {
            push.commit = commit.to_string();
        }
    }
}

fn start_timeout(target: &Target) -> Duration {
    match target {
        Target::Local => START_TIMEOUT_LOCAL,
        Target::Ssh(_) => START_TIMEOUT_SSH,
    }
}

fn request_timeout(target: &Target) -> Duration {
    match target {
        Target::Local => REQUEST_TIMEOUT_LOCAL,
        Target::Ssh(_) => REQUEST_TIMEOUT_SSH,
    }
}

/// Where each host's run stands, for the Ctrl+C message.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum Slot {
    #[default]
    Pending,
    /// Started and not yet reported.
    Started(String),
    /// Ended; its output is being read.
    Reading(String),
    /// Finished, or its recovery commands are already printed.
    Done,
}

type Slots = Arc<Mutex<Vec<Slot>>>;

/// The two commands that pick a run back up.
fn recovery_lines(address: &str) -> String {
    format!("  loomtty runs log {address}\n  loomtty runs stop {address}")
}

fn print_recovery(pipe: bool, label: &str, address: &str, why: &str) {
    let text = format!(
        "[{label}] {why}; the run goes on. To read or stop it:\n{}",
        recovery_lines(address)
    );
    eprintln!("{}", own(pipe, &text));
}

/// loomtty's own text for stderr. With `--pipe` stderr is the program's,
/// so each line of ours starts with `loomtty: `.
fn own(pipe: bool, text: &str) -> String {
    if !pipe {
        return text.to_string();
    }
    text.lines()
        .map(|l| {
            if l.starts_with("loomtty: ") {
                l.to_string()
            } else {
                format!("loomtty: {l}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Print `error: message` (see [`own`]) and return loomtty's exit code.
fn fail_run(pipe: bool, message: &str) -> i32 {
    eprintln!("{}", own(pipe, &format!("error: {message}")));
    EXIT_LOOMTTY
}

/// What Ctrl+C prints for a host in `slot`, if anything.
fn interrupt_message(label: &str, slot: &Slot, address: impl Fn(&str) -> String) -> Option<String> {
    match slot {
        Slot::Started(id) => Some(format!(
            "[{label}] interrupted; the run goes on. To read or stop it:\n{}",
            recovery_lines(&address(id))
        )),
        // The run has ended: there is nothing to stop.
        Slot::Reading(id) => Some(format!(
            "[{label}] interrupted while reading the output of the finished run. \
             To read it:\n  loomtty runs log {}",
            address(id)
        )),
        Slot::Pending | Slot::Done => None,
    }
}

/// One host from start to result.
async fn run_host(
    plan: HostPlan,
    root: Option<PathBuf>,
    wait: bool,
    mode: OutputMode,
    slots: Slots,
    index: usize,
) -> HostOutcome {
    let host = plan.host.clone();
    let label = host.label().to_string();
    if let (Some(push), Some(root)) = (plan.push.clone(), root) {
        let pushed = tokio::task::spawn_blocking(move || push.run(&root))
            .await
            .unwrap_or_else(|e| Err(format!("git push did not finish: {e}")));
        if let Err(e) = pushed {
            return HostOutcome::Failed {
                id: None,
                message: format!("tree delivery failed: {e}"),
            };
        }
    }
    let pipe = plan.spec.is_pipe();
    if let Some(sync) = &plan.sync {
        match mutagen::sync_before_run(&label, sync, pipe, mutagen::flush, mutagen::conflicts).await
        {
            Ok(lines) => lines.iter().for_each(|l| eprintln!("{}", own(pipe, l))),
            // Running on code that did not arrive is worse than not running.
            Err(message) => return HostOutcome::Failed { id: None, message },
        }
    }
    let proto = if pipe { &RUN_PIPE } else { &RUN };
    let mut conv = match Conversation::connect(&host.target, proto).await {
        Ok(c) => c,
        Err(message) => return HostOutcome::Failed { id: None, message },
    };
    let started_slots = slots.clone();
    let finished_slots = slots.clone();
    let started_label = label.clone();
    let driven = conv::drive(
        &mut conv,
        plan.spec,
        wait,
        mode,
        Some(start_timeout(&host.target)),
        move |id| {
            // With --pipe stderr is the program's own.
            if !pipe {
                eprintln!("[{started_label}] started {id}");
            }
            if let Ok(mut s) = started_slots.lock() {
                s[index] = Slot::Started(id.to_string());
            }
        },
        move |id| {
            if let Ok(mut s) = finished_slots.lock() {
                s[index] = Slot::Reading(id.to_string());
            }
        },
    )
    .await;
    let outcome = match driven.error {
        None => {
            conv.close().await;
            driven.outcome
        }
        Some(_) => {
            let mut driven = driven;
            let e = driven.error.take().expect("checked");
            let message = conv.fail(e).await;
            driven.with_error(message)
        }
    };
    // A started run whose result did not come back: say how to get it.
    let lost = match &outcome {
        HostOutcome::Failed { id: Some(id), .. } => Some(id.clone()),
        HostOutcome::Finished(f) if f.output_error.is_some() => Some(f.info.id.clone()),
        _ => None,
    };
    if let Ok(mut s) = slots.lock() {
        if let Some(id) = lost
            && matches!(s[index], Slot::Started(_) | Slot::Reading(_))
        {
            let address = host.address(&id);
            match &outcome {
                HostOutcome::Failed { message, .. } => print_recovery(
                    pipe,
                    &label,
                    &address,
                    &format!("lost the connection ({message})"),
                ),
                // With --pipe, `pipe_notes` says this.
                _ if pipe => {}
                // The run has ended: there is nothing to stop.
                _ => eprintln!(
                    "[{label}] the run finished but its output could not be read. \
                     To read it:\n  loomtty runs log {address}"
                ),
            }
        }
        s[index] = Slot::Done;
    }
    outcome
}

/// `loomtty run`. Returns the exit code; errors are printed here.
pub fn run(args: RunArgs, config: &LoomConfig) -> i32 {
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => return fail_run(args.pipe, &format!("cannot start the I/O runtime: {e}")),
    };
    rpc::use_pool(config.run.pool);
    let hosts = config.remote.hosts.clone();
    let code = rt.block_on(run_async(args, hosts));
    // Do not wait for anything still running (a push after Ctrl+C).
    rt.shutdown_background();
    code
}

async fn run_async(args: RunArgs, saved: Vec<RemoteHostConfig>) -> i32 {
    // Ctrl+C (and on Unix SIGTERM, as a caller's own timeout sends) only
    // disconnects: the runs go on, and we say how to reach them. Listening
    // from the start also keeps such a signal during the snapshot from
    // killing us before the temporary index is removed.
    let (int_tx, mut int_rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        if interrupt_signal().await {
            let _ = int_tx.send(true);
        }
    });

    let pipe = args.pipe;
    let fail = move |message: &str| fail_run(pipe, message);
    let hosts = match resolve_hosts(&args.on, &saved) {
        Ok(h) => h,
        Err(e) => return fail(&e),
    };
    if pipe && hosts.len() > 1 {
        // A usage error, like the --pipe conflicts clap reports.
        eprintln!("{}", own(pipe, "error: --pipe runs on one host at a time"));
        return EXIT_USAGE;
    }
    let cwd = match std::env::current_dir() {
        Ok(d) => d,
        Err(e) => return fail(&format!("cannot read the current directory: {e}")),
    };
    let remote = hosts.iter().any(|h| matches!(h.target, Target::Ssh(_)));
    if remote {
        let values = args.cwd.iter().chain(&args.argv).map(String::as_str);
        for note in pathconv::notes_from_env(values) {
            eprintln!("{}", own(pipe, &note));
        }
    }
    let sessions = if remote && !args.tree && !args.no_sync {
        mutagen::list().await
    } else {
        Vec::new()
    };
    let (plans, root) = {
        let args = args.clone();
        let prepared =
            tokio::task::spawn_blocking(move || prepare(&args, &hosts, &cwd, &sessions)).await;
        match prepared {
            Ok(Ok(p)) => p,
            Ok(Err(e)) => return fail(&e),
            Err(e) => return fail(&format!("preparing the run failed: {e}")),
        }
    };
    if *int_rx.borrow() {
        return fail("interrupted");
    }

    let mode = if args.all {
        OutputMode::All
    } else {
        OutputMode::Tail(args.tail.unwrap_or(RUN_DEFAULT_TAIL_LINES))
    };
    let wait = !args.no_wait;
    let slots: Slots = Arc::new(Mutex::new(vec![Slot::Pending; plans.len()]));
    let names: Vec<Option<String>> = plans.iter().map(|p| p.host.name.clone()).collect();
    let handles: Vec<_> = plans
        .into_iter()
        .enumerate()
        .map(|(i, p)| tokio::spawn(run_host(p, root.clone(), wait, mode, slots.clone(), i)))
        .collect();
    let collect = async {
        let mut out = Vec::with_capacity(handles.len());
        for h in handles {
            out.push(h.await.unwrap_or_else(|e| HostOutcome::Failed {
                id: None,
                message: format!("internal error: {e}"),
            }));
        }
        out
    };
    let outcomes = tokio::select! {
        outcomes = collect => outcomes,
        () = interrupted(&mut int_rx) => {
            if let Ok(mut s) = slots.lock() {
                for (i, slot) in s.iter_mut().enumerate() {
                    let label = names[i].as_deref().unwrap_or(LOCAL);
                    let address = |id: &str| render::address(names[i].as_deref(), id);
                    if let Some(message) = interrupt_message(label, slot, address) {
                        eprintln!("{}", own(pipe, &message));
                    }
                    *slot = Slot::Done;
                }
            }
            eprintln!("loomtty: interrupted");
            return EXIT_LOOMTTY;
        }
    };

    let code = render::combined_exit_code(outcomes.iter().map(render::outcome_exit_code));
    let written = if args.pipe {
        let (name, outcome) = (names[0].as_deref(), &outcomes[0]);
        match outcome {
            HostOutcome::Started { id } => {
                emit(|out| writeln!(out, "{}", render::address(name, id)))
            }
            _ => emit_pipe(name, outcome),
        }
    } else if args.json {
        let array: Vec<serde_json::Value> = names
            .iter()
            .zip(&outcomes)
            .map(|(n, o)| render::host_json(n.as_deref(), o))
            .collect();
        emit(|out| {
            serde_json::to_writer_pretty(&mut *out, &array)?;
            out.write_all(b"\n")
        })
    } else if !wait {
        emit(|out| {
            for (n, o) in names.iter().zip(&outcomes) {
                match o {
                    HostOutcome::Started { id } => {
                        writeln!(out, "{}", render::address(n.as_deref(), id))?
                    }
                    other => render::write_block(out, n.as_deref(), other)?,
                }
            }
            Ok(())
        })
    } else {
        emit(|out| {
            for (n, o) in names.iter().zip(&outcomes) {
                render::write_block(out, n.as_deref(), o)?;
            }
            Ok(())
        })
    };
    match written {
        Ok(()) => code,
        Err(e) => fail(&e),
    }
}

/// Wait for Ctrl+C, or on Unix also SIGTERM; `false` if no listener
/// could be set up.
async fn interrupt_signal() -> bool {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            return tokio::select! {
                r = tokio::signal::ctrl_c() => r.is_ok(),
                r = term.recv() => r.is_some(),
            };
        }
    }
    tokio::signal::ctrl_c().await.is_ok()
}

/// Resolve once Ctrl+C was pressed (never, if the listener could not be
/// set up).
async fn interrupted(rx: &mut tokio::sync::watch::Receiver<bool>) {
    if rx.wait_for(|&v| v).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Resolve the plan, then either find the Mutagen sessions (blocking:
/// runs `ssh -G`) or snapshot and set the commit (blocking: runs git).
fn prepare(
    args: &RunArgs,
    hosts: &[Host],
    cwd: &Path,
    sessions: &[mutagen::Session],
) -> CmdResult<(Vec<HostPlan>, Option<PathBuf>)> {
    if !args.tree {
        let mut plans = plan(args, hosts, cwd, None)?;
        let mut resolved: BTreeMap<(String, Option<u16>), Option<mutagen::HostPort>> =
            BTreeMap::new();
        let mut resolve = |dest: &str, port: Option<u16>| {
            resolved
                .entry((dest.to_string(), port))
                .or_insert_with(|| mutagen::ssh_resolve(dest, port))
                .clone()
        };
        apply_syncs(&mut plans, sessions, cwd, args.cwd.as_deref(), &mut resolve);
        return Ok((plans, None));
    }
    let source = tree_source(args, cwd)?;
    // Every check (hosts, repo entries, cwd) before any object is written.
    let mut plans = plan(args, hosts, cwd, Some(&source))?;
    let snap = tree::snapshot(&source.root, args.allow_large)?;
    set_commit(&mut plans, &snap.commit);
    eprintln!(
        "loomtty: sending {} as tree {} ({})",
        if snap.is_head {
            "HEAD"
        } else {
            "the working tree"
        },
        source.tree_name,
        &snap.commit[..12]
    );
    Ok((plans, Some(source.root)))
}

/// Load the configuration, or print why it failed and exit with `code`
/// (`run` and `runs` own their exit statuses).
pub(crate) fn load_config_or_exit(code: i32) -> LoomConfig {
    match LoomConfig::load() {
        Ok(config) => config,
        Err(e) => {
            eprintln!("error: cannot load the configuration: {e:#}");
            std::process::exit(code);
        }
    }
}

/// A `--pipe` run's result: its stdout and stderr as they were written,
/// then loomtty's own notes on stderr.
fn emit_pipe(host: Option<&str>, outcome: &HostOutcome) -> CmdResult<()> {
    if let HostOutcome::Finished(f) = outcome
        && let Some(pipe) = &f.pipe
    {
        write_raw(RunStream::Stdout, &pipe.stdout)
            .map_err(|e| format!("cannot write to stdout: {e}"))?;
        write_raw(RunStream::Stderr, &pipe.stderr)
            .map_err(|e| format!("cannot write to stderr: {e}"))?;
    }
    for note in render::pipe_notes(host, outcome) {
        eprintln!("{note}");
    }
    Ok(())
}

/// Write `bytes` to this process's stdout or stderr exactly as they are.
/// On Windows the handle is written directly: Rust's own writer refuses
/// bytes that are not UTF-8 when the handle is a console.
fn write_raw(stream: RunStream, bytes: &[u8]) -> io::Result<()> {
    if bytes.is_empty() {
        return Ok(());
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::{AsRawHandle, FromRawHandle};
        io::stdout().flush()?;
        let handle = match stream {
            RunStream::Stdout => io::stdout().as_raw_handle(),
            RunStream::Stderr => io::stderr().as_raw_handle(),
        };
        if handle.is_null() {
            // No such handle (a GUI-subsystem parent gave none).
            return Ok(());
        }
        // SAFETY: the handle is this process's own standard handle; it is
        // borrowed for the write and never closed (`ManuallyDrop`).
        let mut file =
            std::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_handle(handle) });
        file.write_all(bytes)
    }
    #[cfg(not(windows))]
    {
        match stream {
            RunStream::Stdout => {
                let mut out = io::stdout().lock();
                out.write_all(bytes)?;
                out.flush()
            }
            RunStream::Stderr => {
                let mut err = io::stderr().lock();
                err.write_all(bytes)?;
                err.flush()
            }
        }
    }
}

fn fail(message: &str) -> i32 {
    eprintln!("error: {message}");
    EXIT_LOOMTTY
}

/// Write `f`'s output to stdout and flush; a failed write is an error.
fn emit(f: impl FnOnce(&mut dyn Write) -> io::Result<()>) -> CmdResult<()> {
    let stdout = io::stdout();
    let mut lock = stdout.lock();
    f(&mut lock)
        .and_then(|()| lock.flush())
        .map_err(|e| format!("cannot write to stdout: {e}"))
}

// ── loomtty runs ─────────────────────────────────────────────────────

/// `loomtty runs`. Returns the exit code; errors are printed here.
pub fn runs(sub: RunsCommand, config: &LoomConfig) -> i32 {
    rpc::use_pool(config.run.pool);
    match runs_inner(sub, &config.remote.hosts) {
        Ok(code) => code,
        Err(message) => {
            eprintln!("error: {message}");
            EXIT_ERROR
        }
    }
}

fn server_error(host: &Host, message: &str) -> String {
    match &host.name {
        None => message.to_string(),
        Some(name) => format!("{name}: {message}"),
    }
}

fn runs_inner(sub: RunsCommand, saved: &[RemoteHostConfig]) -> CmdResult<i32> {
    match sub {
        RunsCommand::Ls { host, limit, json } => {
            let host = resolve_host(host.as_deref().unwrap_or(LOCAL), saved)?;
            let reply = rpc::request(
                &host.target,
                &RUN,
                &ClientMessage::RunQuery { id: None, limit },
                Some(request_timeout(&host.target)),
            )?;
            match reply {
                ServerMessage::RunList { runs } => {
                    if json {
                        let runs: Vec<_> = runs.iter().map(render::info_json).collect();
                        let value = serde_json::json!({ "host": host.label(), "runs": runs });
                        emit(|out| {
                            serde_json::to_writer_pretty(&mut *out, &value)?;
                            out.write_all(b"\n")
                        })?;
                    } else {
                        emit(|out| {
                            render::write_list(out, &runs, &crate::peer::render::format_local_time)
                        })?;
                    }
                    Ok(EXIT_OK)
                }
                ServerMessage::Error { message } => Err(server_error(&host, &message)),
                other => Err(format!("unexpected reply from the server: {other:?}")),
            }
        }
        RunsCommand::Log { address, tail, all } => {
            let (host, id) = resolve_address(&address, saved)?;
            let mode = if all {
                OutputMode::All
            } else {
                OutputMode::Tail(tail.unwrap_or(RUN_DEFAULT_TAIL_LINES))
            };
            runs_log(&host, &id, mode, tail.is_some())
        }
        RunsCommand::Stop { address } => {
            let (host, id) = resolve_address(&address, saved)?;
            let reply = rpc::request(
                &host.target,
                &RUN,
                &ClientMessage::RunStop { id: id.clone() },
                Some(request_timeout(&host.target)),
            )?;
            let shown = host.address(&id);
            match reply {
                ServerMessage::RunStopReply { stopped: true, .. } => {
                    emit(|out| writeln!(out, "stopped {shown}"))?;
                    Ok(EXIT_OK)
                }
                ServerMessage::RunStopReply { stopped: false, .. } => {
                    emit(|out| writeln!(out, "{shown} had already ended"))?;
                    Ok(EXIT_NOT_RUNNING)
                }
                ServerMessage::Error { message } => Err(server_error(&host, &message)),
                other => Err(format!("unexpected reply from the server: {other:?}")),
            }
        }
        RunsCommand::Wait {
            address,
            tail,
            all,
            json,
        } => {
            // Exit codes as for `run`: its own failures are 125.
            let (host, id) = match resolve_address(&address, saved) {
                Ok(found) => found,
                Err(e) => return Ok(fail(&e)),
            };
            let mode = if all {
                OutputMode::All
            } else {
                OutputMode::Tail(tail.unwrap_or(RUN_DEFAULT_TAIL_LINES))
            };
            let plain = !json && !all && tail.is_none();
            runs_wait(&host, &id, mode, json, plain)
        }
    }
}

/// `runs wait`: wait for `RunFinished` on one connection, read the output
/// and print it, with the exit code, as `run` would have. Ctrl+C only
/// disconnects. `plain`: none of `--json`, `--tail`, `--all` was given,
/// which a `--pipe` run needs.
fn runs_wait(host: &Host, id: &str, mode: OutputMode, json: bool, plain: bool) -> CmdResult<i32> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("cannot start the I/O runtime: {e}"))?;
    let label = host.label();
    let address = host.address(id);
    let reading = Arc::new(AtomicBool::new(false));
    let outcome = rt.block_on(async {
        let wait = async {
            let mut conv = match Conversation::connect(&host.target, &RUN_WAIT).await {
                Ok(c) => c,
                Err(message) => {
                    return HostOutcome::Failed {
                        id: Some(id.to_string()),
                        message,
                    };
                }
            };
            let finished = reading.clone();
            let driven = conv::wait_run(
                &mut conv,
                id,
                mode,
                Some(start_timeout(&host.target)),
                move |_| finished.store(true, Ordering::Relaxed),
            )
            .await;
            match driven.error {
                None => {
                    conv.close().await;
                    driven.outcome
                }
                Some(_) => {
                    let mut driven = driven;
                    let e = driven.error.take().expect("checked");
                    // Not reached, or refused as too old: there is nothing
                    // to pick up again.
                    let never_waited = matches!(
                        e,
                        ExchangeError::Handshake(_)
                            | ExchangeError::TooOld(_)
                            | ExchangeError::TimedOut(_)
                    );
                    let message = conv.fail(e).await;
                    let outcome = driven.with_error(message);
                    match &outcome {
                        HostOutcome::Failed { .. } if never_waited => {}
                        HostOutcome::Failed { message, .. } => print_recovery(
                            false,
                            label,
                            &address,
                            &format!("lost the connection ({message})"),
                        ),
                        _ => eprintln!(
                            "[{label}] the run finished but its output could not be read. \
                             To read it:\n  loomtty runs log {address}"
                        ),
                    }
                    outcome
                }
            }
        };
        tokio::select! {
            outcome = wait => Some(outcome),
            () = async {
                if !interrupt_signal().await {
                    std::future::pending::<()>().await;
                }
            } => None,
        }
    });
    let Some(outcome) = outcome else {
        let slot = if reading.load(Ordering::Relaxed) {
            Slot::Reading(id.to_string())
        } else {
            Slot::Started(id.to_string())
        };
        if let Some(message) = interrupt_message(label, &slot, |id: &str| host.address(id)) {
            eprintln!("{message}");
        }
        eprintln!("loomtty: interrupted");
        return Ok(EXIT_LOOMTTY);
    };
    let name = host.name.as_deref();
    if let HostOutcome::Finished(f) = &outcome
        && f.info.streams.is_some()
    {
        if !plain {
            return Ok(fail(&format!(
                "{address} ran with --pipe: --json, --tail and --all do not apply; \
                 run `loomtty runs wait {address}` without them"
            )));
        }
        emit_pipe(name, &outcome)?;
        return Ok(render::outcome_exit_code(&outcome));
    }
    if json {
        let array = [render::host_json(name, &outcome)];
        emit(|out| {
            serde_json::to_writer_pretty(&mut *out, &array)?;
            out.write_all(b"\n")
        })?;
    } else {
        emit(|out| render::write_block(out, name, &outcome))?;
    }
    Ok(render::outcome_exit_code(&outcome))
}

/// `runs log`: the tail in one request, or the whole log in chunks
/// printed as they arrive, all on one connection. A `--pipe` run's two
/// streams are written whole to stdout and stderr (`tail_given` is an
/// error for one).
fn runs_log(host: &Host, id: &str, mode: OutputMode, tail_given: bool) -> CmdResult<i32> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("cannot start the I/O runtime: {e}"))?;
    rt.block_on(async {
        let mut conv = Conversation::connect(&host.target, &RUN).await?;
        let limit = Some(request_timeout(&host.target));
        // Which kind of run it is (a 0.4 server has only pane runs).
        let query = ClientMessage::RunQuery {
            id: Some(id.to_string()),
            limit: 1,
        };
        let asked = rpc::within(limit, async {
            conv.handshake().await?;
            conv.send(&query).await?;
            conv.recv().await
        })
        .await;
        let streams = match asked {
            Ok(ServerMessage::RunList { runs }) => runs.into_iter().next().and_then(|r| r.streams),
            Ok(ServerMessage::Error { message }) => {
                conv.close().await;
                return Err(server_error(host, &message));
            }
            Ok(other) => {
                conv.close().await;
                return Err(format!("unexpected reply from the server: {other:?}"));
            }
            Err(e) => return Err(conv.fail(e).await),
        };
        if let Some(streams) = streams {
            if tail_given {
                conv.close().await;
                return Err(format!(
                    "{} ran with --pipe: --tail does not apply; its whole output is printed \
                     without it",
                    host.address(id)
                ));
            }
            let read = conv::read_pipes(&mut conv, id, limit, |stream| match stream {
                RunStream::Stdout => streams.stdout_bytes,
                RunStream::Stderr => streams.stderr_bytes,
            })
            .await;
            return match read {
                Ok(Ok(PipeOutput { stdout, stderr })) => {
                    conv.close().await;
                    write_raw(RunStream::Stdout, &stdout)
                        .map_err(|e| format!("cannot write to stdout: {e}"))?;
                    write_raw(RunStream::Stderr, &stderr)
                        .map_err(|e| format!("cannot write to stderr: {e}"))?;
                    Ok(EXIT_OK)
                }
                Ok(Err(message)) => {
                    conv.close().await;
                    Err(server_error(host, &message))
                }
                Err(e) => Err(conv.fail(e).await),
            };
        }
        let stdout = io::stdout();
        let result = conv::read_log_with(&mut conv, id, mode, limit, |data| {
            let mut lock = stdout.lock();
            lock.write_all(data.as_bytes())
                .and_then(|()| lock.flush())
                .map_err(|e| format!("cannot write to stdout: {e}"))
        })
        .await;
        match result {
            Ok(Ok(output)) => {
                conv.close().await;
                if !output.text.is_empty() && !output.text.ends_with('\n') {
                    emit(|out| out.write_all(b"\n"))?;
                }
                Ok(EXIT_OK)
            }
            Ok(Err(message)) => {
                conv.close().await;
                Err(server_error(host, &message))
            }
            Err(e) => Err(conv.fail(e).await),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn saved() -> Vec<RemoteHostConfig> {
        let mut build = RemoteHostConfig::new("build", "me@build.example", 7898, 2222);
        build.repos.insert(
            "proj".into(),
            RunRepoConfig {
                repo: "G:/code/proj".into(),
                builds: "D:\\builds\\proj\\".into(),
                env: BTreeMap::from([("CARGO_TARGET_DIR".into(), "D:/t".into())]),
            },
        );
        let mac = RemoteHostConfig::new("mac", "me@mac.example", 7890, 22);
        vec![build, mac]
    }

    fn args(extra: &[&str]) -> RunArgs {
        use clap::Parser;
        let mut full = vec!["loomtty", "run"];
        full.extend_from_slice(extra);
        match crate::cli::resolve(crate::cli::Cli::try_parse_from(full).unwrap()) {
            crate::cli::CliCommand::Run(a) => a,
            other => panic!("not a run: {other:?}"),
        }
    }

    fn source() -> TreeSource {
        TreeSource {
            root: PathBuf::from("/home/me/proj"),
            prefix: "crates/x".into(),
            repo_name: "proj".into(),
            tree_name: "feat-x".into(),
        }
    }

    #[test]
    fn hosts_resolve_by_name_with_local_as_this_machine() {
        let s = saved();
        let hosts = resolve_hosts(&[], &s).unwrap();
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].target, Target::Local);
        assert_eq!(hosts[0].label(), "local");
        let hosts = resolve_hosts(&["build".into(), "local".into()], &s).unwrap();
        assert_eq!(hosts[0].name.as_deref(), Some("build"));
        assert_eq!(
            hosts[0].target,
            Target::Ssh(SshTarget {
                name: "build".into(),
                host: "me@build.example".into(),
                port: 7898,
                ssh_port: 2222,
            })
        );
        assert_eq!(hosts[1].target, Target::Local);
        let err = resolve_hosts(&["nope".into()], &s).unwrap_err();
        assert!(err.contains("known hosts: build, mac"), "{err}");
        // A host address is not a saved name.
        assert!(resolve_hosts(&["me@build.example".into()], &s).is_err());
        assert!(
            resolve_hosts(&["build".into(), "build".into()], &s)
                .unwrap_err()
                .contains("twice")
        );
        assert!(resolve_hosts(&["".into()], &s).is_err());
    }

    #[test]
    fn addresses_split_host_and_id() {
        let s = saved();
        let (h, id) = resolve_address("build:k3f9a2b8c1d0", &s).unwrap();
        assert_eq!(h.name.as_deref(), Some("build"));
        assert_eq!(id, "k3f9a2b8c1d0");
        assert_eq!(h.address(&id), "build:k3f9a2b8c1d0");
        let (h, _) = resolve_address("k3f9a2b8c1d0", &s).unwrap();
        assert_eq!(h.target, Target::Local);
        assert_eq!(h.address("k3f9a2b8c1d0"), "k3f9a2b8c1d0");
        let (h, _) = resolve_address("local:k3f9a2b8c1d0", &s).unwrap();
        assert_eq!(h.target, Target::Local);
        assert!(resolve_address(":k3f9a2b8c1d0", &s).is_err());
        assert!(resolve_address("build:SHORT", &s).is_err());
        assert!(resolve_address("build:../../etc", &s).is_err());
        assert!(resolve_address("nope:k3f9a2b8c1d0", &s).is_err());
    }

    #[test]
    fn a_plain_run_passes_arguments_verbatim() {
        let s = saved();
        let a = args(&[
            "--on",
            "build,local",
            "--env",
            "A=1",
            "--env",
            "B=x=y",
            "--session",
            "work",
            "--timeout",
            "90",
            "--",
            "sh",
            "-c",
            "echo \"a b\" && ls",
            "中文",
        ]);
        let hosts = resolve_hosts(&a.on, &s).unwrap();
        let plans = plan(&a, &hosts, Path::new("/here"), None).unwrap();
        assert_eq!(plans.len(), 2);
        let spec = &plans[0].spec;
        assert_eq!(spec.argv, ["sh", "-c", "echo \"a b\" && ls", "中文"]);
        assert_eq!(
            spec.env,
            [
                ("A".to_string(), "1".to_string()),
                ("B".into(), "x=y".into())
            ]
        );
        assert_eq!(spec.session, "work");
        assert_eq!(spec.timeout_ms, Some(90_000));
        assert_eq!(spec.tree, None);
        // Another host without --cwd: the server's choice; here: right here.
        assert_eq!(spec.cwd, None);
        assert_eq!(plans[1].spec.cwd.as_deref(), Some("/here"));
        assert!(plans.iter().all(|p| p.push.is_none()));

        let a = args(&["--cwd", "/srv/x", "--", "make"]);
        let plans = plan(
            &a,
            &resolve_hosts(&a.on, &s).unwrap(),
            Path::new("/here"),
            None,
        )
        .unwrap();
        assert_eq!(plans[0].spec.cwd.as_deref(), Some("/srv/x"));
        assert_eq!(plans[0].spec.session, "");
    }

    #[test]
    fn a_tree_run_targets_the_build_directory() {
        let s = saved();
        let a = args(&[
            "--on", "build", "--tree", "--env", "X=1", "--", "cargo", "test",
        ]);
        let hosts = resolve_hosts(&a.on, &s).unwrap();
        let mut plans = plan(
            &a,
            &hosts,
            Path::new("/home/me/proj/crates/x"),
            Some(&source()),
        )
        .unwrap();
        set_commit(&mut plans, &"c".repeat(40));
        let p = &plans[0];
        assert_eq!(
            p.spec.tree,
            Some(RunTree {
                repo: "G:/code/proj".into(),
                dir: "D:/builds/proj/feat-x".into(),
                commit: "c".repeat(40),
            })
        );
        assert_eq!(p.spec.cwd.as_deref(), Some("crates/x"));
        // Host env first, then --env.
        assert_eq!(
            p.spec.env,
            [
                ("CARGO_TARGET_DIR".to_string(), "D:/t".to_string()),
                ("X".into(), "1".into())
            ]
        );
        let push = p.push.as_ref().unwrap();
        assert_eq!(push.ssh_host, "me@build.example");
        assert_eq!(push.ssh_port, 2222);
        assert_eq!(push.repo, "G:/code/proj");
        assert_eq!(push.tree, "feat-x");
        assert_eq!(push.commit, "c".repeat(40));

        // --cwd is relative to the build directory; "." and the root mean none.
        let a = args(&["--on", "build", "--tree", "--cwd", ".", "--", "ls"]);
        let plans = plan(&a, &hosts, Path::new("/x"), Some(&source())).unwrap();
        assert_eq!(plans[0].spec.cwd, None);
        let mut at_root = source();
        at_root.prefix = String::new();
        let a = args(&["--on", "build", "--tree", "--", "ls"]);
        let plans = plan(&a, &hosts, Path::new("/x"), Some(&at_root)).unwrap();
        assert_eq!(plans[0].spec.cwd, None);
        for bad in ["/abs", "../up", "C:/x"] {
            let a = args(&["--on", "build", "--tree", "--cwd", bad, "--", "ls"]);
            let err = plan(&a, &hosts, Path::new("/x"), Some(&source())).unwrap_err();
            assert!(err.contains("invalid --cwd"), "{bad}: {err}");
        }
    }

    #[test]
    fn tree_needs_a_remote_host_with_the_repo_configured() {
        let s = saved();
        let a = args(&["--tree", "--", "ls"]);
        let err = plan(
            &a,
            &resolve_hosts(&a.on, &s).unwrap(),
            Path::new("/x"),
            Some(&source()),
        )
        .unwrap_err();
        assert!(err.contains("cannot run on local"), "{err}");

        let a = args(&["--on", "build,mac", "--tree", "--", "ls"]);
        let err = plan(
            &a,
            &resolve_hosts(&a.on, &s).unwrap(),
            Path::new("/x"),
            Some(&source()),
        )
        .unwrap_err();
        assert!(
            err.contains("host \"mac\" has no [remote.hosts.repos.proj] entry"),
            "{err}"
        );
        assert!(
            err.contains("\n[remote.hosts.repos.proj]\nrepo = "),
            "{err}"
        );
        assert!(err.contains("builds = "), "{err}");
    }

    #[test]
    fn tree_source_names_come_from_the_repository() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("myproj");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(&root)
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q", "-b", "feat/run-tree"]);
        std::fs::write(root.join("sub/f"), "x").unwrap();
        git(&["add", "-A"]);
        git(&["-c", "commit.gpgsign=false", "commit", "-q", "-m", "i"]);
        let a = args(&["--on", "build", "--tree", "--", "ls"]);
        let src = tree_source(&a, &root.join("sub")).unwrap();
        assert_eq!(src.repo_name, "myproj");
        assert_eq!(src.tree_name, "feat-run-tree");
        assert_eq!(src.prefix, "sub");
        let a = args(&[
            "--on", "build", "--tree", "--name", "mine", "--repo", "proj", "--", "ls",
        ]);
        let src = tree_source(&a, &root).unwrap();
        assert_eq!(
            (src.repo_name.as_str(), src.tree_name.as_str()),
            ("proj", "mine")
        );

        // A branch git accepts but a tree name may not use (over 64 chars).
        let long = "b".repeat(70);
        git(&["checkout", "-q", "-b", &long]);
        let a = args(&["--on", "build", "--tree", "--", "ls"]);
        let err = tree_source(&a, &root).unwrap_err();
        assert!(err.contains("pass --name"), "{err}");
    }

    #[test]
    fn a_mutagen_session_sets_the_remote_directory() {
        let s = saved();
        let sessions = mutagen::parse_sessions(
            r#"[{"identifier":"sync_p","name":"proj",
                 "alpha":{"protocol":"local","path":"/home/me/proj"},
                 "beta":{"protocol":"ssh","host":"build.example","path":"D:/w/proj"}}]"#,
        );
        let mut no_resolve = |_: &str, _: Option<u16>| -> Option<mutagen::HostPort> {
            panic!("matched by the host name")
        };
        let a = args(&["--on", "build,local", "--", "cargo", "test"]);
        let here = Path::new("/home/me/proj/crates/x");
        let mut plans = plan(&a, &resolve_hosts(&a.on, &s).unwrap(), here, None).unwrap();
        apply_syncs(&mut plans, &sessions, here, None, &mut no_resolve);
        assert_eq!(plans[0].spec.cwd.as_deref(), Some("D:/w/proj/crates/x"));
        let sync = plans[0].sync.as_ref().unwrap();
        assert_eq!(sync.session.identifier, "sync_p");
        assert_eq!(sync.derived_cwd.as_deref(), Some("D:/w/proj/crates/x"));
        // This machine runs where it was typed.
        assert_eq!(plans[1].spec.cwd.as_deref(), Some("/home/me/proj/crates/x"));
        assert_eq!(plans[1].sync, None);

        // --cwd stays as given; the session is still flushed.
        let a = args(&["--on", "build", "--cwd", "D:/w/proj/sub", "--", "ls"]);
        let mut plans = plan(&a, &resolve_hosts(&a.on, &s).unwrap(), here, None).unwrap();
        apply_syncs(
            &mut plans,
            &sessions,
            here,
            a.cwd.as_deref(),
            &mut no_resolve,
        );
        assert_eq!(plans[0].spec.cwd.as_deref(), Some("D:/w/proj/sub"));
        assert_eq!(plans[0].sync.as_ref().unwrap().derived_cwd, None);

        // Outside every session: as before.
        let a = args(&["--on", "build", "--", "ls"]);
        let elsewhere = Path::new("/tmp");
        let mut plans = plan(&a, &resolve_hosts(&a.on, &s).unwrap(), elsewhere, None).unwrap();
        apply_syncs(&mut plans, &sessions, elsewhere, None, &mut |_, _| None);
        assert_eq!(plans[0].spec.cwd, None);
        assert_eq!(plans[0].sync, None);
    }

    #[test]
    fn pipe_is_sent_only_when_asked_for() {
        let s = saved();
        let a = args(&["--on", "mac", "--pipe", "--", "git", "rev-parse", "HEAD"]);
        let plans = plan(&a, &resolve_hosts(&a.on, &s).unwrap(), Path::new("/"), None).unwrap();
        assert_eq!(plans[0].spec.pipe, Some(true));
        let a = args(&["--on", "mac", "--", "ls"]);
        let plans = plan(&a, &resolve_hosts(&a.on, &s).unwrap(), Path::new("/"), None).unwrap();
        // Not encoded at all, so a 0.4 server takes the spec.
        assert_eq!(plans[0].spec.pipe, None);
    }

    #[test]
    fn recovery_lines_name_both_commands() {
        assert_eq!(
            recovery_lines("build:k3f9a2b8c1d0"),
            "  loomtty runs log build:k3f9a2b8c1d0\n  loomtty runs stop build:k3f9a2b8c1d0"
        );
    }

    #[test]
    fn with_pipe_every_line_of_ours_starts_with_loomtty() {
        let text = "[build] lost the connection (x); the run goes on. To read or stop it:\n\
                    \x20 loomtty runs log build:k3\n  loomtty runs stop build:k3";
        assert_eq!(own(false, text), text);
        assert_eq!(
            own(true, text),
            "loomtty: [build] lost the connection (x); the run goes on. To read or stop it:\n\
             loomtty:   loomtty runs log build:k3\n\
             loomtty:   loomtty runs stop build:k3"
        );
        // Already prefixed lines (the Git Bash note) are left alone.
        assert_eq!(
            own(true, "loomtty: note: a\nb"),
            "loomtty: note: a\nloomtty: b"
        );
        assert_eq!(own(true, "error: x"), "loomtty: error: x");
    }

    #[test]
    fn interrupt_messages_follow_where_the_run_stands() {
        let address = |id: &str| format!("build:{id}");
        let started = interrupt_message("build", &Slot::Started("k3".into()), address).unwrap();
        assert!(started.contains("the run goes on"), "{started}");
        assert!(started.contains("loomtty runs stop build:k3"), "{started}");
        let reading = interrupt_message("build", &Slot::Reading("k3".into()), address).unwrap();
        assert!(!reading.contains("goes on"), "{reading}");
        assert!(!reading.contains("runs stop"), "{reading}");
        assert!(reading.contains("loomtty runs log build:k3"), "{reading}");
        assert_eq!(interrupt_message("build", &Slot::Pending, address), None);
        assert_eq!(interrupt_message("build", &Slot::Done, address), None);
    }

    #[tokio::test]
    async fn a_lost_connection_after_start_is_reported_with_the_id() {
        use conv::tests::{Step, with_fake_server};
        // The whole host flow minus connecting: drive + error handling.
        let steps = vec![
            Step::Read,
            Step::Send(ServerMessage::RunStarted {
                id: "k3f9a2b8c1d0".into(),
            }),
            Step::Hangup,
        ];
        let spec = plan(
            &args(&["--", "x"]),
            &resolve_hosts(&[], &saved()).unwrap(),
            Path::new("/"),
            None,
        )
        .unwrap()
        .remove(0)
        .spec;
        let (outcome, _) =
            with_fake_server(crate::rpc::tests::current_version(), steps, async |conv| {
                let driven = conv::drive(
                    conv,
                    spec,
                    true,
                    OutputMode::Tail(200),
                    None,
                    |_| {},
                    |_| {},
                )
                .await;
                let message = match &driven.error {
                    Some(e) => crate::rpc::describe_local_error(e, &RUN),
                    None => String::new(),
                };
                driven.with_error(message)
            })
            .await;
        match &outcome {
            HostOutcome::Failed {
                id: Some(id),
                message,
            } => {
                assert_eq!(id, "k3f9a2b8c1d0");
                assert!(message.contains("connection closed"), "{message}");
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(render::outcome_exit_code(&outcome), EXIT_LOOMTTY);
    }
}
