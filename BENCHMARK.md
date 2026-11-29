# Benchmark

Real workloads, frozen by a running brumate daemon, then woken by a real request.
Run it yourself:

```sh
bun bench/bench.ts [--hold 60] [--out results.json] [vite] [claude] [codex] [agy]
```

The daemon must run (`brumate install`), and for the best result with Claude Code the
root helper must be installed (see the [README](README.md#root-helper-optional)).
Each workload runs in its own process group. The agents get one tiny prompt per
turn ("reply with one word") in an empty temp directory, so they do not read or
change your files. `bench/results/vite-claude.json` has the raw numbers.

**Machine:** MacBook Pro (M1 Pro, 32 GB), macOS 27.0.1, root helper installed. 2026-11-29.

## Result

Frozen for 60 s, then one request.

| Workload | Footprint running → frozen | RSS running → frozen | Swap file | Freeze + swap | Wake | Request after wake | Same request, warm |
|---|---|---|---|---|---|---|---|
| Vite 7.3.7 dev server, React app with 2000 modules (node 24) | 479 MB → 40 MB | 558 MB → 92 MB | 51 MB | 0.51 s | 0.45 s | 0.54 s | 0.02 s |
| Claude Code 2.1.332, headless `stream-json` (Haiku 5.5) | 138 MB → 4 MB | 246 MB → 87 MB | 24 MB | 0.23 s | 0.42 s | 1.28 s | 0.77 s |

- **Footprint** is the memory the system charges to the process (`phys_footprint`). It
  counts compressed pages, so a plain `SIGSTOP` does not lower it. Swapping does.
- **Wake** is the time from the request to the moment the group runs again. It
  includes the poll interval of the daemon (250 ms) and the restore of the memory.
  The restore itself takes 0.03–0.07 s for a process of 200–700 MB (0.35 s for 1.3 GB in a test).
- **Request after wake** is the full answer time for the first request. The process
  must page its memory back in while it works, so it is slower than the warm request.
  The "same request, warm" column is the same request one more time.

## Claude Code in a terminal (Rex)

A normal interactive `claude` session (2.1.332) in a Rex block:

| Step | Result |
|---|---|
| Footprint running → swapped | 210 MB → 63 MB (34 MB on disk), with the two `node` MCP children swapped too |
| Swap out | 0.18–0.49 s |
| Restore | 0.03–0.05 s (all processes of the group) |
| Focus the block → typed text visible | 0.22 s |

Text typed into the frozen block is kept and shows after the wake.

## Other agents (measured earlier, see [EXPERIMENTS.md](EXPERIMENTS.md))

| Program | RSS → frozen | Footprint frozen | Swap file | Answers after thaw |
|---|---|---|---|---|
| `codex` 0.167.0 (TUI) | 213 → 125 MB | 17 MB | 11 MB | yes |
| `agy` (TUI) | 280 → 140 MB | 57 MB | 14 MB | yes, 4 of 5 runs |

## What is not measured

- A full browser reload of a Vite app (all modules) from swap.
- Machines other than Apple Silicon, and macOS versions other than 27.
- Wake times under heavy memory pressure. When the system swap is almost full, a
  restore can take seconds, because the kernel must page in the compressed memory.
