//! Read-only process inspection through libproc and sysctl.

use std::collections::HashSet;
use std::ffi::CStr;
use std::sync::OnceLock;

use libproc::bsd_info::BSDInfo;
use libproc::file_info::{ListFDs, PIDFDInfo, PIDFDInfoFlavor, ProcFDType, pidfdinfo};
use libproc::net_info::{ProcFileInfo, SocketFDInfo, SocketInfoKind, VInfoStat};
use libproc::pid_rusage::{RUsageInfoV4, pidrusage};
use libproc::proc_pid::{listpidinfo, pidinfo};
use libproc::processes::{ProcFilter, pids_by_type};

const SSTOP: u32 = 4;
const TSI_S_LISTEN: i32 = 1;
const TSI_S_ESTABLISHED: i32 = 4;
const NO_TTY: u32 = u32::MAX;
const PROC_FLAG_PSUGID: u32 = 0x2000;

#[derive(Debug, Clone)]
pub struct Proc {
    pub pid: i32,
    pub ppid: i32,
    pub pgid: i32,
    /// Start time in microseconds. Together with `pid` it identifies a process
    /// even after the pid is reused.
    pub start: u64,
    pub tty: Option<u32>,
    /// Foreground process group of the controlling terminal.
    pub tpgid: i32,
    pub stopped: bool,
    pub name: String,
    /// Effective user. Only meaningful when `setuid` is false.
    pub uid: u32,
    /// The real, effective and saved users differ, or the process changed its
    /// privileges since exec (for example a setuid program).
    pub setuid: bool,
}

pub fn info(pid: i32) -> Option<Proc> {
    let i = pidinfo::<BSDInfo>(pid, 0).ok()?;
    let name = unsafe { CStr::from_ptr(i.pbi_name.as_ptr()) }.to_string_lossy();
    let name = if name.is_empty() {
        unsafe { CStr::from_ptr(i.pbi_comm.as_ptr()) }.to_string_lossy()
    } else {
        name
    };
    Some(Proc {
        pid,
        ppid: i.pbi_ppid as i32,
        pgid: i.pbi_pgid as i32,
        start: i.pbi_start_tvsec * 1_000_000 + i.pbi_start_tvusec,
        tty: (i.e_tdev != NO_TTY && i.e_tdev != 0).then_some(i.e_tdev),
        tpgid: i.e_tpgid as i32,
        stopped: i.pbi_status == SSTOP,
        name: name.into_owned(),
        uid: i.pbi_uid,
        setuid: i.pbi_ruid != i.pbi_uid || i.pbi_svuid != i.pbi_uid || i.pbi_flags & PROC_FLAG_PSUGID != 0,
    })
}

/// All processes of the current user.
pub fn all() -> Vec<Proc> {
    let uid = unsafe { libc::getuid() };
    pids_by_type(ProcFilter::ByUID { uid })
        .unwrap_or_default()
        .into_iter()
        .filter(|&p| p != 0)
        .filter_map(|p| info(p as i32))
        .collect()
}

pub fn group_members(pgid: i32) -> Vec<Proc> {
    pids_by_type(ProcFilter::ByProgramGroup { pgrpid: pgid as u32 })
        .unwrap_or_default()
        .into_iter()
        .filter(|&p| p != 0)
        .filter_map(|p| info(p as i32))
        .filter(|p| p.pgid == pgid)
        .collect()
}

/// Processes that are not in group `pgid` but have a member of it as an ancestor.
/// Programs like Claude Code run each command in its own process group.
pub fn descendants(pgid: i32) -> Vec<Proc> {
    descendants_in(pgid, all())
}

fn descendants_in(pgid: i32, procs: Vec<Proc>) -> Vec<Proc> {
    let mut known: HashSet<i32> = procs.iter().filter(|p| p.pgid == pgid).map(|p| p.pid).collect();
    let (mut rest, mut found) = (procs.into_iter().filter(|p| p.pgid != pgid).collect::<Vec<_>>(), Vec::new());
    loop {
        let (below, other): (Vec<_>, Vec<_>) = rest.into_iter().partition(|p| known.contains(&p.ppid));
        if below.is_empty() {
            return found;
        }
        known.extend(below.iter().map(|p| p.pid));
        found.extend(below);
        rest = other;
    }
}

/// Command line of a process, from `sysctl(KERN_PROCARGS2)`.
pub fn argv(pid: i32) -> Option<Vec<String>> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut size: libc::size_t = 0;
    let ok = |r: i32| r == 0;
    if !ok(unsafe {
        libc::sysctl(mib.as_mut_ptr(), 3, std::ptr::null_mut(), &mut size, std::ptr::null_mut(), 0)
    }) {
        return None;
    }
    let mut buf = vec![0u8; size];
    if !ok(unsafe {
        libc::sysctl(mib.as_mut_ptr(), 3, buf.as_mut_ptr().cast(), &mut size, std::ptr::null_mut(), 0)
    }) {
        return None;
    }
    buf.truncate(size);
    parse_procargs(&buf)
}

/// Layout: `argc: i32`, exec path, NUL padding, then `argc` NUL-terminated strings.
fn parse_procargs(buf: &[u8]) -> Option<Vec<String>> {
    let argc = i32::from_ne_bytes(buf.get(..4)?.try_into().ok()?) as usize;
    let rest = &buf[4..];
    let path_end = rest.iter().position(|&b| b == 0)?;
    let mut parts = rest[path_end..].split(|&b| b == 0).filter(|s| !s.is_empty());
    let args: Vec<String> = parts
        .by_ref()
        .take(argc)
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    (args.len() == argc).then_some(args)
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Usage {
    pub cpu_ns: u64,
    pub resident: u64,
    pub footprint: u64,
}

impl std::ops::Add for Usage {
    type Output = Usage;
    fn add(self, o: Usage) -> Usage {
        Usage {
            cpu_ns: self.cpu_ns + o.cpu_ns,
            resident: self.resident + o.resident,
            footprint: self.footprint + o.footprint,
        }
    }
}

pub fn usage(pid: i32) -> Option<Usage> {
    let r = pidrusage::<RUsageInfoV4>(pid).ok()?;
    Some(Usage {
        cpu_ns: ticks_to_ns(r.ri_user_time + r.ri_system_time),
        resident: r.ri_resident_size,
        footprint: r.ri_phys_footprint,
    })
}

/// `ri_user_time` and `ri_system_time` are mach absolute time units.
fn ticks_to_ns(ticks: u64) -> u64 {
    static TIMEBASE: OnceLock<(u64, u64)> = OnceLock::new();
    let (numer, denom) = *TIMEBASE.get_or_init(|| {
        let mut tb = mach2::mach_time::mach_timebase_info::default();
        unsafe { mach2::mach_time::mach_timebase_info(&mut tb) };
        (tb.numer as u64, tb.denom.max(1) as u64)
    });
    (ticks as u128 * numer as u128 / denom as u128) as u64
}

#[derive(Debug, Clone, Copy)]
pub struct TcpSocket {
    pub local_port: u16,
    pub listening: bool,
    pub established: bool,
    /// Connections waiting in the accept queue (complete and incomplete).
    pub pending_accepts: u32,
    /// Bytes received but not read by the process.
    pub unread_bytes: u32,
}

/// `struct pipe_fdinfo` from `<sys/proc_info.h>`.
#[repr(C)]
#[derive(Default)]
struct PipeFDInfo {
    pfi: ProcFileInfo,
    /// For a pipe, `vst_size` is the number of unread bytes.
    stat: VInfoStat,
    handle: u64,
    peer_handle: u64,
    status: i32,
    rfu: i32,
}

impl PIDFDInfo for PipeFDInfo {
    fn flavor() -> PIDFDInfoFlavor {
        PIDFDInfoFlavor::PipeInfo
    }
}

/// Unread bytes on standard input when it is a pipe or a Unix socket, or
/// `None` for anything else (a terminal, a file). A program driven by another
/// program gets its requests this way: Claude Code under T3 Code reads a Unix
/// socket, because Node gives child processes socket pairs for stdio.
///
/// Programs that wait in a blocking read (Go, Rust, Python) take new data at
/// once, also while stopped, so the count stays 0 for them; see
/// `swap::Swapper::stdin_reads`. Node waits in kqueue, so its data stays here.
pub fn stdin_unread(pid: i32) -> Option<u64> {
    if let Ok(pipe) = pidfdinfo::<PipeFDInfo>(pid, 0) {
        return Some(pipe.stat.vst_size.max(0) as u64);
    }
    let s = pidfdinfo::<SocketFDInfo>(pid, 0).ok()?;
    matches!(SocketInfoKind::from(s.psi.soi_kind), SocketInfoKind::Un).then_some(s.psi.soi_rcv.sbi_cc as u64)
}

pub fn tcp_sockets(pid: i32) -> Vec<TcpSocket> {
    let Ok(bsd) = pidinfo::<BSDInfo>(pid, 0) else {
        return Vec::new();
    };
    let Ok(fds) = listpidinfo::<ListFDs>(pid, bsd.pbi_nfiles as usize) else {
        return Vec::new();
    };
    fds.iter()
        .filter(|fd| matches!(ProcFDType::from(fd.proc_fdtype), ProcFDType::Socket))
        .filter_map(|fd| pidfdinfo::<SocketFDInfo>(pid, fd.proc_fd).ok())
        .filter(|s| matches!(SocketInfoKind::from(s.psi.soi_kind), SocketInfoKind::Tcp))
        .map(|s| {
            let tcp = unsafe { s.psi.soi_proto.pri_tcp };
            TcpSocket {
                local_port: u16::from_be(tcp.tcpsi_ini.insi_lport as u16),
                listening: tcp.tcpsi_state == TSI_S_LISTEN,
                established: tcp.tcpsi_state == TSI_S_ESTABLISHED,
                pending_accepts: (s.psi.soi_qlen.max(0) + s.psi.soi_incqlen.max(0)) as u32,
                unread_bytes: s.psi.soi_rcv.sbi_cc,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};

    #[test]
    fn parses_procargs() {
        let mut buf = 2i32.to_ne_bytes().to_vec();
        buf.extend_from_slice(b"/usr/bin/node\0\0\0\0node\0/x/.bin/vite\0PATH=/bin\0");
        assert_eq!(parse_procargs(&buf).unwrap(), vec!["node", "/x/.bin/vite"]);
    }

    fn fake(pid: i32, ppid: i32, pgid: i32) -> Proc {
        Proc { pid, ppid, pgid, start: 0, tty: None, tpgid: 0, stopped: false, name: String::new(), uid: 0, setuid: false }
    }

    #[test]
    fn finds_descendants_in_other_groups() {
        let procs = vec![
            fake(10, 1, 10),  // group leader
            fake(11, 10, 10), // member of the group
            fake(20, 10, 20), // child in its own group
            fake(21, 20, 20), // grandchild
            fake(22, 21, 22), // great-grandchild in another group
            fake(30, 11, 30), // child of a member, in its own group
            fake(40, 1, 40),  // unrelated
            fake(41, 40, 40), // unrelated
        ];
        let mut pids: Vec<i32> = descendants_in(10, procs).iter().map(|p| p.pid).collect();
        pids.sort();
        assert_eq!(pids, [20, 21, 22, 30]);
    }

    #[test]
    fn reads_own_process() {
        let me = std::process::id() as i32;
        let p = info(me).unwrap();
        assert_eq!(p.pid, me);
        assert!(!p.stopped);
        assert_eq!(p.uid, unsafe { libc::getuid() });
        assert!(!p.setuid);
        assert!(!argv(me).unwrap().is_empty());
        assert!(usage(me).unwrap().resident > 0);
    }

    fn check_stdin_unread(stdin: std::process::Stdio, mut writer: impl std::io::Write) {
        let mut child = std::process::Command::new("/bin/sleep").arg("30").stdin(stdin).spawn().unwrap();
        let pid = child.id() as i32;
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert_eq!(stdin_unread(pid), Some(0));
        writer.write_all(b"hello").unwrap();
        assert_eq!(stdin_unread(pid), Some(5));
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn sees_unread_bytes_on_stdin_pipe() {
        let (reader, writer) = std::io::pipe().unwrap();
        check_stdin_unread(reader.into(), writer);
    }

    #[test]
    fn sees_unread_bytes_on_stdin_socket() {
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        check_stdin_unread(std::os::fd::OwnedFd::from(theirs).into(), ours);
    }

    #[test]
    fn terminal_or_file_stdin_is_not_driven() {
        let child = std::process::Command::new("/bin/sleep").arg("30").stdin(std::fs::File::open("/dev/null").unwrap()).spawn();
        let mut child = child.unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert_eq!(stdin_unread(child.id() as i32), None);
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn sees_pending_connection_on_listener() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let me = std::process::id() as i32;
        let find = || {
            tcp_sockets(me)
                .into_iter()
                .find(|s| s.listening && s.local_port == port)
                .unwrap()
        };
        assert_eq!(find().pending_accepts, 0);
        let _client = TcpStream::connect(("127.0.0.1", port)).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(find().pending_accepts > 0);
    }
}
