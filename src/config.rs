//! The config file, `$XDG_CONFIG_HOME/brumate/config.toml` (or
//! `~/.config/brumate/config.toml`). Every key is optional. `dev` and `tui` add
//! to the built-in lists; `ignore` takes groups out again.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Deserializer};

const DEV_TOOLS: [&str; 3] = ["vite", "rsbuild", "rspack"];
const TUI_TOOLS: [&str; 4] = ["claude", "codex", "agy", "agy_acp_server.par"];

pub struct Config {
    /// Freeze a process group after it is idle for this long.
    pub idle: Duration,
    /// End a frozen process group after it is idle for this long, to free its swap space.
    pub kill_after: Duration,
    /// Dev servers, as argv words matched by file name (see `argv_matches` in `daemon`).
    pub dev_tools: Vec<String>,
    /// argv basenames of terminal programs. Tracked when they run in a Rex
    /// block, or when another program drives them through stdin (a pipe or a
    /// Unix socket).
    pub tui_tools: Vec<String>,
    /// Groups that match one of these are never tracked, whatever the lists say.
    /// Same form as `dev_tools`.
    pub ignore: Vec<String>,
}

/// What the file can say. A typo in a key is an error.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default, deserialize_with = "duration")]
    idle: Option<Duration>,
    #[serde(default, deserialize_with = "duration")]
    kill_after: Option<Duration>,
    #[serde(default)]
    dev: Vec<String>,
    #[serde(default)]
    tui: Vec<String>,
    #[serde(default)]
    ignore: Vec<String>,
}

fn duration<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Duration>, D::Error> {
    Option::<String>::deserialize(d)?
        .map(|s| humantime::parse_duration(&s).map_err(serde::de::Error::custom))
        .transpose()
}

pub fn default_path() -> Result<PathBuf> {
    let dir = match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?).join(".config"),
    };
    Ok(dir.join("brumate/config.toml"))
}

impl Config {
    /// Read `path`, or the default file when `path` is `None`. A missing default
    /// file means the built-in settings; a missing `path` is an error.
    pub fn load(path: Option<&Path>) -> Result<Self> {
        let (path, required) = match path {
            Some(p) => (p.to_path_buf(), true),
            None => (default_path()?, false),
        };
        match std::fs::read_to_string(&path) {
            Ok(text) => Self::parse(&text).with_context(|| format!("config {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && !required => Self::parse(""),
            Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
        }
    }

    fn parse(text: &str) -> Result<Self> {
        let file: File = toml::from_str(text)?;
        let cfg = Config {
            idle: file.idle.unwrap_or(Duration::from_secs(3600)),
            kill_after: file.kill_after.unwrap_or(Duration::from_secs(12 * 3600)),
            dev_tools: added(&DEV_TOOLS, file.dev),
            tui_tools: added(&TUI_TOOLS, file.tui),
            ignore: file.ignore,
        };
        ensure!(cfg.kill_after > cfg.idle, "kill_after must be longer than idle");
        Ok(cfg)
    }
}

/// The built-in tools, then the new ones that are not in the list yet.
fn added(builtin: &[&str], more: Vec<String>) -> Vec<String> {
    let mut all: Vec<String> = builtin.iter().map(|s| s.to_string()).collect();
    for tool in more {
        if !all.contains(&tool) {
            all.push(tool);
        }
    }
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_file_gives_the_built_in_settings() {
        let c = Config::parse("").unwrap();
        assert_eq!(c.idle, Duration::from_secs(3600));
        assert_eq!(c.kill_after, Duration::from_secs(12 * 3600));
        assert_eq!(c.dev_tools, ["vite", "rsbuild", "rspack"]);
        assert_eq!(c.tui_tools, ["claude", "codex", "agy", "agy_acp_server.par"]);
        assert!(c.ignore.is_empty());
    }

    #[test]
    fn reads_the_ignore_list() {
        let c = Config::parse("ignore = ['codex', 'vite --port 5173']").unwrap();
        assert_eq!(c.ignore, ["codex", "vite --port 5173"]);
    }

    #[test]
    fn lists_add_to_the_built_in_tools_without_repeats() {
        let c = Config::parse("dev = ['node --watch', 'vite']\ntui = ['aider']").unwrap();
        assert_eq!(c.dev_tools, ["vite", "rsbuild", "rspack", "node --watch"]);
        assert_eq!(c.tui_tools, ["claude", "codex", "agy", "agy_acp_server.par", "aider"]);
    }

    #[test]
    fn reads_durations() {
        let c = Config::parse("idle = '30m'\nkill_after = '2d'").unwrap();
        assert_eq!(c.idle, Duration::from_secs(1800));
        assert_eq!(c.kill_after, Duration::from_secs(2 * 86400));
    }

    #[test]
    fn rejects_mistakes() {
        assert!(Config::parse("idle = 'soon'").is_err());
        assert!(Config::parse("idel = '1h'").is_err(), "unknown key");
        assert!(Config::parse("idle = '2h'\nkill_after = '1h'").is_err(), "kill_after must be longer");
    }

    #[test]
    fn a_missing_file_is_an_error_only_when_it_was_named() {
        assert!(Config::load(Some(Path::new("/nonexistent/brumate.toml"))).is_err());
    }
}
