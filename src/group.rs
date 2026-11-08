//! Freeze and thaw a process group.
//!
//! When the group is the foreground job of a terminal, its parent shell must be
//! stopped first and continued last. Otherwise the shell sees the job stop,
//! takes the terminal back, and the job dies with EINTR on its next read.

use std::collections::HashSet;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::proc::{self, Proc};

/// A process identified by pid and start time, so a reused pid never matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProcId {
    pub pid: i32,
    pub start: u64,
}

impl ProcId {
    pub fn of(p: &Proc) -> Self {
        Self { pid: p.pid, start: p.start }
    }

    pub fn current(self) -> Option<Proc> {
        proc::info(self.pid).filter(|p| p.start == self.start)
    }
}

/// The shell that owns `pgid` as its foreground job, if there is one.
pub fn job_control_shell(pgid: i32) -> Option<Proc> {
    let member = proc::group_members(pgid).into_iter().min_by_key(|p| p.pid)?;
    let leader = proc::info(pgid).unwrap_or(member);
    let tty = leader.tty?;
    if leader.tpgid != pgid {
        return None;
    }
    let parent = proc::info(leader.ppid)?;
    (parent.pgid != pgid && parent.tty == Some(tty)).then_some(parent)
}

fn signal(pid: i32, sig: i32) -> Result<()> {
    if unsafe { libc::kill(pid, sig) } != 0 {
        return Err(std::io::Error::last_os_error()).context(format!("kill({pid}, {sig})"));
    }
    Ok(())
}

/// Process groups of this process and all its ancestors. Freezing one of them
/// would freeze brumate itself or the program that started it.
pub fn own_groups() -> HashSet<i32> {
    let mut groups = HashSet::from([unsafe { libc::getpgrp() }]);
    let mut pid = std::process::id() as i32;
    while pid > 1 {
        let Some(p) = proc::info(pid) else { break };
        groups.insert(p.pgid);
        pid = p.ppid;
    }
    groups
}

pub fn freeze(pgid: i32) -> Result<Option<ProcId>> {
    if pgid <= 1 || own_groups().contains(&pgid) {
        bail!("refusing to freeze process group {pgid}: it contains brumate or one of its ancestors");
    }
    let shell = job_control_shell(pgid);
    if let Some(sh) = &shell {
        signal(sh.pid, libc::SIGSTOP)?;
    }
    if let Err(e) = signal(-pgid, libc::SIGSTOP) {
        if let Some(sh) = &shell {
            let _ = signal(sh.pid, libc::SIGCONT);
        }
        return Err(e);
    }
    Ok(shell.as_ref().map(ProcId::of))
}

pub fn thaw(pgid: i32, shell: Option<ProcId>) -> Result<()> {
    let group = signal(-pgid, libc::SIGCONT);
    if let Some(sh) = shell.and_then(ProcId::current) {
        signal(sh.pid, libc::SIGCONT)?;
    }
    group
}

/// Ask a frozen group to exit. A stopped process only handles SIGTERM after
/// SIGCONT, so continue it, and continue its shell so the shell shows a prompt.
pub fn terminate(pgid: i32, shell: Option<ProcId>) {
    let _ = signal(-pgid, libc::SIGTERM);
    let _ = signal(-pgid, libc::SIGCONT);
    if let Some(sh) = shell.and_then(ProcId::current) {
        let _ = signal(sh.pid, libc::SIGCONT);
    }
}

pub fn kill(pgid: i32) {
    let _ = signal(-pgid, libc::SIGKILL);
}

pub fn is_frozen(pgid: i32) -> bool {
    let members = proc::group_members(pgid);
    !members.is_empty() && members.iter().all(|p| p.stopped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;
    use std::process::Command;
    use std::time::Duration;

    #[test]
    fn freezes_and_thaws_a_group() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "sleep 30 & sleep 30"])
            .process_group(0)
            .spawn()
            .unwrap();
        let pgid = child.id() as i32;
        std::thread::sleep(Duration::from_millis(100));
        assert!(proc::group_members(pgid).len() >= 2);
        assert_eq!(freeze(pgid).unwrap(), None);
        std::thread::sleep(Duration::from_millis(50));
        assert!(is_frozen(pgid));
        thaw(pgid, None).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        assert!(!is_frozen(pgid));
        unsafe { libc::kill(-pgid, libc::SIGKILL) };
        child.wait().unwrap();
    }

    #[test]
    fn refuses_own_and_ancestor_groups() {
        assert!(freeze(unsafe { libc::getpgrp() }).is_err());
        let parent = proc::info(unsafe { libc::getppid() }).unwrap();
        assert!(own_groups().contains(&parent.pgid));
        assert!(freeze(parent.pgid).is_err());
    }
}
