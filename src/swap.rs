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
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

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
}

/// Records: (address u64 LE, length u64 LE, bytes), for each run of pages
/// that are not all zero.
fn write_file(t: &Task, regions: &[Region], path: &Path) -> Result<()> {
    let ps = page_size();
    let file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
    let mut enc = zstd::Encoder::new(BufWriter::new(file), 3)?;
    enc.multithread(4)?;
    let mut buf = vec![0u8; CHUNK];
    let zero = |b: &[u8]| b.iter().all(|&x| x == 0);
    for r in regions {
        let mut off = 0u64;
        while off < r.size {
            let len = (r.size - off).min(CHUNK as u64) as usize;
            let mut got = 0u64;
            let kr = unsafe { mach_vm_read_overwrite(t.0, r.addr + off, len as u64, buf.as_mut_ptr() as u64, &mut got) };
            ensure!(kr == KERN_SUCCESS && got as usize == len, "read {:#x}+{len} failed ({kr})", r.addr + off);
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
                enc.write_all(&(r.addr + off + start as u64).to_le_bytes())?;
                enc.write_all(&((p - start) as u64).to_le_bytes())?;
                enc.write_all(&buf[start..p])?;
            }
            off += len as u64;
        }
    }
    enc.finish()?.into_inner()?.sync_all()?;
    Ok(())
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
    let mut dec = zstd::Decoder::new(BufReader::new(File::open(path).context("swap file is missing")?))?;
    let mut head = [0u8; 16];
    loop {
        match dec.read_exact(&mut head) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e.into()),
        }
        let addr = u64::from_le_bytes(head[..8].try_into()?);
        let len = u64::from_le_bytes(head[8..].try_into()?) as usize;
        // The kernel shares the source pages with the target copy-on-write.
        // The buffer is freed right after, so the target owns its pages alone
        // and the next swap-out takes them again.
        let buf = Buffer::new(len)?;
        dec.read_exact(buf.bytes()).context("swap file is truncated")?;
        let kr = unsafe { mach_vm_write(task.0, addr, buf.addr as usize, len as u32) };
        if kr != KERN_SUCCESS {
            bail!("write {addr:#x}+{len} failed ({kr})");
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
}
