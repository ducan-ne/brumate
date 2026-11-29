# brumate experiments (2026-11-08, macOS Darwin 27, 32 GB RAM)

## 1. Freeze a real dev server (ultravibe, `remix vite:dev`, started by `portless`)

portless starts `bun run dev` as a session leader with no controlling TTY
(`Ss`, TPGID 0). `kill -STOP -<pgid>` freezes bun, node, esbuild, workerd and
dart-sass together, and no shell job control is involved.

| Step | node RSS | compressed (`top` cmprs) |
|---|---|---|
| Start | 1.6 GB | 0 |
| After one page load (headless Chrome) | 4.0 GB | 0 |
| Settled | 3.2 GB | 0 |
| Frozen 90 s, normal system load | 2.0 GB | 454 MB |
| Frozen, `memory_pressure -p 8` for 15 s | 60 MB | 2.18 GB |
| Frozen, pressure for 60 s | 5 MB | 2.18 GB |

- `footprint` includes compressed pages, so it does not go down. Use RSS and cmprs.
- Thaw from the compressor: a waiting request is served 0.3 s after `SIGCONT`.
- Thaw from swap: a waiting request is served 1.26 s after `SIGCONT`. Then requests take 80–150 ms.
- After thaw, only touched pages come back (RSS 389 MB, 1.87 GB stays compressed).
- Not measured: a full browser reload (all modules) from swap.

### Wake signal for frozen servers
`proc_pidfdinfo(PROC_PIDFDSOCKETINFO)` on the frozen pid (see `sockq.c` logic):
the listener shows `soi_qlen = N` for N waiting connections. No root needed.
`netstat -Lan` shows no TCP sockets on this macOS version, so do not use it.

## 2. SIGSTOP on a foreground program in a Rex block

| Case | Result |
|---|---|
| A: STOP/CONT only the child under bash | Fails. bash prints `Stopped`, takes the terminal, the child dies with EINTR. |
| B: STOP shell then child; CONT child then shell | Works, 20/20. The child stays foreground and gets input. |
| C: `rex run --shell=none -- cmd` (parent is Rex server) | Works. No shell job control. |

Input typed into a frozen block is kept and delivered after thaw.
`FIONREAD` on the slave TTY and the TTY atime/mtime did **not** change while
input was waiting, so they are not a wake signal. Use Rex focus events
(`session_view_changed` → `focused_block_id`) to thaw before the user types.

## Rex API facts
- `session.view`: `active_window_id`, `windows[].focused_block_id`.
- `rex events --all --json`: `session_view_changed` on focus change.
- `block.method` `process`: `foreground.pid`, `argv0`, `cwd`, `ancestors`.
- No app-level focus (is Rex frontmost): use NSWorkspace.

## 3. Can a process be paged out on request? (no)

Test on the process's own 512 MB anonymous memory (Darwin 27):

| Call | Result |
|---|---|
| `madvise(addr, len, MADV_PAGEOUT)` | `-1 ENOTSUP` |
| `mach_vm_behavior_set(..., VM_BEHAVIOR_PAGEOUT)` | `KERN_INVALID_ARGUMENT` |

Resident memory did not change. macOS has no user API that compresses or swaps
out a chosen range, not even in the caller's own memory. Compression and NVMe
swap happen only under system memory pressure, coldest pages first.

Code signing of the targets:
- `node` (mise, 24.15): hardened runtime, `get-task-allow = true`,
  `allow-dyld-environment-variables = true`. A root process should be able to get
  its task port (not tested).
- `claude` (2.1.319): hardened runtime, no `get-task-allow`. Its task port is
  expected to be blocked, even for root, while SIP is on (not tested).

## 4. Frozen Claude Code under mild memory pressure

Claude 2.1.319 resumed on a 155.8 MB conversation (~410 MB RSS), frozen with
`brumate freeze`. Control: an idle, not frozen, headless Claude (~530 MB RSS).
Pressure: `memory_pressure -p 40` (system went from ~78% free to 40% free).

| Run | Frozen Claude RSS / compressed | Control RSS / compressed |
|---|---|---|
| Frozen 1 min, short pressure | 406 → 312 MB / 21 MB | 528 → 156 MB (lowest) / 147 MB |
| Frozen 15 min, pressure held 20 s | 311 → 311 MB / 21 MB | 251 → 203 MB (lowest) / 91 MB |

Swap use did not change in either run. Mild pressure was met by dropping clean
pages and compressing a little; the frozen Claude kept its anonymous memory in
RAM. Compare section 1: under strong pressure (`-p 8`) a frozen Vite went from
2.0 GB to 5 MB RSS. So freezing does not move a process to the front at once;
the kernel takes a frozen process's memory only when the pressure is strong.

Wake from focus: running 0.14 s after the focus command, typed text visible in
Claude's input within 0.48 s (memory still resident).

## 5. Per-process swap to NVMe through the task port (works for node)

`task_for_pid` as the normal user (no root, Developer Mode off):
node 24.15 ✅ (`get-task-allow`), bun (all installed versions) ❌, claude ❌.

Prototype (`swapproto`, scratchpad): the process must be stopped.
- out: walk regions with `mach_vm_region_recurse`; take read-write, not
  executable, not wired, anonymous regions that are `SM_PRIVATE`, or
  `SM_COW`/`SM_TRUESHARED` with `ref_count == 1`. Copy them with
  `mach_vm_read_overwrite`, skip all-zero pages, write runs to a zstd file and
  fsync. Only then replace each region with fresh zero-fill memory at the same
  address: `mach_vm_map(VM_FLAGS_FIXED | VM_FLAGS_OVERWRITE | tag)` with the
  old protection, max protection and inheritance. A region that cannot be
  replaced (one 64 MB region gave `KERN_PROTECTION_FAILURE`) is skipped.
- in: `mach_vm_write` each run from a buffer that is NOT page-aligned. With an
  aligned buffer the kernel shares the pages copy-on-write, the restored memory
  becomes `SM_TRUESHARED`, and the next swap-out skips it.
- `VM_BEHAVIOR_REUSABLE` is not enough: it lowers the footprint, but resident
  memory stays until there is memory pressure.

Results:

| Target | Resident before → after out | File | Out | In |
|---|---|---|---|---|
| node test, 800 MB known data, 4 cycles | 1007 → 39–59 MB | 373–381 MB | 0.5–0.8 s | 0.85 s |
| ultravibe Vite (remix vite:dev), 4 cycles | 752 → 87–127 MB | 93–104 MB | 0.78 s | 0.58 s |

- The test process checked all its data every second after each cycle: always ok.
- Vite: a request that waited during the swap got 200, 0.72 s after the restore
  started. Each full page reload in headless Chrome after a cycle gave the same
  DOM (5,288,683 bytes). No crash in the Vite output.

### In brumate (`src/swap.rs`), same machine

Test daemon with its own HOME, `brumate freeze` by hand, wake by request.

| Case | Result |
|---|---|
| node test server, 1 GB known data | 989 → 41 MB, file 379 MB, out 0.74 s. A request woke it: answer `ok` after 1.07 s (restore 0.91 s). |
| Daemon killed with SIGKILL while swapped, then started again | Adopted as swapped, `brumate thaw` restored it, data ok. |
| Daemon stopped with SIGTERM while swapped | Restored (0.92 s) and thawed, data ok. |
| `kill -CONT` from outside while swapped | Next scan: "continued by someone else", process killed, file removed. |
| ultravibe Vite, found by discovery, 3 cycles | RSS 142–184 MB while swapped, file 93–105 MB, out 0.5–1.3 s, restore 0.55–0.70 s, first request 200 in 0.84–1.02 s. |

The pages after each cycle were identical, and identical to a control load
without a freeze. (The very first load on a fresh server differs: Vite adds one
more UnoCSS module after warm-up.)

## 6. Browser tabs (Aside, Chromium 155)

- Renderers refuse the task port (hardened runtime, `restrict`, no
  `get-task-allow`), so brumate cannot swap them. Same for Google Chrome.
- CDP through `chrome://inspect/#remote-debugging` (port in
  `~/Library/Application Support/Aside/DevToolsActivePort`, WebSocket only).
- Test tab with 400 MB of known data, in the background:

| Tab | Timer ticks | RSS / footprint after 30 s |
|---|---|---|
| Frozen (`Page.setWebLifecycleState: frozen`) | stopped, and still stopped after the CDP client disconnected | 553 → 126 MB / 440 MB |
| Not frozen (control) | running (throttled) | 553 → 114 MB / 440 MB |

macOS compressed both renderers within 20 s (system at 53% free). The footprint
did not change, so the memory is compressed, not freed. Freeze stops CPU use
and keeps all state, but it does not change memory. Only a discard frees the
footprint. The test data compresses very well; real pages compress less.

## 7. Root helper (`swapd`): swap Claude Code and bun

SIP on this Mac: custom configuration, "Debugging Restrictions: disabled".
`task_for_pid` as root works for claude, bun and Aside renderers.

Helper checks (raw requests): a root process (`syslogd`) → "does not belong
to uid 501"; an own running process → "not stopped"; a wrong start time →
"process is gone"; an own stopped process → swapped and restored.

First version: Claude Code (2.1.319, resumed on a large conversation, plus
its MCP children `node` and `browse`) crashed after the 2nd cycle with
`EXC_BREAKPOINT` in a signal handler on a `_pthread_wqthread` worker thread.
Also, from the 2nd cycle about 245 MB per process stayed in RAM: restored pages
stayed copy-on-write shared with the long-lived helper's buffer.

Fixes: skip `VM_MEMORY_STACK` regions (the kernel writes to GCD worker stacks
while the process is stopped, so a restore undid those writes); restore from a
`mach_vm_allocate` buffer that is freed right after `mach_vm_write`. This is
the likely cause, not proven: after the fix the crash did not come back.

| Test after the fixes | Result |
|---|---|
| Claude Code, 8 cycles (runs 20 s between cycles) | alive; footprint while swapped 8–36 MB (normal ~400 MB); 35–39 MB on disk; typed text visible 0.25–0.29 s after focus |
| bun, 600 MB known data, 4 cycles | data ok each cycle; footprint while swapped 1.4–3.8 MB (before the fix: ~245 MB from cycle 2) |
| Daemon SIGKILL while Claude swapped, then restart | adopted as swapped, woke by focus, typed text visible |

The "27 s" wake time in the first run was a test error: Claude puts a
non-breaking space after `❯`, so the check did not match.

## 8. Programs driven through stdin (T3 Code), and `--dev "node --watch"`

T3 Code (Electron/Node) starts headless Claude Code (`claude --output-format
stream-json --input-format stream-json ...`) with stdio on Unix socket pairs,
not pipes (`lsof`: fd 0 is `unix`). Unread input: `soi_rcv.sbi_cc` of fd 0 for
a socket, `vst_size` of `PROC_PIDFDPIPEINFO` for a pipe.

Stand-in for T3 Code (`t3driver.py`: same stdio setup, Haiku model), test
daemon with the root helper, `brumate freeze`, then a new message:

| Cycle | Claude footprint while swapped | Restore | First output | Answer |
|---|---|---|---|---|
| 1 | 5.4 MB | 1.10 s | +1.41 s | `pong2` at +2.58 s |
| 2 | 15 MB | 0.19 s | +0.48 s | `pong3` at +1.64 s |

`node --watch srvtest.js` (1 GB known data): found by `--dev "node --watch"`,
1056 → 77 MB RSS while swapped (383 MB file), a request answered `ok` after
1.25 s, data check ok.

Not tested: whether T3 Code itself sends something on its own (a keepalive)
that would wake a frozen session, or times out while a session is frozen.

## 9. Codex and Antigravity (`agy`): blocking stdin readers

Headless: `codex app-server` (JSON-RPC over stdio) and `agy acp` (ACP over
stdio; T3 Code runs the same server as `agy_acp_server.par`). Both read fd 0,
a Unix socket.

First result: a frozen `agy` never woke on a new request, and `codex` woke
1 s after the freeze with no request.

**No wake.** `cat` with a socket on stdin, frozen by brumate, then one line
written: `sleep 30` (never reads) woke after 0.4 s, `cat` never. A thread
that sleeps in `read()` takes the data while the process is stopped: the
kernel wakes the thread, copies the data, and holds the thread before it
returns to user mode. The socket buffer stays empty (`sbi_cc` 0). Go (`agy`),
Rust/tokio (`codex`) and Python read stdin this way; Node uses kqueue, so its
data stays in the buffer.

Signals that do not work on macOS 27:
- `sbi_flags` of the receive buffer: always `0x104` (`SB_RECV|SB_UNIX`).
  Newer XNU counts waiters in `sb_waiters`, which `proc_info` does not export.
  (`PIPE_WANTR` in `pipe_status` works, but only for pipes.)
- `pth_run_state` of `PROC_PIDTHREADINFO`: the thread stays `WAITING` (it now
  waits on the suspend).
- Thread system time: it goes up with the read, but timers also make it go
  up (`agy`: +133 µs at +30 s without input).

Signal that works: the thread registers (`thread_get_state`, through the task
port). A thread blocked in a read has the syscall number in `x16` (read,
readv, recvfrom, recvmsg, and their `_nocancel` forms), fd 0 in `x0`, and
`pc` right after `svc #0x80`. When the read completes, the kernel writes the
byte count into `x0` before it holds the thread. Test: `node -e
"fs.readSync(0, ...)"`, stopped: 1 such thread; one write: 0 threads, and
`sbi_cc` still 0. brumate counts these threads at the freeze, and wakes the
group when the count goes down.

**False wake.** The log reason: `318 unread bytes on port 52785`. `agy` keeps
HTTPS connections to Google; the servers send data (HTTP/2 pings, TLS
tickets). Only connections to a listening port of the group carry requests,
so now only those count.

**Group of an app.** The log showed `tracking group 17686 (claude -p ...)`;
17686 is the T3 Code app. T3 Code starts some short `claude -p` calls without
a new process group. brumate now skips groups that an app executable leads.

TUIs (`tui.py`, a pseudo-terminal; freeze, 5 s, thaw, then type a prompt):

| TUI | RSS → frozen | footprint frozen | swap file | answered after thaw |
|---|---|---|---|---|
| `codex` 0.167.0 | 213 → 125 MB | 17 MB | 11 MB | yes |
| `agy` | 280 → 140 MB | 57 MB | 14 MB | yes, 4 of 5 runs (the first run: the test typed before the TUI was ready) |
