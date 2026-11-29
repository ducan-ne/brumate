// brumate benchmark: start real workloads, freeze them with the running
// brumate daemon, measure their memory, then wake them with a real request.
//
//   bun bench/bench.ts [--hold 60] [--out file.json] [vite] [claude] [codex] [agy]
//
// Each workload runs in its own process group, as under a terminal or T3 Code.
// The agents get one tiny prompt per turn ("reply with one word"), in an
// empty temp directory, so they do not read or change your files.
import { spawn, execFileSync, type ChildProcess } from "node:child_process";
import { mkdtempSync, writeFileSync, existsSync, mkdirSync, rmSync, readFileSync } from "node:fs";
import { tmpdir, cpus, totalmem } from "node:os";
import { join } from "node:path";
import { createInterface } from "node:readline";

const DEBUG = !!process.env.BENCH_DEBUG;
const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));
const now = () => performance.now();
const MB = (b: number) => Math.round(b / 2 ** 20);

// ---- brumate ---------------------------------------------------------------

type View = { pgid: number; state: string; resident: number; footprint: number; disk: number };

function brumate(...args: string[]): string {
  return execFileSync("brumate", args, { encoding: "utf8" });
}

/** Memory of a group, from the daemon (summed over all members). The daemon
 * finds the workload by itself within one scan (10 s). */
async function view(pgid: number): Promise<View> {
  for (let i = 0; i < 40; i++) {
    const v = (JSON.parse(brumate("ls", "--json")) as View[]).find((t) => t.pgid === pgid);
    if (v) return v;
    await sleep(500);
  }
  throw new Error(`brumate does not track group ${pgid}; is the daemon running with this workload in its dev or tui list?`);
}

function stopped(pid: number): boolean {
  try {
    return execFileSync("ps", ["-o", "stat=", "-p", String(pid)], { encoding: "utf8" }).includes("T");
  } catch {
    return false;
  }
}

/** Resolves with the time when the process runs again. */
async function waitRunning(pid: number, t0: number): Promise<number> {
  while (stopped(pid)) await sleep(5);
  return now() - t0;
}

// ---- workloads ---------------------------------------------------------------

type Turn = { firstOutput: number; done: number; ok: boolean };

interface Workload {
  name: string;
  what: string;
  child: ChildProcess;
  /** Warm the workload up (first turn, module graph). */
  warm(): Promise<void>;
  /** One request, timed from the moment it is sent. */
  request(): Promise<Turn>;
}

function start(cmd: string, args: string[], cwd: string, env: Record<string, string> = {}): ChildProcess {
  // detached: a new session and process group, like T3 Code and terminal jobs.
  const child = spawn(cmd, args, { cwd, detached: true, stdio: ["pipe", "pipe", "ignore"], env: { ...process.env, ...env } });
  child.on("error", (e) => console.error(`${cmd}: ${e.message}`));
  return child;
}

/** NDJSON lines from a child's stdout, with a listener per waiting request. */
function lines(child: ChildProcess) {
  const listeners = new Set<(m: any) => void>();
  createInterface({ input: child.stdout! }).on("line", (l) => {
    let m: any;
    try {
      m = JSON.parse(l);
    } catch {
      return;
    }
    if (DEBUG) console.log(`    < ${l.slice(0, 200)}`);
    for (const f of listeners) f(m);
  });
  const send = (m: object) => {
    if (DEBUG) console.log(`    > ${JSON.stringify(m).slice(0, 200)}`);
    child.stdin!.write(JSON.stringify(m) + "\n", (e) => DEBUG && console.log(`    written ${e ?? ""}`));
  };
  /** Send m, resolve when done(msg) is true. firstOutput is the first line after the send. */
  const turn = (m: object, done: (msg: any) => any, timeoutMs = 180_000) =>
    new Promise<{ firstOutput: number; done: number; last: any }>((resolve, reject) => {
      const t0 = now();
      let first = 0;
      const timer = setTimeout(() => {
        listeners.delete(f);
        reject(new Error("timeout"));
      }, timeoutMs);
      const f = (msg: any) => {
        first ||= now() - t0;
        if (done(msg)) {
          clearTimeout(timer);
          listeners.delete(f);
          resolve({ firstOutput: first, done: now() - t0, last: msg });
        }
      };
      listeners.add(f);
      send(m);
    });
  return { send, turn };
}

const PROMPT = "Reply with the single word: pong. Do not use tools.";
const pong = (s: unknown) => typeof s === "string" && s.toLowerCase().includes("pong");

function claude(cwd: string): Workload {
  const model = process.env.BENCH_CLAUDE_MODEL ?? "claude-haiku-5-5";
  const child = start("claude", ["--input-format", "stream-json", "--output-format", "stream-json", "--verbose", "--model", model], cwd);
  const io = lines(child);
  const ask = async (): Promise<Turn> => {
    const r = await io.turn({ type: "user", message: { role: "user", content: PROMPT } }, (m) => m.type === "result");
    return { firstOutput: r.firstOutput, done: r.done, ok: pong(r.last.result) };
  };
  const version = execFileSync("claude", ["--version"], { encoding: "utf8" }).trim().split(" ")[0];
  return { name: "claude", what: `Claude Code ${version}, headless stream-json (${model})`, child, warm: async () => void (await ask()), request: ask };
}

function codex(cwd: string): Workload {
  const model = process.env.BENCH_CODEX_MODEL;
  const child = start("codex", ["app-server", ...(model ? ["-c", `model="${model}"`] : [])], cwd);
  const io = lines(child);
  let id = 0;
  let thread = "";
  const rpc = async (method: string, params: object) => {
    const n = ++id;
    return (await io.turn({ id: n, method, params }, (m) => m.id === n)).last;
  };
  const ask = async (): Promise<Turn> => {
    let text = "";
    const r = await io.turn(
      { id: ++id, method: "turn/start", params: { threadId: thread, input: [{ type: "text", text: PROMPT }] } },
      (m) => {
        if (m.method === "item/agentMessage/delta") text += m.params?.delta ?? "";
        if (m.method === "item/completed" && m.params?.item?.type === "agentMessage") text ||= m.params.item.text ?? "";
        return m.method === "turn/completed";
      },
    );
    const turn = r.last.params.turn;
    if (turn.status !== "completed") throw new Error(`codex turn ${turn.status}: ${JSON.stringify(turn.error)}`);
    return { firstOutput: r.firstOutput, done: r.done, ok: pong(text) };
  };
  return {
    name: "codex",
    what: `Codex ${execFileSync("codex", ["--version"], { encoding: "utf8" }).trim().split(" ").pop()}, app-server JSON-RPC over stdio${model ? ` (${model})` : ""}`,
    child,
    warm: async () => {
      await rpc("initialize", { clientInfo: { name: "brumate-bench", version: "0" } });
      io.send({ method: "initialized" });
      thread = (await rpc("thread/start", { cwd })).result.thread.id;
      await ask();
    },
    request: ask,
  };
}

function agy(cwd: string): Workload {
  const child = start("agy", ["acp"], cwd);
  const io = lines(child);
  let id = 0;
  let session = "";
  const rpc = async (method: string, params: object) => {
    const n = ++id;
    const r = (await io.turn({ jsonrpc: "2.0", id: n, method, params }, (m) => m.id === n)).last;
    if (r.error) throw new Error(`${method}: ${JSON.stringify(r.error)}`);
    return r;
  };
  const ask = async (): Promise<Turn> => {
    const n = ++id;
    let text = "";
    const r = await io.turn(
      { jsonrpc: "2.0", id: n, method: "session/prompt", params: { sessionId: session, prompt: [{ type: "text", text: PROMPT }] } },
      (m) => {
        const u = m.params?.update;
        if (u?.sessionUpdate === "agent_message_chunk") text += u.content?.text ?? "";
        return m.id === n;
      },
    );
    return { firstOutput: r.firstOutput, done: r.done, ok: pong(text) };
  };
  return {
    name: "agy",
    what: `Antigravity CLI (agy), ACP over stdio${process.env.BENCH_AGY_MODEL ? ` (${process.env.BENCH_AGY_MODEL})` : ""}`,
    child,
    warm: async () => {
      await rpc("initialize", { protocolVersion: 1, clientCapabilities: {} });
      session = (await rpc("session/new", { cwd, mcpServers: [] })).result.sessionId;
      const model = process.env.BENCH_AGY_MODEL;
      if (model) await rpc("session/set_model", { sessionId: session, modelId: model });
      await ask();
    },
    request: ask,
  };
}

/** A Vite + React app with many modules, generated once in bench/vite-app. */
function vite(): Workload {
  const dir = join(import.meta.dir, "vite-app");
  const N = 2000;
  const gen = join(dir, "src/gen");
  if (!existsSync(join(gen, `c${N - 1}.tsx`))) {
    rmSync(gen, { recursive: true, force: true });
    mkdirSync(gen, { recursive: true });
    for (let i = 0; i < N; i++) {
      const kids = [2 * i + 1, 2 * i + 2].filter((k) => k < N);
      writeFileSync(
        join(gen, `c${i}.tsx`),
        kids.map((k) => `import C${k} from "./c${k}";\n`).join("") +
          `import { useState } from "react";\n` +
          `export default function C${i}() {\n  const [n, setN] = useState(${i});\n` +
          `  return <div className="c${i}" onClick={() => setN(n + 1)}>{n}${kids.map((k) => `<C${k} />`).join("")}</div>;\n}\n`,
      );
    }
  }
  if (!existsSync(join(dir, "node_modules"))) execFileSync("bun", ["install"], { cwd: dir, stdio: "inherit" });
  const port = 5199;
  const base = `http://localhost:${port}`;
  // node, not bun: Vite dev servers usually run on node.
  const child = start("node", ["node_modules/.bin/vite", "--port", String(port), "--strictPort"], dir);
  const get = async (path: string) => {
    const r = await fetch(base + path);
    return { status: r.status, body: await r.text() };
  };
  let expected = "";
  return {
    name: "vite",
    what: `Vite ${JSON.parse(readFileSync(join(dir, "node_modules/vite/package.json"), "utf8")).version} dev server, React app with ${N} modules (node ${execFileSync("node", ["-v"], { encoding: "utf8" }).trim()})`,
    child,
    warm: async () => {
      for (let i = 0; ; i++) {
        try {
          if ((await get("/")).status === 200) break;
        } catch {}
        if (i > 300) throw new Error("vite did not start");
        await sleep(100);
      }
      // Load every module once, as a browser does on the first page load.
      await get("/src/main.tsx");
      for (let i = 0; i < N; i += 50) await Promise.all(Array.from({ length: Math.min(50, N - i) }, (_, k) => get(`/src/gen/c${i + k}.tsx`)));
      expected = (await get("/src/gen/c0.tsx")).body;
    },
    request: async () => {
      const t0 = now();
      const r = await fetch(`${base}/src/gen/c0.tsx`);
      const firstOutput = now() - t0;
      const body = await r.text();
      return { firstOutput, done: now() - t0, ok: r.status === 200 && body === expected };
    },
  };
}

// ---- run ---------------------------------------------------------------------

type Result = {
  name: string;
  what: string;
  running: View;
  freezeSecs: number;
  frozen: View;
  heldSecs: number;
  baseline: Turn;
  wakeSecs: number;
  afterWake: Turn;
  error?: string;
};

async function bench(make: () => Workload, holdSecs: number): Promise<Result> {
  const w = make();
  const pgid = w.child.pid!;
  const r: Partial<Result> = { name: w.name, what: w.what };
  try {
    console.log(`\n[${w.name}] ${w.what}, pgid ${pgid}`);
    await w.warm();
    r.baseline = await w.request();
    console.log(`  warm request: first output ${r.baseline.firstOutput.toFixed(1)} ms, done ${r.baseline.done.toFixed(1)} ms, ok ${r.baseline.ok}`);
    await sleep(5000); // let it settle after the request
    r.running = await view(pgid);
    console.log(`  running: rss ${MB(r.running.resident)} MB, footprint ${MB(r.running.footprint)} MB`);

    const t0 = now();
    console.log("  " + brumate("freeze", String(pgid)).trim());
    r.freezeSecs = (now() - t0) / 1000;
    await sleep(holdSecs * 1000);
    r.heldSecs = holdSecs;
    r.frozen = await view(pgid);
    console.log(`  after ${holdSecs} s frozen: state ${r.frozen.state}, rss ${MB(r.frozen.resident)} MB, footprint ${MB(r.frozen.footprint)} MB, disk ${MB(r.frozen.disk)} MB`);

    // Wake: a real request; brumate sees the waiting input and thaws.
    const t1 = now();
    const [wake, turn] = await Promise.all([waitRunning(pgid, t1), w.request()]);
    r.wakeSecs = wake / 1000;
    r.afterWake = turn;
    console.log(`  request to frozen group: running again after ${wake.toFixed(0)} ms, first output ${turn.firstOutput.toFixed(1)} ms, done ${turn.done.toFixed(1)} ms, ok ${turn.ok}`);
  } catch (e) {
    r.error = String(e);
    console.log(`  error: ${e}`);
  } finally {
    try {
      process.kill(-pgid, "SIGCONT");
      process.kill(-pgid, "SIGTERM");
    } catch {}
  }
  return r as Result;
}

const argv = process.argv.slice(2);
const opt = (name: string) => {
  const i = argv.indexOf(name);
  return i >= 0 ? argv.splice(i, 2)[1] : undefined;
};
const hold = Number(opt("--hold") ?? 60);
const out = opt("--out");
const all: Record<string, () => Workload> = { vite, claude: () => claude(cwd), codex: () => codex(cwd), agy: () => agy(cwd) };
const names = argv.length ? argv : Object.keys(all);
const cwd = mkdtempSync(join(tmpdir(), "brumate-bench-"));

const machine = {
  model: execFileSync("sysctl", ["-n", "hw.model"], { encoding: "utf8" }).trim(),
  cpu: cpus()[0].model,
  memoryGB: Math.round(totalmem() / 2 ** 30),
  macos: execFileSync("sw_vers", ["-productVersion"], { encoding: "utf8" }).trim(),
  swapHelper: existsSync("/var/run/brumate-swapd.sock"),
  date: new Date().toISOString(),
};
console.log(machine);
const results: Result[] = [];
for (const n of names) {
  if (!all[n]) throw new Error(`unknown workload ${n}; use ${Object.keys(all).join(", ")}`);
  results.push(await bench(all[n], hold));
}
rmSync(cwd, { recursive: true, force: true });

console.log("\n| workload | footprint running | footprint frozen | RSS running | RSS frozen | swap file | freeze + swap | wake | request after wake | same request, warm | answer ok |");
console.log("|---|---|---|---|---|---|---|---|---|---|---|");
for (const r of results) {
  if (r.error) {
    console.log(`| ${r.name} | error: ${r.error} |`);
    continue;
  }
  console.log(
    `| ${r.name} | ${MB(r.running.footprint)} MB | ${MB(r.frozen.footprint)} MB | ${MB(r.running.resident)} MB | ${MB(r.frozen.resident)} MB | ${MB(r.frozen.disk)} MB | ${r.freezeSecs.toFixed(2)} s | ${r.wakeSecs.toFixed(2)} s | ${(r.afterWake.done / 1000).toFixed(2)} s | ${(r.baseline.done / 1000).toFixed(2)} s | ${r.afterWake.ok ? "yes" : "NO"} |`,
  );
}
if (out) writeFileSync(out, JSON.stringify({ machine, holdSecs: hold, results }, null, 2) + "\n");
process.exit(0);
