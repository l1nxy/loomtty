# CLI Reference

The `loomtty` binary is both the client and the entry point for managing
sessions. The client auto-starts `loomtty-server` when needed.

## Synopsis

```bash
loomtty [SESSION]          # attach to / create a session
loomtty <COMMAND> [ARGS]   # run a subcommand
```

Running `loomtty` with no arguments attaches to the last session, or creates one
if none exists. A bare positional argument is treated as a session name.

## Sessions

| Command | Aliases | Description |
| ------- | ------- | ----------- |
| `loomtty` | | Attach to the last session, or create one if none exists. |
| `loomtty <name>` | | Attach to a session by name, creating it if needed. |
| `loomtty new` | | Create a new session and connect. |
| `loomtty attach <name>` | `a` | Attach to an existing session (errors if it doesn't exist). |
| `loomtty list` | `ls` | List sessions. |
| `loomtty kill <name>` | `k` | Kill a running session. |
| `loomtty delete <name>` | `rm` | Delete a saved (inactive) session. |
| `loomtty kill-server` | `ks` | Kill the server daemon. |

**`loomtty list` flags**

| Flag | Description |
| ---- | ----------- |
| `-a`, `--all` | Include saved (inactive) sessions, not just running ones. |

## Remote

Connect to a `loomtty-server` on another host over an SSH tunnel. See
[Remote & Predictive Echo](/guide/remote-attach) for the full setup.

```bash
loomtty remote <user@host | saved-name> [session] [--port 7890] [--ssh-port 22] [--transport auto|kcp|ssh]
```

When `--port` / `--ssh-port` are omitted and the target matches a saved
`[[remote.hosts]]` entry (by `name` or `host`), that entry's ports are used.

| Argument / flag | Default | Description |
| --------------- | ------- | ----------- |
| `<user@host>` | — | SSH target, or the `name` of a saved `[[remote.hosts]]` entry (required). |
| `[session]` | — | Session to attach to / create on the remote. |
| `--port <n>` | saved host's `port`, else `7890` | The remote's `[remote] port` (the loopback TCP port the server listens on). |
| `--ssh-port <n>` | saved host's `ssh_port`, else `22` | SSH port for the tunnel. |
| `--transport <t>` | saved host's `transport`, else `[remote] transport` (`auto`) | Data path: `auto` tries the encrypted UDP (KCP) transport and falls back to the SSH stream, `kcp` requires UDP, `ssh` never tries it. Applies to every remote connection of this client process. See [UDP transport](/guide/remote-attach#udp-transport-kcp). |

## Configuration

### `loomtty init`

Interactive setup wizard — generates a config file.

It's a TUI that walks you through keybinding style (prefix vs. sticky), leader
key, color theme, and status-bar position. Shell and font are auto-detected.
Skip it and loomtty runs with defaults. See [Configuration](/guide/configuration).

## Browser UI

### `loomtty web`

Serve the browser web UI (HTTP + WebSocket) and run the server in the
**foreground**. On first run it enables `[web]`, mints a token, and persists both
to your config so the desktop app shares them. See [Web UI](/guide/web-ui).

```bash
loomtty web [--port <n>] [--bind <addr>] [--token <str>] [--static-dir <path>] [--open]
```

| Flag | Default | Description |
| ---- | ------- | ----------- |
| `--port <n>` | `web.port`, else `7891` | Listen port. |
| `--bind <addr>` | `127.0.0.1` | Bind address. Use `0.0.0.0` to expose on the LAN — then also set `web.allowed_origins`. |
| `--token <str>` | reuse configured, else generate | Auth token (32 hex chars when generated); saved to config. |
| `--static-dir <path>` | `<server-dir>/web` | Directory of the built web bundle. |
| `--open` | off | Open the URL in your default browser after starting. |

::: warning Token on shared hosts
A `--token` value is visible to other users in process listings. On a shared
host, prefer the `LOOMTTY_WEB_TOKEN` environment variable instead.
:::

## Layout templates

### `loomtty template` (`tpl`)

Save and reapply pane layouts.

```bash
loomtty template <SUBCOMMAND>
```

| Subcommand | Aliases | Arguments | Description |
| ---------- | ------- | --------- | ----------- |
| `list` | `ls` | | List layout templates. |
| `apply` | | `<template> [session]` | Apply a template (to the given or current session). |
| `save` | | `<template> <session>` | Save a session's layout as a template. |

## Scripting (IPC)

### `loomtty msg`

Drive a session from the shell — useful for scripting and automation. Add
`--json` to any subcommand for machine-readable output.

```bash
loomtty msg <SUBCOMMAND> [--json]
```

| Subcommand | Arguments | Description |
| ---------- | --------- | ----------- |
| `send-keys` | `<session> <pane-id> <keys>` | Send keystrokes to a pane. |
| `list-panes` | `<session>` | List all panes in a session. |
| `info` | `<session>` | Get session info. |
| `focus-pane` | `<session> <pane-id>` | Focus a pane by ID. |
| `close-pane` | `<session> <pane-id>` | Close a pane by ID. |
| `create-pane` | `<session>` | Create a new pane. |
| `get-layout` | `<session>` | Get the full layout state. |
| `run-command` | `<session> <command>` | Run a command in a new pane. |
| `capture-pane` | `<session> <pane-id>` | Capture a pane's text to stdout (see flags below). |
| `list-prompts` | `<session> <pane-id>` | List recorded OSC 133 prompt boundaries. |

**`capture-pane` flags**

| Flag | Default | Description |
| ---- | ------- | ----------- |
| `--scrollback-rows <n>` | `0` | Rows of scrollback above the viewport to include (`0` = viewport only). Clamped to the pane's history, a 100k row cap, and a ~900 KiB byte budget. |
| `--join-wrapped` | off | Join soft-wrapped lines (omit the newline between wrapped rows), like tmux `capture-pane -J`. |
| `--preserve-trailing-spaces` | off | Keep trailing ASCII-space cells on each row (default trims them). |

::: tip capture-pane and alt-screen apps
When an alt-screen TUI (vim, less, htop) is foregrounded, the alt buffer is
captured and `--scrollback-rows` has no effect — the primary buffer's history
isn't reachable. `list-prompts` returning nothing means shell integration isn't
active in that pane.
:::

## Peer mailbox

### `loomtty peer`

Named, durable mailboxes inside `loomtty-server`, so agents (or scripts) can
hand work to each other and wait for the answer without polling. See
[Peer Mailboxes](/guide/peer-mailbox) for the model. Add `--json` to any
subcommand to print the server's reply as JSON (see **JSON output** below).

```bash
loomtty peer send <to> --from <me> [-s SUBJECT] [-f FILE] [--reply-to ID] [--json]
loomtty peer recv <me> [--wait] [--timeout SECS] [--json]
loomtty peer ls [HOST] [--json]
loomtty peer log [[HOST:]NAME] [-n 20] [--json]
```

| Subcommand | Arguments | Description |
| ---------- | --------- | ----------- |
| `send` | `<to>` | Send a message. The body is read from `-f FILE`, else from stdin. Prints the delivery status and the new message id. |
| `recv` | `<me>` | Take the messages queued in mailbox `<me>` on this machine and print them. |
| `ls` | `[HOST]` | List the mailboxes on this machine (or on `HOST`): waiting receiver, unread count, last seen. |
| `log` | `[[HOST:]NAME]` | Recent messages of one mailbox, or of every mailbox on this machine when no name is given, grouped by thread. |

**Addresses.** `name` is a mailbox on this machine; `host:name` is a mailbox
on another machine, where `host` is the `name` of a saved `[[remote.hosts]]`
entry (or this machine's own `[peer] host`). Mailbox and host names follow the
session-name rule (lowercase letters, digits and `-`, at most 64 characters) and
may not be a Windows device name (`con`, `nul`, `com1`, …). `recv` always takes
a bare name: waiting happens on the local machine.

**`send` flags**

| Flag | Default | Description |
| ---- | ------- | ----------- |
| `--from <name>` | `$LOOM_PEER_NAME` | Your mailbox name (required one way or the other). The sender is stamped as `<[peer] host>:<name>` when `[peer] host` is set, else just `<name>`. |
| `-s`, `--subject <text>` | first non-empty body line | One line, no control characters, at most 256 bytes. A derived subject has tabs turned into spaces, control characters removed and is cut to 256 bytes. |
| `-f`, `--file <path>` | stdin | Read the body from a file. The body must be UTF-8 text of at most 512 KiB; larger content should be sent as a file path or a git ref. |
| `--reply-to <id>` | — | The message being answered; the reply joins its thread. |

Sending to another machine requires `[peer] host` on this machine (otherwise
the recipient could not reply) and `[remote] enabled = true` on the receiving
machine. The output names the outcome:

```text
delivered (builder is waiting)  id k3f9a2-x81mqd
queued (build:builder last seen 3m ago, 2 unread)  id k3f9a2-x81mqd
queued (nobody has used the name "bulider" on build yet)  id k3f9a2-x81mqd
```

**`recv` flags**

| Flag | Default | Description |
| ---- | ------- | ----------- |
| `--wait` | off | If the mailbox is empty, wait until a message arrives. Only one waiter per name: a newer `recv --wait` takes over an older one. |
| `--timeout <secs>` | none | With `--wait`: give up after this many seconds (exit status 3). |

Each message is framed by lines carrying a random marker that changes on
every call, so a message body cannot fake the end of a message:

```text
=== [7f3a9c21] message 1/2  id k3f9a2-x81mqd  thread k3f9a2  from build:builder  2026-11-30 16:40:12
=== [7f3a9c21] subject: build result
=== [7f3a9c21] file: /home/me/.local/state/loom/mail/main/seen/1764492012345-k3f9a2-x81mqd.md
<body>
=== [7f3a9c21] end  (1 more queued)
```

A `reply to: <id>` line follows the subject on replies. Bodies over 8 KiB are
cut at a line break and followed by `body truncated (N bytes total): read the
file above`; the `file` line names the full message on the receiving machine.

**`recv` exit status**

| Code | Meaning |
| ---- | ------- |
| `0` | Messages were printed. |
| `1` | Error (server not running, connection lost, invalid name, …). |
| `2` | Invalid command-line usage. |
| `3` | The mailbox was empty (without `--wait`), or `--timeout` expired. |
| `4` | A newer `recv --wait` for the same name took over this one. |

`send`, `ls` and `log` exit with `0` on success, `1` on error and `2` on
invalid usage.

**`log` flags**

| Flag | Default | Description |
| ---- | ------- | ----------- |
| `-n`, `--limit <n>` | `20` | Number of (newest) entries to show. |

`log` columns are `THREAD`, `TIME`, `STATE` (`queued`, `delivered` or
`read`), `FROM`, `TO`, `ID` and `SUBJECT`. The newest entries are shown one
thread per block, blocks separated by a blank line: the thread with the most
recent message comes last, and the messages of a thread are in arrival order.
`--json` adds each message's file path.

**JSON output.** Times are Unix milliseconds;
`null` means "none".

| Subcommand | Output |
| ---------- | ------ |
| `send` | `{"id", "thread", "status"}`, where `status` is `"delivered"` or `"queued"`; a queued message also has `"unread"` (queued messages, this one included) and `"last_seen_ms"` (`null` if the name was never used). |
| `recv` | `{"messages", "remaining", "reason"}`, where `reason` is `"messages"`, `"empty"`, `"timeout"` or `"preempted"`, and each message has `id`, `thread`, `from`, `to`, `subject`, `reply_to`, `sent_ms`, `delivered_ms`, `path` and `body`. |
| `ls` | `{"host", "peers"}`; each peer has `name`, `waiting`, `unread` and `last_seen_ms`. |
| `log` | `{"entries"}`, oldest first (not grouped); each entry has `id`, `thread`, `from`, `to`, `subject`, `sent_ms`, `delivered_ms`, `state` (`"queued"`, `"delivered"` or `"read"`) and `path`. |

**Requirements.** Both ends run loomtty 0.3.0 or newer (an older server is
reported as such). Cross-machine requests go through
`ssh -W 127.0.0.1:<port>` with `BatchMode=yes`, so ssh must log in without a
prompt (keys or an agent).

## The server daemon

`loomtty-server` is normally **auto-started** by the client — you rarely run it
by hand. When you do, these flags apply:

| Flag | Description |
| ---- | ----------- |
| _(none)_ | Run with the [system tray](/guide/system-tray) (default; needs a desktop session). |
| `--headless` | Run in the foreground without the tray — for headless / SSH-only hosts. |
| `--daemonize` | Unix only: fork into the background (also no tray). |
| `--print-socket-path` | Print the IPC socket path and exit. |
| `--web` `--web-port <n>` `--web-bind <addr>` `--web-token <tok>` `--web-static-dir <dir>` | Enable and configure the [web gateway](/guide/web-ui) (what `loomtty web` passes through). |

## Global

| Flag | Description |
| ---- | ----------- |
| `--version` | Print the version. |
| `--help`, `-h` | Print help (works per subcommand too, e.g. `loomtty msg capture-pane --help`). |

## See also

- [Quick Start](/guide/quick-start) — the session workflow in practice
- [Keybindings](/guide/keybindings) — in-session keys
- [Configuration](/reference/configuration) — `config.toml` options
- [Remote & Predictive Echo](/guide/remote-attach) — remote attach setup
- [Peer Mailboxes](/guide/peer-mailbox) — messages between agents
