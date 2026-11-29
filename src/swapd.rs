//! The root swap helper. It only swaps stopped processes of the user who asks
//! (not root, not setuid programs), and the user can never read the files, so
//! it gives a user no access to memory it could not already change.
//!
//! One JSON request line, one JSON response line, over a Unix socket. The
//! helper chooses the file paths: `/var/db/brumate/<uid>/`, root only, 0700.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::group::ProcId;
use crate::swap::{Store, Swapper};

pub const SOCKET: &str = "/var/run/brumate-swapd.sock";
const DATA: &str = "/var/db/brumate";
/// A swap of 1 GB takes about 1 s. Allow much more before the client gives up.
const TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Serialize, Deserialize)]
enum Request {
    Write(ProcId),
    Release(ProcId),
    Restore(ProcId),
    Delete(ProcId),
    Files,
    StdinReads(ProcId),
}

#[derive(Debug, Serialize, Deserialize)]
enum Response {
    Bytes(u64),
    Done,
    Files(Vec<ProcId>),
    Error(String),
}

pub fn run() -> Result<()> {
    ensure!(unsafe { libc::geteuid() } == 0, "swapd must run as root");
    let _ = std::fs::remove_file(SOCKET);
    let listener = UnixListener::bind(SOCKET).with_context(|| format!("bind {SOCKET}"))?;
    // Any user may connect; each request is checked against the caller's uid.
    std::fs::set_permissions(SOCKET, std::fs::Permissions::from_mode(0o666))?;
    log!("listening on {SOCKET}");
    let mut stores: HashMap<u32, Store> = HashMap::new();
    for conn in listener.incoming() {
        let Ok(conn) = conn else { continue };
        if let Err(e) = serve(conn, &mut stores) {
            log!("client error: {e:#}");
        }
    }
    Ok(())
}

fn serve(conn: UnixStream, stores: &mut HashMap<u32, Store>) -> Result<()> {
    conn.set_read_timeout(Some(Duration::from_secs(5)))?;
    let uid = peer_uid(&conn)?;
    let mut line = String::new();
    BufReader::new(&conn).read_line(&mut line)?;
    let req: Request = serde_json::from_str(&line)?;
    let resp = match handle(uid, req, stores) {
        Ok(r) => r,
        Err(e) => {
            log!("uid {uid}: {e:#}");
            Response::Error(format!("{e:#}"))
        }
    };
    let mut conn = conn;
    serde_json::to_writer(&mut conn, &resp)?;
    conn.write_all(b"\n")?;
    Ok(())
}

fn handle(uid: u32, req: Request, stores: &mut HashMap<u32, Store>) -> Result<Response> {
    ensure!(uid != 0, "root clients are not served");
    let store = match stores.entry(uid) {
        std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
        std::collections::hash_map::Entry::Vacant(e) => e.insert(Store::new(Path::new(DATA).join(uid.to_string()), uid)?),
    };
    Ok(match req {
        Request::Write(p) => {
            let bytes = store.write(p)?;
            log!("uid {uid}: wrote process {} ({} MB)", p.pid, bytes >> 20);
            Response::Bytes(bytes)
        }
        Request::Release(p) => {
            Response::Bytes(store.release(p)?)
        }
        Request::Restore(p) => {
            store.restore(p)?;
            log!("uid {uid}: restored process {}", p.pid);
            Response::Done
        }
        // Deleting only removes the caller's own file, so the process need not exist.
        Request::Delete(p) => {
            store.delete(p)?;
            Response::Done
        }
        Request::Files => Response::Files(store.files()?),
        Request::StdinReads(p) => Response::Bytes(store.stdin_reads(p)? as u64),
    })
}

fn peer_uid(conn: &UnixStream) -> Result<u32> {
    let (mut uid, mut gid) = (0, 0);
    if unsafe { libc::getpeereid(conn.as_raw_fd(), &mut uid, &mut gid) } != 0 {
        return Err(std::io::Error::last_os_error()).context("getpeereid");
    }
    Ok(uid)
}

/// The client side, used by the user daemon.
pub struct Client;

impl Client {
    /// True when the helper answers.
    pub fn available() -> bool {
        Client.files().is_ok()
    }

    fn call(&self, req: Request) -> Result<Response> {
        let mut stream = UnixStream::connect(SOCKET).with_context(|| format!("connect {SOCKET} (is swapd installed?)"))?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        serde_json::to_writer(&mut stream, &req)?;
        stream.write_all(b"\n")?;
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line)?;
        match serde_json::from_str(&line)? {
            Response::Error(e) => Err(anyhow!(e)),
            r => Ok(r),
        }
    }

    fn bytes(&self, req: Request) -> Result<u64> {
        match self.call(req)? {
            Response::Bytes(b) => Ok(b),
            r => bail!("unexpected response {r:?}"),
        }
    }
}

impl Swapper for Client {
    fn write(&mut self, p: ProcId) -> Result<u64> {
        self.bytes(Request::Write(p))
    }
    fn release(&mut self, p: ProcId) -> Result<u64> {
        self.bytes(Request::Release(p))
    }
    fn restore(&mut self, p: ProcId) -> Result<()> {
        self.call(Request::Restore(p)).map(drop)
    }
    fn delete(&mut self, p: ProcId) -> Result<()> {
        self.call(Request::Delete(p)).map(drop)
    }
    fn files(&mut self) -> Result<Vec<ProcId>> {
        match self.call(Request::Files)? {
            Response::Files(f) => Ok(f),
            r => bail!("unexpected response {r:?}"),
        }
    }
    fn stdin_reads(&mut self, p: ProcId) -> Result<usize> {
        Ok(self.bytes(Request::StdinReads(p))? as usize)
    }
}

const LABEL: &str = "local.brumate.swapd";
/// A root daemon must not run a binary that a user can replace, so install
/// copies it here, owned by root.
const BINARY: &str = "/Library/PrivilegedHelperTools/local.brumate.swapd";
const LOG: &str = "/var/log/brumate-swapd.log";

fn plist_path() -> PathBuf {
    PathBuf::from(format!("/Library/LaunchDaemons/{LABEL}.plist"))
}

fn launchctl(args: &[&str]) -> Result<std::process::Output> {
    Ok(std::process::Command::new("/bin/launchctl").args(args).output()?)
}

pub fn install() -> Result<()> {
    ensure!(unsafe { libc::geteuid() } == 0, "run this with sudo");
    let _ = launchctl(&["bootout", &format!("system/{LABEL}")]);
    let exe = std::env::current_exe()?;
    // Copy to a temp name and rename, so a running helper is never overwritten in place.
    let tmp = format!("{BINARY}.new");
    std::fs::create_dir_all(Path::new(BINARY).parent().unwrap())?;
    std::fs::copy(&exe, &tmp)?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
    std::os::unix::fs::chown(&tmp, Some(0), Some(0))?;
    std::fs::rename(&tmp, BINARY)?;
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key><string>{LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{BINARY}</string>
        <string>swapd</string>
    </array>
    <key>RunAtLoad</key><true/>
    <key>KeepAlive</key><true/>
    <key>StandardErrorPath</key><string>{LOG}</string>
    <key>StandardOutPath</key><string>{LOG}</string>
</dict>
</plist>
"#
    );
    std::fs::write(plist_path(), plist)?;
    crate::launchd::bootstrap("system", &plist_path())?;
    println!("installed {LABEL}: {BINARY}\nlogs: {LOG}");
    Ok(())
}

pub fn uninstall() -> Result<()> {
    ensure!(unsafe { libc::geteuid() } == 0, "run this with sudo");
    let swapped = std::fs::read_dir(DATA).into_iter().flatten().flatten().any(|d| {
        std::fs::read_dir(d.path()).into_iter().flatten().next().is_some()
    });
    ensure!(!swapped, "processes are swapped through swapd; run `brumate thaw --all` first");
    let _ = launchctl(&["bootout", &format!("system/{LABEL}")]);
    for path in [plist_path(), PathBuf::from(BINARY), PathBuf::from(SOCKET)] {
        let _ = std::fs::remove_file(path);
    }
    println!("uninstalled {LABEL}");
    Ok(())
}
