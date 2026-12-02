---
name: loomtty-run
description: >-
  Run a build or test command on this machine or on other machines through
  loomtty (`loomtty run --on HOST [--tree] -- PROGRAM ARGS...`), optionally
  sending the local working tree first, and read its output and exit status.
  Use instead of `ssh host '...'` when a command has to run on a saved
  `[[remote.hosts]]` machine (a Windows or macOS build box), when the same
  command should run on several machines at once, or when you need to pick up
  a run's result after a disconnect (`loomtty runs log`).
---

# Running commands with `loomtty run`

`loomtty run` starts one command in a real pane on a machine's
`loomtty-server`, waits until it ends, and prints its output and exit status.
The run belongs to the server: losing the connection does not stop it.

```sh
loomtty run [--on HOST[,HOST...]] [--tree] [--name TREE] [--repo NAME]
            [--allow-large] [--cwd DIR] [--no-sync] [--env K=V]...
            [--session NAME] [--timeout SECS] [--no-wait] [--tail LINES | --all] [--json]
            [--pipe] -- PROGRAM [ARG...]
loomtty runs ls   [HOST] [-n 20] [--json]
loomtty runs log  [HOST:]ID [--tail N | --all]
loomtty runs stop [HOST:]ID
loomtty runs wait [HOST:]ID [--tail N | --all] [--json]
```

`HOST` is a `[[remote.hosts]]` name from the loomtty config, or `local`
(the default: this machine).

## When to use it instead of ssh

- The command must run on another machine: no nested quoting, no lost
  result when ssh drops, and the run can be watched or taken over by a person
  (`loomtty attach jobs` on that machine).
- The same command on several machines: `--on build,mac` runs them in
  parallel and reports each.
- You changed code here and want it built there: `--tree` sends the working
  tree; no commit, no copying, no sync tool.

## Mutagen-synced directories

If your working directory is synced to the host by Mutagen, run from inside
it and leave out `--cwd`: loomtty finds the session (`mutagen sync list`),
flushes it, and runs in the matching remote directory. stderr says so:
`[build] mutagen myproj synced; running in D:/work/myproj/crates/x`.

- No need to run `mutagen sync flush` yourself; with `--cwd` inside the
  session's remote root the flush still happens.
- A paused session or a failed flush stops the run with 125 (the code did not
  arrive). Fix the session, or pass `--no-sync` to run on what is there.
- No line on stderr means no session matched: the command runs in the
  server's default directory unless you pass `--cwd`.

## Repeated calls are cheap

With a `loomtty-server` 0.5.0 running on this machine, `run`, `runs` and
`peer` borrow its ssh connection to the host instead of opening their own:
the first call to a host takes the usual few seconds, later ones within 10
minutes take well under one. Nothing to do on your side; a call that cannot
use it connects directly as before (errors then come from ssh). Ctrl+C on a
call closes its pooled connection rather than reusing it. `[run] pool = false`
turns this off. The pooled ssh is started by the local server, with its
environment and its `ssh`; if it cannot log in, every call pays a failed try
before connecting directly (an unreachable host takes about twice as long to
report). If remote calls got slower, look for `relay:` lines in the local
server's log, or set `[run] pool = false`.

## Passing the command

- Everything after `--` is the argument list, passed **as is**. There is no
  shell: `&&`, `|`, `>`, `*` and quotes are plain characters to the program.
- Need a pipeline, redirection, `&&` or a glob? Name the shell yourself:

  ```sh
  loomtty run --on build -- sh -c 'cargo build && cargo test 2>&1 | tail -50'
  loomtty run --on winbox -- pwsh -NoProfile -c 'cargo test; exit $LASTEXITCODE'
  ```

- Windows `.cmd` / `.bat` files are refused: use `-- cmd /c build.cmd`.
  PowerShell scripts: `-- pwsh -File script.ps1`.
- Environment: `--env K=V` (repeatable). Working directory: `--cwd DIR`.
- Long commands: add `--timeout SECS` so a hang ends as exit 124 instead of
  blocking you forever.
- The command gets the server's environment (on Windows the registry `PATH`;
  on macOS a server started over ssh has no login `PATH`). If a tool is "not
  found" there but works in your ssh shell, pass its full path or
  `--env PATH=...`, or use a login shell: `-- bash -lc 'cargo test'`.

## Limits

- The output is the pane's rendered text: `clear` drops what was on screen,
  `\r` progress bars keep only their last state, full-screen programs are not
  logged. Avoid `clear` in scripts whose output you need.
- On macOS and Linux, `--timeout` / `runs stop` end the process group; a child
  that calls `setsid` survives. On Windows the whole tree is ended.
- A new script created on Windows arrives without its execute bit on
  macOS / Linux: run it as `sh script.sh`.
- `--tail N` returns at most 512 KiB.
- From Git Bash on Windows, POSIX paths in arguments are rewritten before
  loomtty sees them (`/Users/x` to `C:/Program Files/Git/Users/x`, `/tmp` to
  the Windows temp directory, `/c` to `C:/`, so `cmd /c` breaks); loomtty
  prints a note when it spots one (not for `/c/x` to `C:/x`). Set
  `MSYS_NO_PATHCONV=1` for remote POSIX paths and `cmd /c`.

## Output for parsing: `--pipe`

`--pipe` runs the command without a terminal and writes its stdout and stderr
back exactly as written, to loomtty's own stdout and stderr: no block, no
`started` line, no wrapping, the two streams apart. Use it when you parse the
output or redirect it to a file:

```sh
head=$(loomtty run --pipe --on mac -- git rev-parse HEAD)
loomtty run --pipe --on build -- cargo metadata --format-version 1 > meta.json
```

- One host only; not with `--json`, `--tail`, `--all`, `--session` (each is
  a usage error, exit 2).
- Same exit codes. loomtty's own messages go to stderr, each line starting
  with `loomtty: ` (for example `loomtty: [mac] <ID> timed out: ...`); the
  Mutagen `synced` line is left out.
- `runs wait ADDR` prints a `--pipe` run the same way (without `--json`,
  `--tail`, `--all`); `runs log ADDR` prints its whole stdout and stderr.
- The output arrives after the run ends, up to 64 MiB per stream. Bytes are not
  converted (a Windows program may write its code page). A background process
  the command leaves behind is given 3 s, then the run ends without the rest
  of its output.
- Needs loomtty 0.5.0 on the host; for build and test logs meant to be read,
  leave `--pipe` out.

## Reading the result

```text
=== [build] k3f9a2b8c1d0 exit 0, 42.1s, 1234 lines (last 200 shown; all: loomtty runs log build:k3f9a2b8c1d0 --all)
...last 200 lines of output...
=== [build] end
```

- One block per host, in `--on` order, after all hosts finished. The header
  says the result; for failures the reason and message follow a `:`.
- Only the last 200 lines are printed by default. For more:
  `loomtty runs log build:<ID> --tail 1000` or `--all` (do not rerun the
  command just to see more output).
- `--json` prints an array, one object per host: `host`, `id`, `state`,
  `reason`, `exit_code`, `duration_ms`, `output_lines`, `output_bytes`,
  `truncated`, `message`, `changed_files`, `output`. Prefer it when you parse.
- `=== [HOST] error: ...` means loomtty could not reach the host or deliver
  the tree; `failed to start` means the program could not be started there.

## Exit status

| Code | Meaning | What to do |
| ---- | ------- | ---------- |
| command's code | The command ran and exited with it (several hosts: first non-zero in `--on` order) | Read the output. |
| 124 | `--timeout` expired; the process tree was killed | Look at the output, raise the timeout or fix the hang. |
| 125 | loomtty's side failed: no connection, server older than 0.4.0, tree not delivered or not checked out, stopped, pane closed, server restarted, Ctrl+C | Read the header / stderr. If a run id was printed, the run may still be going: see below. |
| 126 | The program could not start (not found, `.cmd`/`.bat`, missing `--cwd`) | Fix the command. |
| 2 | Wrong `loomtty run` usage | Fix the arguments (the command must come after `--`). |

A command that itself returns 125 or 126 still has `"reason": "exited"` in
`--json`; check `reason` when in doubt.

## After a disconnect

As soon as a run starts, stderr shows `[build] started k3f9a2b8c1d0`. If the
wait ends early (Ctrl+C, network drop, your own tool timeout), loomtty prints
the run's address. The run continues on the server:

```sh
loomtty runs log build:k3f9a2b8c1d0       # output so far, or the result
loomtty runs stop build:k3f9a2b8c1d0      # stop it (exit 3 if it had already ended)
loomtty runs ls build                     # recent runs and their results
loomtty runs wait build:k3f9a2b8c1d0      # wait for the end; same output and exit code as run
```

For a run you expect to outlast your own tool's timeout, start it with
`--no-wait` (prints `build:<ID>`), then `loomtty runs wait build:<ID>` (in
the background if your tool has a time limit) instead of polling `runs ls`.
`runs wait` on a run that has ended returns at once. It needs loomtty 0.5.0
on the host; with an older one, poll `runs ls` / `runs log`.

## `--tree`

- Sends what you have **here**: tracked changes and new non-ignored files, as
  a snapshot commit on top of HEAD. You do not need to commit; your index,
  branch and files are not touched.
- Runs in `<builds>/<tree>` on each host, where `<tree>` is the branch name
  (`/` becomes `-`) or `--name TREE`. Different tree names get different
  build directories and can run at the same time.
- **Never edit files inside a build directory**: the next `--tree` run
  overwrites them. Edit here, run again. Files the command changed there are
  listed after its output, not copied back.
- `--cwd` with `--tree` is relative to the build directory; by default it is
  your current directory's path inside the repository.
- Refused before anything is sent: a repository without commits, unresolved
  merge conflicts, untracked files over 50 MiB (pass `--allow-large`, or
  ignore them).
- Not supported on `local`. Submodules and Git LFS are not sent.
- A build directory loomtty did not create (for example a worktree your user
  made at that path) is refused and left alone: pick another `--name`.
- A host without a `[remote.hosts.repos.<name>]` entry is an error that
  prints the config to add; ask your user to add it rather than editing their
  config yourself.
