//! Move the private memory of a stopped process to a zstd file and back.
//!
//! macOS has no API to page out a chosen process, so brumate does it itself
//! through the task port. This works only for programs that allow it
//! (`get-task-allow`, for example node from mise). bun and claude refuse.
//!
//! Root gets the task port of every process when the SIP debugging
//! restrictions are off; then the root helper (`swapd`) does the work.
//!
//! Order of operations, so a crash at any point loses nothing:
//! 1. `write`: copy the memory to `<file>.tmp`, fsync, rename to `<file>`.
//! 2. The caller records the swap in its state.
//! 3. `release`: replace each region with fresh zero-fill memory.
//! 4. `restore`: write the file back into the process, then delete it.

use std::collections::HashMap;
use std::io::{BufWriter, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result, bail, ensure};
use mach2::kern_return::KERN_SUCCESS;
use mach2::mach_port::mach_port_deallocate;
use mach2::port::mach_port_name_t;
use mach2::traps::{mach_task_self, task_for_pid};
use mach2::vm::{
    mach_vm_allocate, mach_vm_deallocate, mach_vm_map, mach_vm_read_overwrite, mach_vm_region_recurse, mach_vm_write,
};
use mach2::vm_prot::{VM_PROT_EXECUTE, VM_PROT_READ, VM_PROT_WRITE};
use mach2::vm_region::{SM_COW, SM_PRIVATE, SM_TRUESHARED, vm_region_submap_info_64};
use mach2::vm_statistics::{VM_FLAGS_ANYWHERE, VM_FLAGS_FIXED, VM_FLAGS_OVERWRITE, VM_MEMORY_STACK};

use crate::group::ProcId;

const CHUNK: usize = 8 << 20;

/// A task port, released on drop.
struct Task(mach_port_name_t);

impl Task {
    /// The task port of a stopped process of `owner`. Fails for programs that
    /// do not allow it.
    ///
    /// The owner is checked after the port is taken: when a process execs a
    /// setuid program, the kernel makes its old task ports invalid, so a
    /// process cannot change owner between this check and the use of the port.
    fn of(p: ProcId, owner: u32) -> Result<Self> {
        let mut t = 0;
        let kr = unsafe { task_for_pid(mach_task_self(), p.pid, &mut t) };
        ensure!(kr == KERN_SUCCESS, "no task port for {} ({kr})", p.pid);
        let task = Task(t);
        let info = p.current().context("process is gone")?;
        ensure!(info.uid == owner && !info.setuid, "process {} does not belong to uid {owner}", p.pid);
        ensure!(info.stopped, "process {} is not stopped", p.pid);
        Ok(task)
    }
}

impl Drop for Task {
    fn drop(&mut self) {
        unsafe { mach_port_deallocate(mach_task_self(), self.0) };
    }
}

#[derive(Debug, Clone, Copy)]
struct Region {
    addr: u64,
    size: u64,
    prot: i32,
    max_prot: i32,
    inherit: u32,
    tag: u32,
}

/// Read-write, not executable, not wired, anonymous memory that only this
/// process uses. Shared memory is left alone: replacing it would cut it off
/// from the other process.
fn regions(t: &Task) -> Vec<Region> {
    let mut out = Vec::new();
    let (mut addr, mut depth) = (0u64, 0u32);
    loop {
        let mut size = 0u64;
        let mut info = vm_region_submap_info_64::default();
        let mut count = vm_region_submap_info_64::count();
        let kr = unsafe {
            mach_vm_region_recurse(t.0, &mut addr, &mut size, &mut depth, (&mut info as *mut vm_region_submap_info_64).cast(), &mut count)
        };
        if kr != KERN_SUCCESS {
            break;
        }
        if info.is_submap != 0 {
            depth += 1;
            continue;
        }
        let prot = info.protection;
        let wanted = prot & VM_PROT_READ != 0
            && prot & VM_PROT_WRITE != 0
            && prot & VM_PROT_EXECUTE == 0
            && (info.share_mode == SM_PRIVATE
                || ((info.share_mode == SM_COW || info.share_mode == SM_TRUESHARED) && info.ref_count == 1))
            && info.external_pager == 0
            && info.user_wired_count == 0
            // Thread stacks: the kernel writes to the stacks of GCD worker
            // threads even while the process is stopped, and a restore would
            // undo those writes. Stacks are small, so they stay in RAM.
            && info.user_tag != VM_MEMORY_STACK
            && info.pages_resident + info.pages_swapped_out > 0;
        if wanted {
            out.push(Region { addr, size, prot, max_prot: info.max_protection, inherit: info.inheritance, tag: info.user_tag });
        }
        addr += size;
    }
    out
}

/// Swap operations, done in this process or by the root helper.
pub trait Swapper {
    /// Copy the memory of a stopped process to a file. The process does not
    /// change. Returns the file size.
    fn write(&mut self, p: ProcId) -> Result<u64>;
    /// Free the memory saved by `write`. Returns the bytes replaced.
    fn release(&mut self, p: ProcId) -> Result<u64>;
    /// Write the file back into the stopped process, then delete the file.
    /// If this fails, the process memory is broken: the caller must kill it.
    fn restore(&mut self, p: ProcId) -> Result<()>;
    /// Delete the file of a process that will never run again.
    fn delete(&mut self, p: ProcId) -> Result<()>;
    /// Processes that have a swap file.
    fn files(&mut self) -> Result<Vec<ProcId>>;
    /// Threads of a stopped process that wait in a read on stdin. See `stdin_reads`.
    fn stdin_reads(&mut self, p: ProcId) -> Result<usize>;
}

/// Swap files in one directory, and the processes that are written but not
/// released yet.
pub struct Store {
    dir: PathBuf,
    /// Only processes of this user are swapped.
    owner: u32,
    written: HashMap<ProcId, (Task, Vec<Region>)>,
}

impl Store {
    /// The directory is created private (0700).
    pub fn new(dir: PathBuf, owner: u32) -> Result<Self> {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
        Ok(Store { dir, owner, written: HashMap::new() })
    }

    fn path(&self, p: ProcId) -> PathBuf {
        self.dir.join(format!("{}-{}.zst", p.pid, p.start))
    }
}

impl Swapper for Store {
    fn write(&mut self, p: ProcId) -> Result<u64> {
        let task = Task::of(p, self.owner)?;
        let regions = regions(&task);
        let path = self.path(p);
        let tmp = path.with_extension("tmp");
        let result = write_file(&task, &regions, &tmp).and_then(|()| Ok(std::fs::rename(&tmp, &path)?));
        if let Err(e) = result {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        self.written.insert(p, (task, regions));
        Ok(std::fs::metadata(&path)?.len())
    }

    fn release(&mut self, p: ProcId) -> Result<u64> {
        let (task, regions) = self.written.remove(&p).context("process was not written")?;
        ensure!(p.current().is_some_and(|i| i.stopped), "process {} is not stopped", p.pid);
        Ok(release(&task, &regions))
    }

    fn restore(&mut self, p: ProcId) -> Result<()> {
        self.written.remove(&p);
        let path = self.path(p);
        restore(&Task::of(p, self.owner)?, &path)?;
        std::fs::remove_file(&path)?;
        Ok(())
    }

    fn delete(&mut self, p: ProcId) -> Result<()> {
        self.written.remove(&p);
        match std::fs::remove_file(self.path(p)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    fn files(&mut self) -> Result<Vec<ProcId>> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(&self.dir)? {
            let path = entry?.path();
            let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
            match stem.split_once('-').and_then(|(a, b)| Some(ProcId { pid: a.parse().ok()?, start: b.parse().ok()? })) {
                Some(p) if path.extension().is_some_and(|e| e == "zst") => out.push(p),
                // A file left by a crash during `write`.
                _ => std::fs::remove_file(&path)?,
            }
        }
        Ok(out)
    }

    fn stdin_reads(&mut self, p: ProcId) -> Result<usize> {
        stdin_reads(&Task::of(p, self.owner)?)
    }
}

/// `svc #0x80`, the system call instruction of arm64 macOS.
const SVC: u32 = 0xd400_1001;
/// read, recvmsg, recvfrom, readv, and their `_nocancel` forms (`<sys/syscall.h>`).
const READ_SYSCALLS: [u64; 8] = [3, 27, 29, 120, 396, 401, 403, 411];

/// The number of threads of a stopped process that wait in a read on fd 0.
///
/// Programs that wait in a blocking read (Go, Rust, Python) take new stdin
/// data at once, also while stopped: the kernel copies it to the sleeping
/// thread and holds the thread before it returns to user mode. So the data
/// is never seen as unread. The registers show it: a thread in a read system
/// call has the syscall number in x16, the fd in x0, and pc right after the
/// `svc`. When the read completes, the kernel writes the byte count into x0.
/// So when this count goes down while the process is stopped, input came.
/// (End of file also writes 0, so it is not seen; the process then waits for
/// the long idle limit.)
#[cfg(target_arch = "aarch64")]
fn stdin_reads(t: &Task) -> Result<usize> {
    use mach2::structs::arm_thread_state64_t;
    use mach2::task::task_threads;
    use mach2::thread_act::thread_get_state;
    use mach2::thread_status::ARM_THREAD_STATE64;

    let mut list = std::ptr::null_mut();
    let mut n = 0;
    let kr = unsafe { task_threads(t.0, &mut list, &mut n) };
    ensure!(kr == KERN_SUCCESS, "task_threads failed ({kr})");
    let threads = unsafe { std::slice::from_raw_parts(list, n as usize) };
    let mut count = 0;
    for &th in threads {
        let mut st = arm_thread_state64_t::new();
        let mut cnt = arm_thread_state64_t::count();
        let kr = unsafe { thread_get_state(th, ARM_THREAD_STATE64, (&raw mut st).cast(), &mut cnt) };
        if kr == KERN_SUCCESS && READ_SYSCALLS.contains(&st.__x[16]) && st.__x[0] == 0 {
            // Remove pointer authentication bits.
            let pc = st.__pc & ((1 << 47) - 1);
            let mut insn = 0u32;
            let mut got = 0;
            let kr = unsafe { mach_vm_read_overwrite(t.0, pc - 4, 4, (&raw mut insn) as u64, &mut got) };
            if kr == KERN_SUCCESS && got == 4 && insn == SVC {
                count += 1;
            }
        }
        unsafe { mach_port_deallocate(mach_task_self(), th) };
    }
    let bytes = n as u64 * std::mem::size_of::<mach2::mach_types::thread_act_t>() as u64;
    unsafe { mach_vm_deallocate(mach_task_self(), list as u64, bytes) };
    Ok(count)
}

/// The file is a list of frames: `raw_len u32 LE`, `compressed_len u32 LE`,
/// then a zstd frame. A frame holds the records of one chunk of address space
/// (at most `CHUNK` bytes): (address u64 LE, length u64 LE, bytes) for each run
/// of pages that are not all zero. Frames are independent, so many threads
/// write and read them at once.
fn write_file(t: &Task, regions: &[Region], path: &Path) -> Result<()> {
    let chunks: Vec<(u64, usize)> = regions
        .iter()
        .flat_map(|r| (0..r.size).step_by(CHUNK).map(move |off| (r.addr + off, (r.size - off).min(CHUNK as u64) as usize)))
        .collect();
    let frames = parallel_map(&chunks, |&(addr, len)| encode_chunk(t, addr, len))?;
    let file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
    let mut out = BufWriter::new(file);
    for frame in frames {
        out.write_all(&frame)?;
    }
    out.into_inner()?.sync_all()?;
    Ok(())
}

/// The frame of one chunk, or nothing when the chunk is all zero.
fn encode_chunk(t: &Task, addr: u64, len: usize) -> Result<Vec<u8>> {
    let ps = page_size();
    let mut buf = vec![0u8; len];
    let mut got = 0u64;
    let kr = unsafe { mach_vm_read_overwrite(t.0, addr, len as u64, buf.as_mut_ptr() as u64, &mut got) };
    ensure!(kr == KERN_SUCCESS && got as usize == len, "read {addr:#x}+{len} failed ({kr})");
    let zero = |b: &[u8]| b.iter().all(|&x| x == 0);
    let mut raw = Vec::new();
    let mut p = 0;
    while p < len {
        if zero(&buf[p..p + ps]) {
            p += ps;
            continue;
        }
        let start = p;
        while p < len && !zero(&buf[p..p + ps]) {
            p += ps;
        }
        raw.extend_from_slice(&(addr + start as u64).to_le_bytes());
        raw.extend_from_slice(&((p - start) as u64).to_le_bytes());
        raw.extend_from_slice(&buf[start..p]);
    }
    if raw.is_empty() {
        return Ok(raw);
    }
    let packed = zstd::bulk::compress(&raw, 3)?;
    let mut frame = Vec::with_capacity(8 + packed.len());
    frame.extend_from_slice(&u32::try_from(raw.len())?.to_le_bytes());
    frame.extend_from_slice(&u32::try_from(packed.len())?.to_le_bytes());
    frame.extend_from_slice(&packed);
    Ok(frame)
}

/// `f` on every item, on all cores. The results keep the order of the items.
fn parallel_map<T: Sync, U: Send>(items: &[T], f: impl Fn(&T) -> Result<U> + Sync) -> Result<Vec<U>> {
    let next = AtomicUsize::new(0);
    let workers = std::thread::available_parallelism().map_or(1, |n| n.get()).min(items.len());
    let parts: Vec<Result<Vec<(usize, U)>>> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                s.spawn(|| {
                    let mut done = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(item) = items.get(i) else { return Ok(done) };
                        done.push((i, f(item)?));
                    }
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().expect("worker panicked")).collect()
    });
    let mut all = Vec::with_capacity(items.len());
    for part in parts {
        all.extend(part?);
    }
    all.sort_unstable_by_key(|&(i, _)| i);
    Ok(all.into_iter().map(|(_, u)| u).collect())
}

/// Replace each region with fresh zero-fill memory at the same address,
/// which frees its pages at once. A region that cannot be replaced stays as it
/// is; its saved copy equals its content, so a restore is harmless.
fn release(task: &Task, regions: &[Region]) -> u64 {
    let mut replaced = 0;
    for r in regions {
        let mut addr = r.addr;
        let flags = VM_FLAGS_FIXED | VM_FLAGS_OVERWRITE | ((r.tag as i32) << 24);
        let kr = unsafe { mach_vm_map(task.0, &mut addr, r.size, 0, flags, 0, 0, 0, r.prot, r.max_prot, r.inherit) };
        if kr == KERN_SUCCESS && addr == r.addr {
            replaced += r.size;
        }
    }
    replaced
}

fn restore(task: &Task, path: &Path) -> Result<()> {
    let data = std::fs::read(path).context("swap file is missing")?;
    let mut frames = Vec::new();
    let mut rest = &data[..];
    while !rest.is_empty() {
        ensure!(rest.len() >= 8, "swap file is truncated");
        let raw_len = u32::from_le_bytes(rest[..4].try_into()?) as usize;
        let packed_len = u32::from_le_bytes(rest[4..8].try_into()?) as usize;
        ensure!(rest.len() >= 8 + packed_len, "swap file is truncated");
        frames.push((raw_len, &rest[8..8 + packed_len]));
        rest = &rest[8 + packed_len..];
    }
    parallel_map(&frames, |&(raw_len, packed)| restore_frame(task, raw_len, packed))?;
    Ok(())
}

fn restore_frame(task: &Task, raw_len: usize, packed: &[u8]) -> Result<()> {
    let raw = zstd::bulk::decompress(packed, raw_len)?;
    let mut rest = &raw[..];
    while !rest.is_empty() {
        ensure!(rest.len() >= 16, "swap file is corrupt");
        let addr = u64::from_le_bytes(rest[..8].try_into()?);
        let len = u64::from_le_bytes(rest[8..16].try_into()?) as usize;
        ensure!(rest.len() >= 16 + len, "swap file is corrupt");
        // The kernel shares the source pages with the target copy-on-write.
        // The buffer is freed right after, so the target owns its pages alone
        // and the next swap-out takes them again.
        let buf = Buffer::new(len)?;
        buf.bytes().copy_from_slice(&rest[16..16 + len]);
        keep_new_bytes(task, addr, buf.bytes())?;
        let kr = unsafe { mach_vm_write(task.0, addr, buf.addr as usize, len as u32) };
        if kr != KERN_SUCCESS {
            bail!("write {addr:#x}+{len} failed ({kr})");
        }
        rest = &rest[16 + len..];
    }
    Ok(())
}

unsafe extern "C" {
    /// One `int` per page of the range, set to a `VM_PAGE_QUERY_PAGE_*` mask. `mach2` does not have it.
    fn mach_vm_page_range_query(target: mach_port_name_t, address: u64, size: u64, dispositions: u64, count: *mut u64) -> i32;
}

/// While the process is stopped, the kernel can still finish a blocking
/// `read()` or `kevent()` and copy the result into its memory. After `release`
/// that memory is fresh zero-fill, so a page that has a resident or paged-out
/// copy now was written after the file was made. Its non-zero bytes are newer
/// than the file: they replace the saved bytes in `saved`, which then is
/// written back. Pages that were never touched are not read.
fn keep_new_bytes(task: &Task, addr: u64, saved: &mut [u8]) -> Result<()> {
    let ps = page_size();
    let mut pages = vec![0i32; saved.len().div_ceil(ps)];
    let mut count = pages.len() as u64;
    let kr = unsafe { mach_vm_page_range_query(task.0, addr, saved.len() as u64, pages.as_mut_ptr() as u64, &mut count) };
    ensure!(kr == KERN_SUCCESS, "page query {addr:#x}+{} failed ({kr})", saved.len());
    let mut i = 0;
    while i < pages.len() {
        if pages[i] == 0 {
            i += 1;
            continue;
        }
        let start = i;
        while i < pages.len() && pages[i] != 0 {
            i += 1;
        }
        let (from, to) = (start * ps, (i * ps).min(saved.len()));
        let now = Buffer::new(to - from)?;
        let mut got = 0u64;
        let kr = unsafe { mach_vm_read_overwrite(task.0, addr + from as u64, (to - from) as u64, now.addr, &mut got) };
        ensure!(kr == KERN_SUCCESS && got as usize == to - from, "read {:#x}+{} failed ({kr})", addr + from as u64, to - from);
        for (s, &n) in saved[from..to].iter_mut().zip(now.bytes().iter()) {
            if n != 0 {
                *s = n;
            }
        }
    }
    Ok(())
}

/// Page-aligned memory of this process, freed on drop.
struct Buffer {
    addr: u64,
    len: usize,
}

impl Buffer {
    fn new(len: usize) -> Result<Self> {
        let mut addr = 0u64;
        let kr = unsafe { mach_vm_allocate(mach_task_self(), &mut addr, len as u64, VM_FLAGS_ANYWHERE) };
        ensure!(kr == KERN_SUCCESS, "cannot allocate {len} bytes ({kr})");
        Ok(Buffer { addr, len })
    }

    #[allow(clippy::mut_from_ref)]
    fn bytes(&self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.addr as *mut u8, self.len) }
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        unsafe { mach_vm_deallocate(mach_task_self(), self.addr, self.len as u64) };
    }
}

fn page_size() -> usize {
    unsafe { libc::sysconf(libc::_SC_PAGESIZE) as usize }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proc;
    use std::time::Duration;

    /// A normal user cannot get the task port of /bin/sleep, so this only checks that a refused task port fails cleanly and changes nothing.
    #[test]
    fn refuses_process_without_task_port() {
        let mut child = std::process::Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let pid = child.id() as i32;
        unsafe { libc::kill(pid, libc::SIGSTOP) };
        std::thread::sleep(Duration::from_millis(50));
        let p = ProcId::of(&proc::info(pid).unwrap());
        let dir = std::env::temp_dir().join(format!("brumate-test-{pid}"));
        let mut store = Store::new(dir.clone(), unsafe { libc::getuid() }).unwrap();
        assert!(store.write(p).is_err());
        assert!(store.files().unwrap().is_empty());
        std::fs::remove_dir(&dir).unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
    }

    /// node gives its task port to the same user, so no root is needed.
    #[test]
    fn sees_blocking_stdin_read_complete_while_stopped() {
        use std::io::Write;
        let (mut ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let Ok(mut child) = std::process::Command::new("node")
            .args(["-e", "require('fs').readSync(0, Buffer.alloc(16)); setTimeout(() => {}, 30000)"])
            .stdin(std::os::fd::OwnedFd::from(theirs))
            .spawn()
        else {
            return eprintln!("skipped: no node");
        };
        let pid = child.id() as i32;
        std::thread::sleep(std::time::Duration::from_millis(500));
        unsafe { libc::kill(pid, libc::SIGSTOP) };
        std::thread::sleep(std::time::Duration::from_millis(100));
        let p = ProcId::of(&crate::proc::info(pid).unwrap());
        let mut store = Store::new(std::env::temp_dir().join("brumate-test-swap"), unsafe { libc::getuid() }).unwrap();
        assert_eq!(store.stdin_reads(p).unwrap(), 1);
        ours.write_all(b"hello").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(crate::proc::stdin_unread(pid), Some(0), "the stopped reader takes the data");
        assert_eq!(store.stdin_reads(p).unwrap(), 0);
        child.kill().unwrap();
        child.wait().unwrap();
    }

    /// A blocking read that the kernel completes while the process is stopped and swapped out must keep its data after the restore. node reads into a buffer that is filled with non-zero bytes, so the saved copy of the buffer is not zero.
    #[test]
    fn restore_keeps_data_the_kernel_wrote_while_swapped() {
        use std::io::{Read, Write};
        let (mut ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let Ok(mut child) = std::process::Command::new("node")
            .args([
                "-e",
                "const b = Buffer.alloc(16).fill(0x78); const n = require('fs').readSync(0, b); console.log(b.toString('latin1', 0, n))",
            ])
            .stdin(std::os::fd::OwnedFd::from(theirs))
            .stdout(std::process::Stdio::piped())
            .spawn()
        else {
            return eprintln!("skipped: no node");
        };
        let pid = child.id() as i32;
        std::thread::sleep(Duration::from_millis(500));
        unsafe { libc::kill(pid, libc::SIGSTOP) };
        std::thread::sleep(Duration::from_millis(100));
        let p = ProcId::of(&crate::proc::info(pid).unwrap());
        let dir = std::env::temp_dir().join(format!("brumate-test-keep-{pid}"));
        let mut store = Store::new(dir.clone(), unsafe { libc::getuid() }).unwrap();
        store.write(p).unwrap();
        store.release(p).unwrap();
        ours.write_all(b"hello").unwrap();
        std::thread::sleep(Duration::from_millis(200));
        store.restore(p).unwrap();
        unsafe { libc::kill(pid, libc::SIGCONT) };
        let mut out = String::new();
        child.stdout.take().unwrap().read_to_string(&mut out).unwrap();
        child.wait().unwrap();
        std::fs::remove_dir(&dir).unwrap();
        assert_eq!(out.trim(), "hello");
    }

    /// A process that holds many chunks of data gets all of it back, byte for byte. node hashes its data before the swap and after the restore.
    #[test]
    fn restore_gives_back_all_memory() {
        use std::io::{Read, Write};
        let (mut ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let js = "const c = require('crypto'); const keep = []; \
            for (let i = 0; i < 60; i++) { const b = Buffer.alloc(1 << 20); for (let j = 0; j < b.length; j += 64) b.writeUInt32LE((Math.random() * 2 ** 32) >>> 0, j); keep.push(b); } \
            const s = []; for (let i = 0; i < 5e5; i++) s.push({ a: i, b: 'item' + i }); \
            const h = () => { const x = c.createHash('sha1'); for (const b of keep) x.update(b); x.update(JSON.stringify(s)); return x.digest('hex'); }; \
            console.log(h()); require('fs').readSync(0, Buffer.alloc(1)); console.log(h());";
        let Ok(mut child) = std::process::Command::new("node")
            .args(["-e", js])
            .stdin(std::os::fd::OwnedFd::from(theirs))
            .stdout(std::process::Stdio::piped())
            .spawn()
        else {
            return eprintln!("skipped: no node");
        };
        let mut out = child.stdout.take().unwrap();
        let mut before = String::new();
        let mut byte = [0u8; 1];
        while out.read(&mut byte).unwrap() == 1 && byte[0] != b'\n' {
            before.push(byte[0] as char);
        }
        let pid = child.id() as i32;
        std::thread::sleep(Duration::from_millis(300));
        unsafe { libc::kill(pid, libc::SIGSTOP) };
        std::thread::sleep(Duration::from_millis(100));
        let p = ProcId::of(&crate::proc::info(pid).unwrap());
        let dir = std::env::temp_dir().join(format!("brumate-test-all-{pid}"));
        let mut store = Store::new(dir.clone(), unsafe { libc::getuid() }).unwrap();
        store.write(p).unwrap();
        assert!(store.release(p).unwrap() > 60 << 20);
        ours.write_all(b"x").unwrap();
        std::thread::sleep(Duration::from_millis(200));
        store.restore(p).unwrap();
        unsafe { libc::kill(pid, libc::SIGCONT) };
        let mut after = String::new();
        out.read_to_string(&mut after).unwrap();
        child.wait().unwrap();
        std::fs::remove_dir(&dir).unwrap();
        assert_eq!(before.len(), 40);
        assert_eq!(before, after.trim());
    }
}
