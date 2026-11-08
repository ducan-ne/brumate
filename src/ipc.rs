//! CLI ↔ daemon protocol: one JSON request line, one JSON response line,
//! over a Unix socket.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
pub enum Request {
    List,
    Freeze { pid: i32 },
    Thaw { pid: i32 },
    ThawAll,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Response {
    Targets(Vec<TargetView>),
    Done(String),
    Error(String),
}

#[derive(Debug, Serialize, Deserialize)]
pub struct TargetView {
    pub pgid: i32,
    pub command: String,
    pub ports: Vec<u16>,
    /// running, frozen, swapped, or ending
    pub state: String,
    /// The group is the foreground job of a Rex block.
    pub in_rex: bool,
    pub idle_secs: u64,
    pub resident: u64,
    pub footprint: u64,
    /// Size of the swap files of the group.
    pub disk: u64,
}

pub fn data_dir() -> PathBuf {
    let home = std::env::var_os("HOME").expect("HOME is not set");
    PathBuf::from(home).join("Library/Application Support/brumate")
}

pub fn socket_path() -> PathBuf {
    data_dir().join("brumate.sock")
}

pub fn call(req: &Request) -> Result<Response> {
    let path = socket_path();
    let mut stream = UnixStream::connect(&path)
        .with_context(|| format!("cannot connect to the daemon at {} (is it running?)", path.display()))?;
    serde_json::to_writer(&mut stream, req)?;
    stream.write_all(b"\n")?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line)?;
    match serde_json::from_str(&line)? {
        Response::Error(e) => Err(anyhow!(e)),
        r => Ok(r),
    }
}
