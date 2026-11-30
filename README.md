# brumate

Freeze idle dev servers and coding agents on macOS, and swap their memory to disk.
A frozen process uses almost no RAM and no CPU. A request wakes it in under half a
second. Focus on its [Rex](#rex) block wakes it in about 0.15 s.

```
$ brumate ls
   PGID  STATE              IDLE       RSS  FOOTPRINT      DISK  PORTS        COMMAND
  39712  swapped             38s      92 MB      39 MB     51 MB  5199         node node_modules/.bin/vite --port 5199 --strictPort
  33658  swapped (rex)    2m 48s     243 MB      63 MB     33 MB  54015        claude --dangerously-skip-permissions
```

> **Experimental.** brumate changes the memory of running processes. Read
> [Risks](#risks) before you use it on work you cannot lose.

## Results

Apple M1 Pro, 32 GB, macOS 27. Frozen for 60 s, then woken by a real request.
Details and method: [BENCHMARK.md](BENCHMARK.md).

| Workload | Footprint running → frozen | Swap file | Wake |
|---|---|---|---|
| Vite dev server (2000 modules) | 479 MB → 40 MB | 51 MB | 0.45 s |
| Claude Code, headless | 138 MB → 4 MB | 24 MB | 0.42 s |
| Claude Code, in a Rex block | 210 MB → 63 MB | 34 MB | 0.12–0.18 s (focus to running), 0.22 s (to typed text) |

Footprint is the sum over the whole process group, for example `claude` and its MCP
servers. A single `claude` process without MCP servers is smaller: 189–195 MB running
and 8–26 MB frozen. While a group is frozen, the RAM is free. After the wake the
memory is back in RAM, but the system counts it for the process only when the process
touches it, so the footprint grows again as the process works.

## Install

brumate needs macOS on Apple Silicon and a Rust toolchain.

```sh
cargo install --git https://github.com/ducan-ne/brumate
brumate install     # LaunchAgent local.brumate, logs in ~/Library/Logs/brumate.log
brumate ls          # what brumate tracks
```

By default it freezes a group after 1 h without activity. To see it sooner, set
`idle = "10m"` in the [config file](#configuration). Or try it at once on any
process group:

```sh
brumate freeze <pid>
brumate ls          # STATE: frozen or swapped; DISK: size of the swap file
brumate thaw <pid>
```

## What it freezes, and what wakes it

| Group | Found by | Wakes on |
|---|---|---|
| Dev servers: `vite`, `rsbuild`, `rspack` (add more in the [config file](#configuration)) | argv, every 10 s | a waiting connection on a listening port of the group |
| Coding agents: `claude`, `codex`, `agy`, `agy_acp_server.par` (add more in the [config file](#configuration)) | the foreground program of a [Rex](#rex) block, or a program that another program drives through stdin (for example T3 Code) | focus on the Rex block, or unread input on stdin |

A group is idle when it, together with the commands it started (also those in their own
process groups), uses less than 3% of one core and its Rex block is not focused.
brumate only freezes a group when it has a way to wake it. A plain terminal that is
not Rex has no wake signal, so a `claude` there is not tracked.
You can still freeze it by hand and thaw it with `brumate thaw`.

After `kill_after` (default 12 h) a frozen group is ended, to free its swap space.

## Configuration

Settings live in `~/.config/brumate/config.toml` (or `$XDG_CONFIG_HOME/brumate/config.toml`).
The file is optional, and so is every key:

```toml
idle = "1h"          # freeze a group after this much idle time
kill_after = "12h"   # end a frozen group after this much idle time (must be longer than idle)

# These add to the built-in lists (vite, rsbuild, rspack and claude, codex, agy, agy_acp_server.par).
dev = ["node --watch"]   # argv words, matched by file name; more words are allowed
tui = ["aider"]          # name of a coding agent or other terminal program

# Never track a group that matches. This wins over the lists above, built-in tools included.
ignore = ["codex", "vite --port 5173"]
```

The daemon reads the file at start. After a change, run `brumate install` to restart it.
`brumate install` checks the file first, so a mistake (for example a misspelled key) stops
the install with a message and does not leave a daemon that crashes in a loop.

## Requirements

- macOS on Apple Silicon (the wake detection reads arm64 thread registers).
- **No SIP change is needed for the default mode.** Freeze works for every
  process. Swap works for programs that give their task port to the same user:
  `node` does (Vite and others), `bun` and `claude` do not. Those stay frozen,
  but their memory stays in RAM.
- **Bun does not give its task port yet.** Checked on 2026-11-30 as a normal user: Bun 1.4.5
  (latest stable) and 1.4.6-canary both refuse, and so does Claude Code 2.1.332, which
  is built on Bun 1.4.6. Their builds have no `get-task-allow` entitlement, and `node` has it.
  Until Bun changes this, swapping `bun` and `claude` needs the root helper below, and the
  helper needs the SIP debugging restriction off. When a Bun release works without it,
  this note and the helper step for Bun go away.

### Root helper (optional)

| | Without the helper | With the helper |
|---|---|---|
| Freeze (no CPU use) | all programs | all programs |
| Swap memory to disk | `node` (Vite and others) | also `claude`, `bun` and others |
| SIP change | none | debugging restrictions off |

Freeze alone does not free RAM. A frozen process keeps its memory until the system is
under strong pressure, and compressed pages still count against it
([EXPERIMENTS.md](EXPERIMENTS.md)). Swap frees the RAM at once.

To swap `claude`, `bun` and other programs that refuse, install the root helper:

```sh
sudo brumate install-swapd
brumate install        # restart the daemon so it uses the helper
```

The helper needs the task port of other processes. macOS gives it to root only when
the SIP **debugging restrictions** are off. Check with `csrutil status`: it must say
`Debugging Restrictions: disabled`. To turn only this part off, boot into Recovery
and run:

```sh
csrutil enable --without debug
```

This turns off only the debugging restriction, not all of SIP. The protection of
system files and kernel extensions stays on (`csrutil status` shows each part). But
**this lowers the security of your Mac.** Any root process can then read and change
the memory of your other processes, so malware with root gets more power. Apple does
not support the setting. You can undo it: boot into Recovery and run `csrutil enable`.
Do not do it on a Mac that your employer manages; management tools can flag it. Do it
only if you accept this. Without it, brumate still works (see above).

What the helper does and does not do: it is a LaunchDaemon (`local.brumate.swapd`,
binary in `/Library/PrivilegedHelperTools`, files in `/var/db/brumate/<uid>/`, root
only). It swaps only stopped processes of the user who connects (checked with
`getpeereid`), never root or setuid processes, and the user cannot read the files.
Remove it with `sudo brumate uninstall-swapd`.

### Rex

[Rex](https://www.superlogical.com/rex) is the terminal multiplexer that brumate reads focus and
foreground processes from (a `rex do` Lua script, `src/rex_watch.lua`). It is optional:
without it, dev servers and agents that other programs drive through stdin still work.

## Risks

- **A swapped process must never run without its memory.** brumate puts the memory
  back before it continues the process. If the restore fails, if the file is missing,
  or if someone else continues the process, brumate kills it. Work that the process
  did not save is lost.
- **Early versions lost data.** A bug restored old memory over data that the kernel
  wrote while the process was stopped (a blocking `read()` that finished). It is
  fixed and tested, but this tool is young. Please open an issue if a process hangs after a wake.
- **Frozen means no clock.** A frozen process misses timers and keepalives. Open
  network connections can time out while it sleeps. Agents and servers usually
  reconnect; some do not.
- **Memory pressure.** When the system swap is almost full, a restore can take
  seconds, because the kernel must page the data back in.
- brumate never freezes a group that a macOS app leads, its own process group, or the
  group of one of its ancestors.

## Stop and remove

If a process looks stuck, or you want brumate gone, go in this order:

```sh
brumate thaw --all                # wake and restore every frozen or swapped group now
brumate uninstall                 # stop the daemon and remove the LaunchAgent
sudo brumate uninstall-swapd      # remove the root helper (if you installed it)
cargo uninstall brumate           # remove the binary
```

- **Never send `SIGCONT` yourself to a swapped process** (`kill -CONT`). It would run
  without its memory, so brumate kills it. Use `brumate thaw <pid>`.
- If the daemon is not running while a group is frozen, start it again with
  `brumate install`. It takes the groups back from `state.json` and restores them.
  On stop, the daemon restores and thaws everything by itself.
- `sudo brumate uninstall-swapd` refuses to run while a process is swapped through the
  helper. Run `brumate thaw --all` first.
- To turn the SIP debugging restriction back on, boot into Recovery and run
  `csrutil enable`.
- Logs: `~/Library/Logs/brumate.log` (daemon) and `/var/log/brumate-swapd.log` (helper).
  State: `~/Library/Application Support/brumate/` (`state.json`, `swap/`); the helper
  keeps its files in `/var/db/brumate/<uid>/`.

## Commands

```sh
brumate install             # install the LaunchAgent, or restart it to apply a changed config
brumate uninstall
brumate ls [--json]         # STATE: running, frozen, swapped or ending
brumate freeze <pid>        # freeze the process group of <pid> now
brumate thaw <pid> | --all
sudo brumate install-swapd  # optional root helper
sudo brumate uninstall-swapd
```

`brumate daemon --config test.toml` runs the daemon in the foreground for testing. Stop the LaunchAgent first, so only one daemon runs.

## How it works

1. **Find.** Every 10 s the daemon finds dev servers by argv and agents by their
   Rex block or stdin driver, and tracks their process group.
2. **Freeze.** After the idle time, it sends `SIGSTOP` to the group. If the group is
   the foreground job of a terminal, it stops the shell first and continues it last,
   so the shell does not take the terminal back.
3. **Swap.** Each process with more than 32 MB resident memory is swapped to disk by
   brumate itself through its task port: it copies the private, writable memory to
   `~/Library/Application Support/brumate/swap/<pid>-<start>.zst` (zstd, in 8 MB
   frames, on all cores), fsyncs the file, records it in `state.json`, and then
   replaces that memory with empty pages. The RAM is free at once. Thread stacks stay
   in RAM, because the kernel writes to them while the process is stopped.
4. **Watch.** Every 250 ms the daemon reads the socket queues of frozen groups and
   the stdin of driven programs. A waiting connection or unread input → wake.
   Programs that sit in a blocking `read()` on stdin (Go, Rust, Python) take the data
   even while stopped, so brumate reads their thread registers instead: when fewer
   threads wait in a `read` on fd 0 than at the freeze, input came.
5. **Wake.** brumate writes the file back (on all cores, keeping any byte that the
   kernel wrote after the swap), deletes it, then sends `SIGCONT`. A frozen Rex block
   also wakes on focus; keys typed into it are kept and delivered after the wake.
6. **End.** After `kill_after`, a frozen group gets `SIGTERM` and `SIGCONT`, then
   `SIGKILL` 10 s later if it is still alive. Swapped processes are killed first.

Frozen groups are saved in `~/Library/Application Support/brumate/state.json`. After
a crash the daemon takes them back, with their swapped memory. On `SIGTERM` it
restores and thaws everything.

macOS has no API to page out one chosen process, so brumate does the swap itself.
[EXPERIMENTS.md](EXPERIMENTS.md) has the measurements and failed attempts behind this
design.

## Development

```sh
cargo test      # the swap tests need `node` and a task port for it
cargo clippy --all-targets
bun bench/bench.ts vite claude
```

## License

[MIT](LICENSE)
