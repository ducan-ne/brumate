//! The daemon loop: discover dev servers and Rex TUIs, freeze idle ones,
//! thaw them on demand, and end them after a long idle time.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};

use crate::group::{self, ProcId};
use crate::ipc::{self, Request, Response, TargetView};
use crate::proc::{self, Usage};
use crate::rex;
use crate::swap::{self, Swapper};
use crate::config::Config;
use crate::swapd;

/// How often frozen groups are checked for waiting requests.
const WAKE_TICK: Duration = Duration::from_millis(250);
/// How often processes are discovered and CPU use is sampled.
const SCAN_EVERY: Duration = Duration::from_secs(10);
/// CPU use above this share of one core counts as activity. An idle Claude Code
/// TUI uses about 1%, an idle Vite less than that.
const ACTIVE_CPU_SHARE: f64 = 0.03;
/// After SIGTERM, a group that is still alive after this time gets SIGKILL.
const KILL_GRACE: Duration = Duration::from_secs(10);
/// Processes with less resident memory than this are not swapped to disk.
const MIN_SWAP: u64 = 32 << 20;

enum Msg {
    Ipc(Request, mpsc::Sender<Response>),
    Rex(Vec<rex::Block>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Frozen {
    at: SystemTime,
    shell: Option<ProcId>,
    /// Processes whose memory is in a swap file. They must not run until it is restored.
    swapped: Vec<Swapped>,
    /// Threads of the anchor that waited in a read on stdin when the group
    /// was frozen (see `swap::Swapper::stdin_reads`).
    #[serde(default)]
    stdin_reads: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Swapped {
    process: ProcId,
    bytes: u64,
    /// Swapped by the root helper, not by the daemon itself.
    helper: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Target {
    pgid: i32,
    /// The process that made us track this group. The target ends when it exits.
    anchor: ProcId,
    command: String,
    /// Discovered automatically, so the daemon freezes it when idle.
    auto: bool,
    last_active: SystemTime,
    frozen: Option<Frozen>,
    #[serde(skip)]
    last_cpu_ns: u64,
    /// When the daemon sent SIGTERM to end this group.
    #[serde(skip)]
    terminated_at: Option<Instant>,
}

impl Target {
    fn new(p: &proc::Proc, argv: &[String], auto: bool) -> Self {
        let mut t = Target {
            pgid: p.pgid,
            anchor: ProcId::of(p),
            command: format_command(argv),
            auto,
            last_active: SystemTime::now(),
            frozen: None,
            last_cpu_ns: 0,
            terminated_at: None,
        };
        t.last_cpu_ns = t.cpu_ns();
        t
    }

    fn usage(&self) -> Usage {
        proc::group_members(self.pgid)
            .iter()
            .filter_map(|p| proc::usage(p.pid))
            .fold(Usage::default(), |a, b| a + b)
    }

    /// CPU time of the group and of everything below it. A command that the
    /// group's program runs in its own process group (the Bash tool of Claude
    /// Code does) is activity of the group, too.
    fn cpu_ns(&self) -> u64 {
        let below = proc::descendants(self.pgid).into_iter().filter_map(|p| proc::usage(p.pid));
        self.usage().cpu_ns + below.map(|u| u.cpu_ns).sum::<u64>()
    }

    fn sockets(&self) -> Vec<proc::TcpSocket> {
        proc::group_members(self.pgid)
            .iter()
            .flat_map(|p| proc::tcp_sockets(p.pid))
            .collect()
    }

    fn ports(&self) -> Vec<u16> {
        let mut ports: Vec<u16> = self
            .sockets()
            .iter()
            .filter(|s| s.listening)
            .map(|s| s.local_port)
            .collect();
        ports.sort_unstable();
        ports.dedup();
        ports
    }

    /// Unread input on the anchor's stdin, if stdin is a pipe or a socket.
    fn stdin_unread(&self) -> Option<u64> {
        self.anchor.current().and_then(|p| proc::stdin_unread(p.pid))
    }

    /// Why a frozen group must wake, if it must.
    fn wake_reason(&self) -> Option<String> {
        self.frozen.as_ref()?;
        if let Some(n) = self.stdin_unread().filter(|&n| n > 0) {
            return Some(format!("{n} unread bytes on stdin"));
        }
        let sockets = self.sockets();
        let listening: HashSet<u16> = sockets.iter().filter(|s| s.listening).map(|s| s.local_port).collect();
        sockets.iter().find_map(|s| match () {
            _ if s.listening && s.pending_accepts > 0 => Some(format!("connection on port {}", s.local_port)),
            // Only inbound connections carry requests: they have the port of a
            // listener. Outgoing ones (an agent's API connection) get pings and
            // other data from the server that are no work for the group.
            _ if s.established && s.unread_bytes > 0 && listening.contains(&s.local_port) => {
                Some(format!("{} unread bytes on port {}", s.unread_bytes, s.local_port))
            }
            _ => None,
        })
    }

    fn idle_for(&self, now: SystemTime) -> Duration {
        now.duration_since(self.last_active).unwrap_or_default()
    }
}

struct Daemon {
    cfg: Config,
    /// Groups of the daemon and its ancestors when it started. The daemon can
    /// lose its parent later, so the list is taken once, at startup.
    protected: HashSet<i32>,
    targets: BTreeMap<i32, Target>,
    /// Process groups in the foreground of a Rex block → is that block focused.
    rex_groups: HashMap<i32, bool>,
    state_path: PathBuf,
    local: swap::Store,
    helper: swapd::Client,
    /// New swaps go through the root helper. Chosen at startup.
    use_helper: bool,
}

pub fn run(cfg: Config) -> Result<()> {
    let protected = group::own_groups();
    std::fs::create_dir_all(ipc::data_dir())?;
    let stop = Arc::new(AtomicBool::new(false));
    for sig in [signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT, signal_hook::consts::SIGHUP] {
        signal_hook::flag::register(sig, stop.clone())?;
    }

    let sock = ipc::socket_path();
    let _ = std::fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock).with_context(|| format!("bind {}", sock.display()))?;
    let (tx, rx) = mpsc::channel::<Msg>();
    let ipc_tx = tx.clone();
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            if let Err(e) = serve_client(conn, &ipc_tx) {
                log!("client error: {e:#}");
            }
        }
    });
    match rex::find_binary() {
        Some(bin) => {
            log!("watching Rex focus through {}", bin.display());
            rex::watch(bin, move |blocks| {
                let _ = tx.send(Msg::Rex(blocks));
            });
        }
        None => log!("Rex not found, terminal programs will not be tracked"),
    }

    let mut d = Daemon::load(cfg, protected)?;
    log!(
        "started, freeze after {} idle, end after {} idle, dev servers: {}, terminal programs: {}, ignored: {}, swap: {}",
        humantime::format_duration(d.cfg.idle),
        humantime::format_duration(d.cfg.kill_after),
        d.cfg.dev_tools.join(", "),
        d.cfg.tui_tools.join(", "),
        if d.cfg.ignore.is_empty() { "none".into() } else { d.cfg.ignore.join(", ") },
        if d.use_helper { "root helper (all processes)" } else { "local (processes that allow it)" }
    );
    let mut last_scan: Option<Instant> = None;
    while !stop.load(Ordering::Relaxed) {
        match rx.recv_timeout(WAKE_TICK) {
            Ok(Msg::Ipc(req, reply)) => {
                let _ = reply.send(d.handle(req));
            }
            Ok(Msg::Rex(blocks)) => d.rex_changed(blocks),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Err(anyhow!("all message senders stopped")),
        }
        d.wake_waiting();
        if last_scan.is_none_or(|t| t.elapsed() >= SCAN_EVERY) {
            d.scan();
            last_scan = Some(Instant::now());
        }
    }

    log!("stopping, thawing all frozen groups");
    d.thaw_all();
    let _ = std::fs::remove_file(&sock);
    Ok(())
}

fn serve_client(conn: UnixStream, tx: &mpsc::Sender<Msg>) -> Result<()> {
    let mut line = String::new();
    BufReader::new(&conn).read_line(&mut line)?;
    let req: Request = serde_json::from_str(&line)?;
    let (reply_tx, reply_rx) = mpsc::channel();
    tx.send(Msg::Ipc(req, reply_tx))?;
    let resp = reply_rx.recv()?;
    let mut conn = conn;
    serde_json::to_writer(&mut conn, &resp)?;
    conn.write_all(b"\n")?;
    Ok(())
}

/// True when one of `tools` matches argv at one of the first `take` positions.
/// A tool is one or more words, for example `vite` or `node --watch`; each word
/// must match the next argv entry by file name. `word:subcommand` also matches,
/// as in `remix vite:dev`.
fn argv_matches(argv: &[String], take: usize, tools: &[String]) -> bool {
    let word_matches = |arg: &String, word: &str| {
        let base = arg.rsplit('/').next().unwrap_or(arg);
        base == word || base.strip_prefix(word).is_some_and(|r| r.starts_with(':'))
    };
    (0..take.min(argv.len())).any(|start| {
        tools.iter().any(|tool| {
            let words: Vec<&str> = tool.split_whitespace().collect();
            !words.is_empty()
                && argv.len() >= start + words.len()
                && words.iter().enumerate().all(|(i, w)| word_matches(&argv[start + i], w))
        })
    })
}

fn is_dev_server(argv: &[String], tools: &[String]) -> bool {
    argv_matches(argv, 3, tools)
}

fn is_tui(argv: &[String], tools: &[String]) -> bool {
    argv_matches(argv, 2, tools)
}

/// Looks as far into argv as `is_dev_server` and `is_tui` together.
fn is_ignored(argv: &[String], ignore: &[String]) -> bool {
    argv_matches(argv, 3, ignore)
}

/// True when the group leader is the executable of a macOS app bundle. An app
/// that starts a tool without a new process group (T3 Code does this for some
/// `claude -p` calls) shares its group with the tool, and freezing that group
/// would freeze the app.
fn is_app_group(pgid: i32) -> bool {
    proc::argv(pgid).and_then(|a| a.into_iter().next()).is_some_and(|exe| is_app_executable(&exe))
}

fn is_app_executable(exe: &str) -> bool {
    exe.contains(".app/Contents/MacOS/")
}

fn format_command(argv: &[String]) -> String {
    let cmd = argv
        .iter()
        .map(|a| if a.starts_with('/') { a.rsplit('/').next().unwrap_or(a) } else { a })
        .collect::<Vec<_>>()
        .join(" ");
    if cmd.chars().count() > 80 { cmd.chars().take(79).chain(['…']).collect() } else { cmd }
}

impl Daemon {
    fn load(cfg: Config, protected: HashSet<i32>) -> Result<Self> {
        let state_path = ipc::data_dir().join("state.json");
        let saved: Vec<Target> = std::fs::read(&state_path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let mut d = Daemon {
            cfg,
            protected,
            targets: BTreeMap::new(),
            rex_groups: HashMap::new(),
            state_path,
            local: swap::Store::new(ipc::data_dir().join("swap"), unsafe { libc::getuid() })?,
            helper: swapd::Client,
            use_helper: swapd::Client::available(),
        };
        for mut t in saved {
            let shell = t.frozen.as_ref().and_then(|f| f.shell);
            if t.anchor.current().is_none() || !group::is_frozen(t.pgid) {
                for s in t.frozen.iter().flat_map(|f| &f.swapped) {
                    d.discard(s);
                }
            }
            if t.anchor.current().is_none() {
                if let Some(sh) = shell.and_then(ProcId::current).filter(|p| p.stopped) {
                    log!("group {} is gone, thawing its shell {}", t.pgid, sh.pid);
                    let _ = unsafe { libc::kill(sh.pid, libc::SIGCONT) };
                }
                continue;
            }
            if !group::is_frozen(t.pgid) {
                t.frozen = None;
                t.last_active = SystemTime::now();
            }
            if t.frozen.is_some() || t.auto {
                log!("adopted group {} ({}), frozen: {}", t.pgid, t.command, t.frozen.is_some());
                t.last_cpu_ns = t.cpu_ns();
                d.targets.insert(t.pgid, t);
            }
        }
        d.save();
        d.remove_stray_swap_files(false);
        if d.use_helper {
            d.remove_stray_swap_files(true);
        }
        Ok(d)
    }

    fn swapper(&mut self, helper: bool) -> &mut dyn Swapper {
        if helper { &mut self.helper } else { &mut self.local }
    }

    /// Files left by a crash before they were recorded in the state.
    fn remove_stray_swap_files(&mut self, helper: bool) {
        let known: HashSet<ProcId> = self
            .targets
            .values()
            .filter_map(|t| t.frozen.as_ref())
            .flat_map(|f| f.swapped.iter().filter(|s| s.helper == helper).map(|s| s.process))
            .collect();
        let files = match self.swapper(helper).files() {
            Ok(f) => f,
            Err(e) => return log!("cannot list swap files: {e:#}"),
        };
        for p in files.into_iter().filter(|p| !known.contains(p)) {
            log!("removing stray swap file of process {}", p.pid);
            let _ = self.swapper(helper).delete(p);
        }
    }

    /// Give up on a swapped process: its memory is gone, so it must never run again.
    fn discard(&mut self, s: &Swapped) {
        if s.process.current().is_some() {
            log!("killing process {}: its memory cannot be restored", s.process.pid);
            unsafe { libc::kill(s.process.pid, libc::SIGKILL) };
        }
        if let Err(e) = self.swapper(s.helper).delete(s.process) {
            log!("cannot delete swap file of process {}: {e:#}", s.process.pid);
        }
    }

    fn save(&self) {
        let frozen: Vec<&Target> = self.targets.values().filter(|t| t.frozen.is_some()).collect();
        let write = serde_json::to_vec_pretty(&frozen)
            .map_err(anyhow::Error::from)
            .and_then(|b| Ok(std::fs::write(&self.state_path, b)?));
        if let Err(e) = write {
            log!("cannot save state: {e:#}");
        }
    }

    fn rex_changed(&mut self, blocks: Vec<rex::Block>) {
        let mut groups = HashMap::new();
        for b in blocks {
            if let Some(p) = proc::info(b.pid) {
                *groups.entry(p.pgid).or_insert(false) |= b.focused;
            }
        }
        self.rex_groups = groups;

        let focused_frozen: Vec<i32> = self
            .targets
            .values()
            .filter(|t| t.frozen.is_some() && self.rex_groups.get(&t.pgid) == Some(&true))
            .map(|t| t.pgid)
            .collect();
        for pgid in focused_frozen {
            log!("group {pgid} was focused in Rex");
            if let Err(e) = self.thaw(pgid) {
                log!("cannot thaw group {pgid}: {e:#}");
            }
        }
    }

    fn discover(&mut self) {
        for p in proc::all() {
            if self.protected.contains(&p.pgid) || self.targets.contains_key(&p.pgid) {
                continue;
            }
            let Some(argv) = proc::argv(p.pid) else { continue };
            if is_ignored(&argv, &self.cfg.ignore) {
                continue;
            }
            let driven = self.rex_groups.contains_key(&p.pgid) || proc::stdin_unread(p.pid).is_some();
            let tui = driven && is_tui(&argv, &self.cfg.tui_tools);
            if (tui || is_dev_server(&argv, &self.cfg.dev_tools)) && !is_app_group(p.pgid) {
                let t = Target::new(&p, &argv, true);
                log!("tracking group {} ({})", t.pgid, t.command);
                self.targets.insert(t.pgid, t);
            }
        }
    }

    fn scan(&mut self) {
        let before = self.targets.len();
        let mut lost: Vec<Swapped> = Vec::new();
        self.targets.retain(|pgid, t| {
            let alive = t.anchor.current().is_some();
            if !alive {
                log!("group {pgid} ({}) exited", t.command);
                if let Some(f) = &t.frozen {
                    lost.extend(f.swapped.iter().cloned());
                    if let Some(sh) = f.shell.and_then(ProcId::current) {
                        let _ = unsafe { libc::kill(sh.pid, libc::SIGCONT) };
                    }
                }
            }
            alive
        });
        let mut changed = self.targets.len() != before;
        self.discover();

        let now = SystemTime::now();
        let active_cpu_ns = (SCAN_EVERY.as_nanos() as f64 * ACTIVE_CPU_SHARE) as u64;
        let mut to_freeze = Vec::new();
        let mut to_end = Vec::new();
        for t in self.targets.values_mut() {
            if let Some(at) = t.terminated_at {
                if at.elapsed() >= KILL_GRACE {
                    log!("group {} ({}) is still alive, sending SIGKILL", t.pgid, t.command);
                    group::kill(t.pgid);
                }
                continue;
            }
            let in_rex = self.rex_groups.get(&t.pgid).copied();
            if t.frozen.is_some() {
                if !group::is_frozen(t.pgid) {
                    log!("group {} ({}) was continued by someone else", t.pgid, t.command);
                    if let Some(f) = t.frozen.take() {
                        lost.extend(f.swapped);
                    }
                    t.last_active = now;
                    changed = true;
                } else if t.idle_for(now) >= self.cfg.kill_after {
                    to_end.push(t.pgid);
                }
                continue;
            }
            let cpu = t.cpu_ns();
            if cpu.saturating_sub(t.last_cpu_ns) > active_cpu_ns || in_rex == Some(true) {
                t.last_active = now;
            }
            t.last_cpu_ns = cpu;
            // Freeze only what can wake again: a Rex block, a stdin pipe or
            // socket, or a listening socket.
            let listening = t.sockets().iter().any(|s| s.listening);
            let driven = t.stdin_unread().is_some();
            if t.auto && t.idle_for(now) >= self.cfg.idle && (in_rex.is_some() || listening || driven) {
                to_freeze.push((t.pgid, in_rex.is_none() && !listening));
            }
        }
        for s in &lost {
            self.discard(s);
        }
        for (pgid, stdin_only) in to_freeze {
            if let Err(e) = self.freeze(pgid, stdin_only) {
                log!("cannot freeze group {pgid}: {e:#}");
            }
            changed = true;
        }
        for pgid in to_end {
            self.end(pgid);
            changed = true;
        }
        if changed {
            self.save();
        }
    }

    fn wake_waiting(&mut self) {
        let mut waiting: Vec<(i32, String)> = self
            .targets
            .values()
            .filter(|t| t.frozen.is_some())
            .filter_map(|t| t.wake_reason().map(|r| (t.pgid, r)))
            .collect();
        let readers: Vec<(i32, ProcId, usize)> = self
            .targets
            .values()
            .filter_map(|t| Some((t.pgid, t.anchor, t.frozen.as_ref()?.stdin_reads)))
            .filter(|&(pgid, _, n)| n > 0 && !waiting.iter().any(|w| w.0 == pgid))
            .collect();
        let helper = self.use_helper;
        for (pgid, anchor, n) in readers {
            if self.swapper(helper).stdin_reads(anchor).is_ok_and(|now| now < n) {
                waiting.push((pgid, "input on stdin".into()));
            }
        }
        for (pgid, reason) in waiting {
            log!("waking group {pgid}: {reason}");
            if let Err(e) = self.thaw(pgid) {
                log!("cannot thaw group {pgid}: {e:#}");
            }
        }
    }

    /// `stdin_only`: stdin is the only way to wake the group, so the freeze
    /// must be able to see input to a blocking reader (`stdin_reads`).
    fn freeze(&mut self, pgid: i32, stdin_only: bool) -> Result<String> {
        anyhow::ensure!(
            !self.protected.contains(&pgid),
            "refusing to freeze process group {pgid}: brumate was started from it"
        );
        anyhow::ensure!(!is_app_group(pgid), "refusing to freeze process group {pgid}: an app leads it");
        let t = self.targets.get(&pgid).context("group is not tracked")?;
        if t.frozen.is_some() {
            return Ok(format!("group {pgid} is already frozen"));
        }
        let (anchor, driven) = (t.anchor, t.stdin_unread().is_some());
        let before = t.usage();
        let shell = group::freeze(pgid)?;
        // SIGSTOP takes effect a little later than kill() returns.
        let deadline = Instant::now() + Duration::from_secs(1);
        while !group::is_frozen(pgid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let helper = self.use_helper;
        let stdin_reads = match driven.then(|| self.swapper(helper).stdin_reads(anchor)) {
            Some(Ok(n)) => n,
            Some(Err(e)) if stdin_only => {
                group::thaw(pgid, shell)?;
                // Try again after the next idle period, not at every scan.
                if let Some(t) = self.targets.get_mut(&pgid) {
                    t.last_active = SystemTime::now();
                }
                anyhow::bail!("stdin is the only way to wake it, and its readers cannot be seen ({e:#}); not frozen");
            }
            _ => 0,
        };
        let t = self.targets.get_mut(&pgid).context("group is not tracked")?;
        t.frozen = Some(Frozen { at: SystemTime::now(), shell, swapped: Vec::new(), stdin_reads });
        let msg = format!(
            "froze group {pgid} ({}), rss {}{}",
            t.command,
            mib(before.resident),
            shell.map(|s| format!(", shell {} stopped first", s.pid)).unwrap_or_default()
        );
        log!("{msg}");
        self.save();
        self.swap_out(pgid);
        Ok(msg)
    }

    /// Move the memory of each large process in a frozen group to a swap file.
    fn swap_out(&mut self, pgid: i32) {
        for p in proc::group_members(pgid) {
            if proc::usage(p.pid).is_none_or(|u| u.resident < MIN_SWAP) {
                continue;
            }
            let id = ProcId::of(&p);
            let helper = self.use_helper;
            let start = Instant::now();
            let bytes = match self.swapper(helper).write(id) {
                Ok(bytes) => bytes,
                Err(e) => {
                    log!("not swapping process {} ({}): {e:#}", p.pid, p.name);
                    continue;
                }
            };
            let Some(f) = self.targets.get_mut(&pgid).and_then(|t| t.frozen.as_mut()) else {
                let _ = self.swapper(helper).delete(id);
                return;
            };
            f.swapped.push(Swapped { process: id, bytes, helper });
            // Record the file before the memory is replaced, so a crash cannot lose it.
            self.save();
            let replaced = match self.swapper(helper).release(id) {
                Ok(r) => r,
                // Nothing was replaced, or only part: the restore at thaw is still correct.
                Err(e) => {
                    log!("cannot release process {}: {e:#}", p.pid);
                    continue;
                }
            };
            log!(
                "swapped process {} ({}): replaced {}, file {}, {:.2}s",
                p.pid,
                p.name,
                mib(replaced),
                mib(bytes),
                start.elapsed().as_secs_f64()
            );
        }
    }

    fn thaw(&mut self, pgid: i32) -> Result<String> {
        let t = self.targets.get_mut(&pgid).context("group is not tracked")?;
        let Some(f) = t.frozen.take() else {
            return Ok(format!("group {pgid} is not frozen"));
        };
        for s in &f.swapped {
            let start = Instant::now();
            match self.swapper(s.helper).restore(s.process) {
                Ok(()) => log!("restored process {} in {:.2}s", s.process.pid, start.elapsed().as_secs_f64()),
                Err(e) => {
                    log!("cannot restore process {}: {e:#}", s.process.pid);
                    self.discard(s);
                }
            }
        }
        group::thaw(pgid, f.shell)?;
        let t = self.targets.get_mut(&pgid).context("group is not tracked")?;
        t.last_active = SystemTime::now();
        t.last_cpu_ns = t.cpu_ns();
        let frozen_for = SystemTime::now().duration_since(f.at).unwrap_or_default();
        let msg = format!(
            "thawed group {pgid} ({}) after {}",
            t.command,
            humantime::format_duration(Duration::from_secs(frozen_for.as_secs()))
        );
        log!("{msg}");
        if !t.auto {
            self.targets.remove(&pgid);
        }
        self.save();
        Ok(msg)
    }

    /// End a frozen group to free its swap space.
    fn end(&mut self, pgid: i32) {
        let Some(t) = self.targets.get_mut(&pgid) else { return };
        let frozen = t.frozen.take();
        let shell = frozen.as_ref().and_then(|f| f.shell);
        log!(
            "ending group {pgid} ({}) after {} idle",
            t.command,
            humantime::format_duration(Duration::from_secs(t.idle_for(SystemTime::now()).as_secs()))
        );
        t.terminated_at = Some(Instant::now());
        // A swapped process must not run without its memory, not even to exit.
        for s in frozen.iter().flat_map(|f| &f.swapped) {
            self.discard(s);
        }
        group::terminate(pgid, shell);
    }

    fn thaw_all(&mut self) {
        let frozen: Vec<i32> = self.targets.values().filter(|t| t.frozen.is_some()).map(|t| t.pgid).collect();
        for pgid in frozen {
            if let Err(e) = self.thaw(pgid) {
                log!("cannot thaw group {pgid}: {e:#}");
            }
        }
    }

    fn handle(&mut self, req: Request) -> Response {
        let result = match req {
            Request::List => return Response::Targets(self.views()),
            Request::Freeze { pid } => self.freeze_pid(pid),
            Request::Thaw { pid } => {
                let pgid = proc::info(pid).map(|p| p.pgid).unwrap_or(pid);
                self.thaw(pgid)
            }
            Request::ThawAll => {
                self.thaw_all();
                Ok("thawed all frozen groups".into())
            }
        };
        match result {
            Ok(msg) => Response::Done(msg),
            Err(e) => Response::Error(format!("{e:#}")),
        }
    }

    fn freeze_pid(&mut self, pid: i32) -> Result<String> {
        let p = proc::info(pid).with_context(|| format!("no process {pid}"))?;
        if let Entry::Vacant(slot) = self.targets.entry(p.pgid) {
            let argv = proc::argv(pid).unwrap_or_else(|| vec![p.name.clone()]);
            slot.insert(Target::new(&p, &argv, false));
        }
        let result = self.freeze(p.pgid, false);
        if result.is_err() && self.targets.get(&p.pgid).is_some_and(|t| !t.auto) {
            self.targets.remove(&p.pgid);
        }
        result
    }

    fn views(&self) -> Vec<TargetView> {
        let now = SystemTime::now();
        self.targets
            .values()
            .map(|t| {
                let u = t.usage();
                let swapped = t.frozen.iter().flat_map(|f| &f.swapped);
                let disk: u64 = swapped.clone().map(|s| s.bytes).sum();
                let state = if t.terminated_at.is_some() {
                    "ending"
                } else if swapped.count() > 0 {
                    "swapped"
                } else if t.frozen.is_some() {
                    "frozen"
                } else {
                    "running"
                };
                TargetView {
                    pgid: t.pgid,
                    command: t.command.clone(),
                    ports: t.ports(),
                    in_rex: self.rex_groups.contains_key(&t.pgid),
                    state: state.into(),
                    idle_secs: t.idle_for(now).as_secs(),
                    resident: u.resident,
                    footprint: u.footprint,
                    disk,
                }
            })
            .collect()
    }
}

pub fn mib(bytes: u64) -> String {
    format!("{} MB", bytes / (1024 * 1024))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(s: &str) -> Vec<String> {
        s.split(' ').map(String::from).collect()
    }

    fn tools(s: &[&str]) -> Vec<String> {
        s.iter().map(|t| t.to_string()).collect()
    }

    fn dev(a: &str) -> bool {
        is_dev_server(&argv(a), &tools(&["vite", "rsbuild", "rspack", "node --watch"]))
    }

    #[test]
    fn counts_cpu_of_commands_in_other_groups() {
        use std::os::unix::process::CommandExt;
        // `sh` leads its group and does nothing. Its child `perl` leads another group and burns CPU.
        let mut sh = std::process::Command::new("/bin/sh")
            .args(["-c", "perl -e 'setpgrp(0, 0); 1 while 1' & wait"])
            .process_group(0)
            .spawn()
            .unwrap();
        let pgid = sh.id() as i32;
        std::thread::sleep(Duration::from_millis(300));
        let t = Target::new(&proc::info(pgid).unwrap(), &["sh".to_string()], true);
        let (group, all) = (t.usage().cpu_ns, t.cpu_ns());
        std::thread::sleep(Duration::from_millis(500));
        let (group_gain, all_gain) = (t.usage().cpu_ns - group, t.cpu_ns() - all);
        for p in proc::descendants(pgid) {
            unsafe { libc::kill(p.pid, libc::SIGKILL) };
        }
        sh.kill().unwrap();
        sh.wait().unwrap();
        assert!(group_gain < 50_000_000, "the group itself is idle, but used {group_gain} ns");
        assert!(all_gain > 200_000_000, "the command below it used only {all_gain} ns");
    }

    #[test]
    fn matches_dev_servers() {
        assert!(dev("node /p/node_modules/.bin/vite"));
        assert!(dev("node /p/node_modules/.bin/remix vite:dev --port 3002"));
        assert!(dev("node /p/node_modules/.bin/rsbuild dev"));
        assert!(dev("bun /p/node_modules/.bin/vite --host"));
        assert!(dev("/x/bin/node --watch --watch-path=src src/bin.ts"));
    }

    #[test]
    fn ignore_matches_like_the_tool_lists() {
        let ignore = tools(&["codex", "vite --port 5173"]);
        assert!(is_ignored(&argv("/x/bin/codex app-server"), &ignore));
        assert!(is_ignored(&argv("node /p/node_modules/.bin/vite --port 5173"), &ignore));
        assert!(!is_ignored(&argv("node /p/node_modules/.bin/vite --port 5199"), &ignore));
        assert!(!is_ignored(&argv("node /p/node_modules/.bin/vite"), &ignore));
        assert!(!is_ignored(&argv("claude"), &ignore));
        assert!(!is_ignored(&argv("codex"), &[]));
    }

    #[test]
    fn ignores_other_tools() {
        assert!(!dev("node /p/node_modules/.bin/vitest"));
        assert!(!dev("node /p/node_modules/.bin/vite-node x.ts"));
        assert!(!dev("bun run dev"));
        assert!(!dev("node server.js --title vite"));
        assert!(!dev("node src/bin.ts --watch"));
        assert!(!dev("node --inspect --watch src/bin.ts"));
    }

    #[test]
    fn matches_tuis() {
        let tools = tools(&["claude"]);
        assert!(is_tui(&argv("claude --dangerously-skip-permissions"), &tools));
        assert!(is_tui(&argv("node /home/x/.bin/claude"), &tools));
        assert!(!is_tui(&argv("bash -c claude"), &tools));
        assert!(!is_tui(&argv("fakeclaude"), &tools));
        assert!(is_app_executable("/Applications/T3 Code (Nightly).app/Contents/MacOS/T3 Code (Nightly)"));
        assert!(!is_app_executable("/Users/x/.local/bin/claude"));
    }

    #[test]
    fn shortens_command() {
        assert_eq!(
            format_command(&argv("/usr/bin/node /p/node_modules/.bin/remix vite:dev")),
            "node remix vite:dev"
        );
    }
}
