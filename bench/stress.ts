// brumate stress test: freeze and wake one real Claude Code session many times
// and check that it still answers after every cycle.
//
//   bun bench/stress.ts [--cycles 50] [--hold 3] [--model claude-haiku-5-5]
//
// The daemon must run (`brumate install`). Install the root helper to also test
// the swap of `claude` (see the README); without it, the process is only frozen.
//
// Cycles alternate between two wake paths:
//   input:  a request is sent to the frozen session and brumate wakes it by itself
//   thaw:   `brumate thaw <pid>`, then a request
// Every 10th cycle holds the freeze for 30 s, so open network connections go stale.
// Each request is a tiny Haiku prompt ("pong"), so the test costs almost nothing.
// The session runs in an empty temp directory and does not touch your files.
import { spawn, execFileSync } from "node:child_process";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createInterface } from "node:readline";

const argv = process.argv.slice(2);
const opt = (name: string, fallback: string) => {
  const i = argv.indexOf(name);
  return i >= 0 ? argv[i + 1] : fallback;
};
const cycles = Number(opt("--cycles", "50"));
const hold = Number(opt("--hold", "3"));
const model = opt("--model", "claude-haiku-5-5");

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));
const now = () => performance.now();
const MB = (b: number) => Math.round(b / 2 ** 20);

type View = { pgid: number; state: string; resident: number; footprint: number; disk: number };

const brumate = (...args: string[]) => execFileSync("brumate", args, { encoding: "utf8" });
const view = (pgid: number): View | undefined => (JSON.parse(brumate("ls", "--json")) as View[]).find((t) => t.pgid === pgid);
const stopped = (pid: number) => {
  try {
    return execFileSync("ps", ["-o", "stat=", "-p", String(pid)], { encoding: "utf8" }).includes("T");
  } catch {
    return false;
  }
};
const alive = (pid: number) => {
  try {
    process.kill(pid, 0);
    return true;
  } catch {
    return false;
  }
};

const cwd = mkdtempSync(join(tmpdir(), "brumate-stress-"));
// detached: its own session and process group, like a terminal job or T3 Code.
const child = spawn("claude", ["--input-format", "stream-json", "--output-format", "stream-json", "--verbose", "--model", model], {
  cwd,
  detached: true,
  stdio: ["pipe", "pipe", "ignore"],
});
const pgid = child.pid!;

const waiting = new Set<(m: any) => void>();
createInterface({ input: child.stdout! }).on("line", (l) => {
  try {
    const m = JSON.parse(l);
    for (const f of [...waiting]) f(m);
  } catch {}
});

/** Send one prompt. Resolves when the answer has arrived. */
function ask(timeoutMs = 60_000): Promise<{ ok: boolean; secs: number }> {
  return new Promise((resolve, reject) => {
    const t0 = now();
    const timer = setTimeout(() => {
      waiting.delete(f);
      reject(new Error(`no answer after ${timeoutMs / 1000} s`));
    }, timeoutMs);
    const f = (m: any) => {
      if (m.type !== "result") return;
      clearTimeout(timer);
      waiting.delete(f);
      resolve({ ok: String(m.result).toLowerCase().includes("pong"), secs: (now() - t0) / 1000 });
    };
    waiting.add(f);
    child.stdin!.write(JSON.stringify({ type: "user", message: { role: "user", content: "Reply with the single word: pong. Do not use tools." } }) + "\n");
  });
}

async function waitFor<T>(what: string, f: () => T | undefined | false, secs: number): Promise<T> {
  const end = now() + secs * 1000;
  while (now() < end) {
    const v = f();
    if (v) return v;
    await sleep(100);
  }
  throw new Error(`timeout: ${what}`);
}

type Cycle = { n: number; path: string; held: number; state: string; footprint: number; disk: number; wake: number; answer: number };
const done: Cycle[] = [];

function summary() {
  const swapped = done.filter((c) => c.state === "swapped").length;
  const max = (f: (c: Cycle) => number) => Math.max(0, ...done.map(f)).toFixed(2);
  const avg = (f: (c: Cycle) => number) => (done.reduce((a, c) => a + f(c), 0) / Math.max(1, done.length)).toFixed(2);
  console.log(`\n${done.length}/${cycles} cycles ok; swapped in ${swapped}, frozen only in ${done.length - swapped}`);
  console.log(`wake (s): avg ${avg((c) => c.wake)}, max ${max((c) => c.wake)}; answer (s): avg ${avg((c) => c.answer)}, max ${max((c) => c.answer)}`);
  const sw = done.filter((c) => c.state === "swapped");
  if (sw.length) console.log(`swapped footprint: ${MB(Math.min(...sw.map((c) => c.footprint)))}–${MB(Math.max(...sw.map((c) => c.footprint)))} MB, disk ${MB(Math.min(...sw.map((c) => c.disk)))}–${MB(Math.max(...sw.map((c) => c.disk)))} MB`);
}

let failed = false;
try {
  console.log(`claude ${model}, pgid ${pgid}, ${cycles} cycles, hold ${hold} s`);
  const first = await ask();
  console.log(`first answer: ${first.secs.toFixed(2)} s, ok ${first.ok}`);
  await waitFor("brumate tracks the session", () => view(pgid), 40);

  for (let n = 1; n <= cycles; n++) {
    const path = n % 2 ? "input" : "thaw";
    const held = n % 10 === 0 ? 30 : hold;
    brumate("freeze", String(pgid));
    // With the helper the group becomes "swapped"; without it, "frozen".
    const v = await waitFor("group is frozen", () => {
      const x = view(pgid);
      return x && (x.state === "swapped" || x.state === "frozen") && x;
    }, 15);
    await sleep(held * 1000);
    const frozen = view(pgid) ?? v;
    if (frozen.state === "running") throw new Error(`cycle ${n}: the group woke by itself while idle`);

    const t0 = now();
    let wake: number;
    let answer;
    if (path === "input") {
      const p = ask();
      p.catch(() => {}); // an error is reported below
      await waitFor("process runs again", () => !stopped(pgid), 30).catch(() => {
        throw new Error(`cycle ${n}: input did not wake the group (state ${view(pgid)?.state})`);
      });
      wake = (now() - t0) / 1000;
      answer = await p;
    } else {
      brumate("thaw", String(pgid));
      wake = (now() - t0) / 1000;
      answer = await ask();
    }
    if (!answer.ok) throw new Error(`cycle ${n}: wrong answer`);
    if (!alive(pgid)) throw new Error(`cycle ${n}: process is gone`);
    done.push({ n, path, held, state: frozen.state, footprint: frozen.footprint, disk: frozen.disk, wake, answer: answer.secs });
    console.log(
      `cycle ${String(n).padStart(2)} ${path.padEnd(5)} held ${String(held).padStart(2)} s: ${frozen.state.padEnd(7)} ${String(MB(frozen.footprint)).padStart(4)} MB (disk ${String(MB(frozen.disk)).padStart(3)} MB), wake ${wake.toFixed(2)} s, answer ${answer.secs.toFixed(2)} s`,
    );
    await sleep(1500);
  }
} catch (e) {
  failed = true;
  console.log(`\nFAILED: ${e}`);
  console.log(`process: ${execFileSync("ps", ["-o", "pid,stat,rss,etime", "-p", String(pgid)], { encoding: "utf8" }).trim().split("\n").slice(1).join(" ") || "gone"}`);
  console.log(`brumate: ${JSON.stringify(view(pgid))}`);
} finally {
  try {
    process.kill(-pgid, "SIGCONT");
    process.kill(-pgid, "SIGTERM");
  } catch {}
  rmSync(cwd, { recursive: true, force: true });
}
summary();
process.exit(failed ? 1 : 0);
