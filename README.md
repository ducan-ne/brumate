# brumate

Freeze idle dev servers and terminal programs (Claude Code) on macOS, so the
kernel compresses their memory and moves it to swap. A request to a frozen
server, or focus on a frozen Rex block, thaws it automatically. After a long
idle time (default 12 h) brumate ends the process to free the swap space.

## How it works

- Every 10 s the daemon finds your dev servers by argv and tracks their
  process group. `--dev` gives the list (default `vite`, `rsbuild`, `rspack`).
  An entry can have more words, for example `--dev "node --watch"`; each word
  must match the next argv entry by file name. `vite:dev` style subcommands
  also match.
- It also tracks programs named by `--tui` (default `claude`) when they are the
  foreground program of a Rex block, or when another program drives them
  through stdin (a pipe or a Unix socket), as T3 Code does with headless
  Claude Code. A `rex do` Lua script (`src/rex_watch.lua`) reports block focus
  and foreground pids over one Rex connection.
- A group is idle when it uses less than 3% of one core and its Rex block is
  not focused. After the idle threshold (default 1 h) the daemon sends
  `SIGSTOP` to the group. It only does this when there is a way to wake the
  group: a listening TCP socket, a Rex block, or a stdin pipe or socket.
- Every 250 ms the daemon reads the socket queues of frozen groups and the
  stdin of driven programs (`proc_pidfdinfo`). A waiting connection, unread
  request bytes, or unread stdin → `SIGCONT`.
- When a frozen Rex block gets focus → `SIGCONT`. Keys typed into a frozen
  block are kept and delivered after the thaw.
- Right after the freeze, each process of the group with more than 32 MB
  resident memory is swapped to disk by brumate itself, if the process gives
  its task port (`node` does; `bun` and `claude` do not, so they stay only
  frozen). brumate copies its private memory to
  `~/Library/Application Support/brumate/swap/<pid>-<start>.zst`, fsyncs it,
  records it in `state.json`, and then replaces that memory with empty pages,
  so the RAM is free at once (Vite: ~1 GB → ~150 MB RAM, ~100 MB on disk,
  ~0.6 s). On wake it writes the file back (~0.6 s), deletes it, then sends
  `SIGCONT`.
- With the root helper (`sudo brumate install-swapd`), every process can be
  swapped, also `claude` and `bun`. Root gets any task port when the SIP
  debugging restrictions are off (`csrutil status`: "Debugging Restrictions:
  disabled"). The helper is a LaunchDaemon (`local.brumate.swapd`, binary
  copied to `/Library/PrivilegedHelperTools`, files in
  `/var/db/brumate/<uid>/`, root only). It swaps only stopped processes of the
  user who connects (checked with `getpeereid`), never root or setuid
  processes, and the user cannot read the files. The daemon uses the helper
  when it answers at startup; otherwise it swaps locally. Claude Code: ~400 MB
  → ~35 MB footprint, ~40 MB on disk, wake by focus in ~0.3 s.
- Thread stacks are not swapped: the kernel writes to the stacks of GCD
  worker threads also while a process is stopped, and a restore would undo
  that (Claude Code crashed this way in a test).
- A swapped process must never run without its memory. If the restore fails,
  if the file is missing, or if someone else continues the process, brumate
  kills it. The 12 h rule kills swapped processes before it ends the group.
- After `--kill-after` idle (default 12 h) a frozen group gets `SIGTERM` and
  `SIGCONT`, and `SIGKILL` 10 s later if it is still alive.
- If the group is the foreground job of a terminal, its shell is stopped first
  and continued last. Otherwise the shell takes the terminal back.
- The daemon never freezes its own process group or a group of one of its
  ancestors (taken at startup). So a test daemon started from a Claude Code
  session never freezes that session.
- Frozen groups are saved in `~/Library/Application Support/brumate/state.json`.
  After a crash the daemon takes them back (swapped memory too). On SIGTERM it
  restores and thaws everything.

See `EXPERIMENTS.md` for the measurements behind this design.

## Use

```sh
cargo install --path .
brumate install --idle 1h --kill-after 12h --tui claude \
  --dev vite --dev rsbuild --dev rspack --dev "node --watch"
                            # LaunchAgent local.brumate, logs in ~/Library/Logs/brumate.log
brumate ls                  # STATE is running, frozen, swapped or ending; DISK is the swap file size
brumate freeze <pid>        # freeze any process group now (e.g. a Claude Code session)
brumate thaw <pid> | --all
brumate uninstall
sudo brumate install-swapd  # optional root helper: swap claude, bun and others too
sudo brumate uninstall-swapd
```

`brumate daemon --idle 30s --kill-after 2m --tui fakeclaude` runs the daemon in
the foreground for testing. Stop the LaunchAgent first, so only one daemon runs.

A focused block counts as active. The Rex API reports a focused block for each
session the app shows, but not which session is on screen and not whether Rex
is the frontmost app.

Manually frozen groups without a listening socket (for example a TUI) do not
wake by themselves. Use `brumate thaw`.
