# Running Commands

`loomtty run` runs one command on this machine or on other machines you have
saved as `[[remote.hosts]]`, waits for it to end and prints its output and
exit status. It is meant for builds and tests on other machines, started by a
person or by a coding agent, without wrapping commands in `ssh '...'`.

```bash
# on this machine
loomtty run -- cargo test -p mycrate

# on two build machines at once, with this checkout's uncommitted changes
loomtty run --on build,mac --tree -- cargo test -p mycrate
```

## The model

- **An argument list, not a shell string.** Everything after `--` reaches the
  program exactly as typed: no shell runs in between, so there is no second
  round of quoting. When you want a pipeline, `&&` or a glob, say which shell:
  `loomtty run -- sh -c 'make && make test'` or
  `loomtty run --on build -- pwsh -c 'Get-ChildItem | Measure-Object'`. On
  Windows, `.cmd` and `.bat` files are run as `cmd /c build.cmd`.
- **A real pane.** The command runs in a pane of the server's `jobs` session
  (an internal session that is never saved and that plain `loomtty` never
  attaches to by itself). You can watch it, or take over, with
  `loomtty attach jobs` on that machine.
- **The output comes back at the end.** While the command runs you see one
  line, `[build] started k3f9a2b8c1d0`. When every host is done, loomtty
  prints one block per host: a header with the result, the last 200 lines of
  output (`--tail N` or `--all` for more), and an `end` line. The log is the
  text the pane showed, and it stays on that machine for 7 days.
- **The run belongs to the server, not to you.** Ctrl+C, a dropped network
  or a closed laptop only end the waiting. The command keeps going, and
  loomtty prints the two commands that pick it up again:

  ```bash
  loomtty runs log build:k3f9a2b8c1d0    # its output (so far)
  loomtty runs stop build:k3f9a2b8c1d0   # stop it and everything it started
  ```

  `loomtty runs ls build` lists the recent runs on a machine.
- **The exit status is the command's.** With several hosts it is `0` if all
  succeeded, else the first failure in `--on` order. loomtty's own failures
  have fixed codes: `124` timed out (`--timeout`), `125` loomtty could not do
  its part, `126` the program could not start.

## Sending your working tree (`--tree`)

With `--tree`, loomtty sends the code you have here, uncommitted changes
included, before running the command:

1. It turns the working tree (tracked changes and new files that are not
   ignored) into a commit on top of HEAD. Your index, branch and files are not
   touched, and you do not need to commit anything.
2. It pushes that commit to each host's copy of the repository with
   `git push` over ssh.
3. The host checks it out into a build directory of its own, one per tree
   name (by default your branch name), and runs the command there.

Each host needs to know where the repository and the build directories are,
in this machine's config:

```toml
[[remote.hosts]]
name = "build"
host = "build.example.com"

[remote.hosts.repos.myproject]      # the local repository's directory name
repo = "C:/src/myproject"           # any clone of it on that host
builds = "D:/builds/myproject"      # one subdirectory per tree name
```

Good to know:

- Build directories are disposable. The next `--tree` run with the same tree
  name overwrites changes to tracked files there, so never edit inside them;
  edit here and run again.
- Files the command changed in the build directory are listed after its
  output; they are not copied back.
- Submodules and Git LFS files are not sent.
- Untracked files over 50 MiB are refused unless you pass `--allow-large`.
- A build cache shared between tree names (for example one
  `CARGO_TARGET_DIR` in the host's `env`) is fine for Cargo, which locks it,
  but not for tools that do not.

## Requirements

- loomtty 0.4.0 or newer on both ends.
- On each remote host, `[remote] enabled = true` and a running
  `loomtty-server`, reachable over ssh without a password prompt (keys or an
  agent), as for [remote attach](/guide/remote-attach).
- For `--tree`: `git` on both machines, and the host's repository reachable as
  `git push <host>:<repo>`.

See the [CLI reference](/reference/cli#running-commands) for every flag, the
output format, `--json` and the exit codes.
