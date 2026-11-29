macro_rules! log {
    ($($arg:tt)*) => {
        eprintln!("{} {}", humantime::format_rfc3339_seconds(std::time::SystemTime::now()), format!($($arg)*))
    };
}

mod config;
mod daemon;
mod group;
mod ipc;
mod launchd;
mod proc;
mod rex;
mod swap;
mod swapd;

use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::config::Config;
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
        /// Config file. Default: ~/.config/brumate/config.toml
        #[arg(long)]
        config: Option<PathBuf>,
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
    /// Install the LaunchAgent and start the daemon. Run it again to apply a changed config file.
    Install,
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

fn main() -> Result<()> {
    match Cli::parse().command {
        Cmd::Daemon { config } => daemon::run(Config::load(config.as_deref())?),
        Cmd::Ls { json } => list(json),
        Cmd::Freeze { pid } => print_done(ipc::call(&Request::Freeze { pid })?),
        Cmd::Thaw { pid: Some(pid), .. } => print_done(ipc::call(&Request::Thaw { pid })?),
        Cmd::Thaw { pid: None, .. } => print_done(ipc::call(&Request::ThawAll)?),
        Cmd::Install => {
            // A wrong config would crash the daemon again and again (KeepAlive).
            Config::load(None)?;
            launchd::install()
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
