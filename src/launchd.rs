//! Install brumate as a per-user LaunchAgent.

use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, bail};

const LABEL: &str = "local.brumate";

fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").expect("HOME is not set"))
}

fn plist_path() -> PathBuf {
    home().join("Library/LaunchAgents").join(format!("{LABEL}.plist"))
}

fn domain() -> String {
    format!("gui/{}", unsafe { libc::getuid() })
}

fn launchctl(args: &[&str]) -> Result<std::process::Output> {
    Ok(Command::new("/bin/launchctl").args(args).output()?)
}

pub fn install(idle: Duration, kill_after: Duration, dev_tools: &[String], tui_tools: &[String]) -> Result<()> {
    let exe = std::env::current_exe()?.canonicalize()?;
    if exe.components().any(|c| c.as_os_str() == "target") {
        eprintln!("warning: {} is a build output. Run `cargo install --path .` first.", exe.display());
    }
    let log = home().join("Library/Logs/brumate.log");
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key><string>{LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>daemon</string>
        <string>--idle</string>
        <string>{idle}</string>
        <string>--kill-after</string>
        <string>{kill_after}</string>
{tools}    </array>
    <key>RunAtLoad</key><true/>
    <key>KeepAlive</key><true/>
    <key>ProcessType</key><string>Background</string>
    <key>StandardErrorPath</key><string>{log}</string>
    <key>StandardOutPath</key><string>{log}</string>
</dict>
</plist>
"#,
        exe = exe.display(),
        idle = humantime::format_duration(idle),
        kill_after = humantime::format_duration(kill_after),
        tools = dev_tools
            .iter()
            .map(|t| ("--dev", t))
            .chain(tui_tools.iter().map(|t| ("--tui", t)))
            .map(|(flag, t)| format!("        <string>{flag}</string>\n        <string>{t}</string>\n"))
            .collect::<String>(),
        log = log.display(),
    );
    let path = plist_path();
    std::fs::create_dir_all(path.parent().unwrap())?;
    std::fs::write(&path, plist).with_context(|| format!("write {}", path.display()))?;

    let target = format!("{}/{LABEL}", domain());
    let _ = launchctl(&["bootout", &target]);
    bootstrap(&domain(), &path)?;
    println!("installed {}\nlogs: {}", path.display(), log.display());
    Ok(())
}

/// Right after a bootout, launchd can refuse the bootstrap for a moment.
pub fn bootstrap(domain: &str, plist: &std::path::Path) -> Result<()> {
    for attempt in 1.. {
        let out = launchctl(&["bootstrap", domain, &plist.to_string_lossy()])?;
        if out.status.success() {
            break;
        }
        if attempt == 5 {
            bail!("launchctl bootstrap failed: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    Ok(())
}

pub fn uninstall() -> Result<()> {
    let target = format!("{}/{LABEL}", domain());
    let out = launchctl(&["bootout", &target])?;
    if !out.status.success() {
        eprintln!("launchctl bootout: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let path = plist_path();
    if path.exists() {
        std::fs::remove_file(&path)?;
    }
    println!("uninstalled {LABEL}");
    Ok(())
}
