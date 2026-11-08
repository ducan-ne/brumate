//! Focus and foreground processes of Rex terminal blocks.
//!
//! A long-lived `rex do` Lua script holds one connection to the Rex server and
//! prints a snapshot each time focus or a foreground process changes.

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use serde::Deserialize;

const SCRIPT: &str = include_str!("rex_watch.lua");
const RESTART_DELAY: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, Deserialize)]
pub struct Block {
    pub pid: i32,
    pub focused: bool,
}

#[derive(Deserialize)]
struct Snapshot {
    #[serde(default)]
    blocks: Vec<Block>,
}

pub fn find_binary() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    let app = home.join(
        "Library/Application Support/com.superlogical.rex/RexServer/Versions/Current/Rex Server.app/Contents/MacOS/rex",
    );
    if app.is_file() {
        return Some(app);
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join("rex"))
        .find(|p| p.is_file())
}

/// Runs forever on its own thread. Calls `on_snapshot` with every block list.
/// While Rex is not running, it calls `on_snapshot` with an empty list.
pub fn watch(bin: PathBuf, on_snapshot: impl Fn(Vec<Block>) + Send + 'static) {
    std::thread::spawn(move || {
        loop {
            let child = Command::new(&bin)
                .args(["--autostart=false", "do", "-e", SCRIPT, "--all"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn();
            match child {
                Ok(mut child) => {
                    let stdout = child.stdout.take().expect("stdout is piped");
                    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                        if let Ok(s) = serde_json::from_str::<Snapshot>(&line) {
                            on_snapshot(s.blocks);
                        }
                    }
                    let _ = child.wait();
                }
                Err(e) => eprintln!("cannot start {}: {e}", bin.display()),
            }
            on_snapshot(Vec::new());
            std::thread::sleep(RESTART_DELAY);
        }
    });
}
