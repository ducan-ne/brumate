macro_rules! log {
    ($($arg:tt)*) => {
        eprintln!("{} {}", humantime::format_rfc3339_seconds(std::time::SystemTime::now()), format!($($arg)*))
    };
}

mod daemon;
mod group;
mod ipc;
mod launchd;
mod proc;
mod rex;
mod swap;
mod swapd;

use std::time::Duration;

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::daemon::mib;
use crate::ipc::{Request, Response};

/// Freeze idle dev servers and terminal programs so macOS can compress and swap
/// out their memory. End them after a long idle time to free the swap space.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the daemon in the foreground.
    Daemon {
        #[command(flatten)]
        opts: Options,
    },
    /// List tracked process groups.
    Ls {
        /// Print JSON (sizes in bytes).
        #[arg(long)]
        json: bool,
    },
    /// Freeze the process group of PID now.
    Freeze { pid: i32 },
    /// Thaw the process group of PID, or all frozen groups.
    Thaw {
        #[arg(required_unless_present = "all")]
        pid: Option<i32>,
        #[arg(long, conflicts_with = "pid")]
        all: bool,
    },
    /// Install the LaunchAgent and start the daemon.
    Install {
        #[command(flatten)]
        opts: Options,
    },
    /// Stop the daemon and remove the LaunchAgent.
    Uninstall,
    /// Run the root swap helper in the foreground (as root).
    Swapd,
    /// Install the root swap helper as a LaunchDaemon (run with sudo).
    /// Then restart the daemon with `brumate install`.
    InstallSwapd,
    /// Remove the root swap helper (run with sudo).
    UninstallSwapd,
}

#[derive(clap::Args)]
struct Options {
    /// Freeze a process group after it is idle for this long.
    #[arg(long, default_value = "1h", value_parser = humantime::parse_duration)]
    idle: Duration,
    /// End a frozen process group after it is idle for this long, to free its swap space.
    #[arg(long, default_value = "12h", value_parser = humantime::parse_duration)]
    kill_after: Duration,
    /// Terminal program to freeze when it runs in a Rex block, or when another
    /// program drives it through stdin (a pipe or a Unix socket). Repeat for
    /// more; replaces the default list. `agy_acp_server.par` is the Antigravity
    /// ACP server that T3 Code starts.
    #[arg(long = "tui", default_values = ["claude", "codex", "agy", "agy_acp_server.par"])]
    tui_tools: Vec<String>,
    /// Dev server to freeze, as argv words matched by file name, for example
    /// `vite` or "node --watch". Repeat for more; replaces the default list.
    #[arg(long = "dev", default_values = ["vite", "rsbuild", "rspack"])]
    dev_tools: Vec<String>,
}

impl Options {
    fn check(&self) -> Result<()> {
        anyhow::ensure!(self.kill_after > self.idle, "--kill-after must be longer than --idle");
        Ok(())
    }
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Cmd::Daemon { opts } => {
            opts.check()?;
            daemon::run(daemon::Config {
                idle: opts.idle,
                kill_after: opts.kill_after,
                dev_tools: opts.dev_tools,
                tui_tools: opts.tui_tools,
            })
        }
        Cmd::Ls { json } => list(json),
        Cmd::Freeze { pid } => print_done(ipc::call(&Request::Freeze { pid })?),
        Cmd::Thaw { pid: Some(pid), .. } => print_done(ipc::call(&Request::Thaw { pid })?),
        Cmd::Thaw { pid: None, .. } => print_done(ipc::call(&Request::ThawAll)?),
        Cmd::Install { opts } => {
            opts.check()?;
            launchd::install(opts.idle, opts.kill_after, &opts.dev_tools, &opts.tui_tools)
        }
        Cmd::Uninstall => launchd::uninstall(),
        Cmd::Swapd => swapd::run(),
        Cmd::InstallSwapd => swapd::install(),
        Cmd::UninstallSwapd => swapd::uninstall(),
    }
}

fn print_done(resp: Response) -> Result<()> {
    if let Response::Done(msg) = resp {
        println!("{msg}");
    }
    Ok(())
}

fn list(json: bool) -> Result<()> {
    let Response::Targets(targets) = ipc::call(&Request::List)? else {
        anyhow::bail!("unexpected response");
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&targets)?);
        return Ok(());
    }
    if targets.is_empty() {
        println!("no tracked process groups");
        return Ok(());
    }
    println!("{:>7}  {:<13}  {:>8}  {:>8}  {:>9}  {:>8}  {:<11}  COMMAND", "PGID", "STATE", "IDLE", "RSS", "FOOTPRINT", "DISK", "PORTS");
    for t in targets {
        let ports = t.ports.iter().map(u16::to_string).collect::<Vec<_>>().join(",");
        println!(
            "{:>7}  {:<13}  {:>8}  {:>8}  {:>9}  {:>8}  {:<11}  {}",
            t.pgid,
            if t.in_rex { format!("{} (rex)", t.state) } else { t.state },
            humantime::format_duration(Duration::from_secs(t.idle_secs)).to_string(),
            mib(t.resident),
            mib(t.footprint),
            mib(t.disk),
            ports,
            t.command
        );
    }
    Ok(())
}
