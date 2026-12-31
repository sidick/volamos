//! `dos.library` `GetDeviceProc`/`FreeDeviceProc`: resolves a path down
//! to the handler responsible for it.
//!
//! Found missing while running the real Workbench 3.1.4 `C:/Delete`
//! binary: it calls `GetDeviceProc` (after `Lock`+`CurrentDir` on the
//! target's containing directory) before deleting anything.
//!
//! # The handler port
//!
//! Real `GetDeviceProc` returns a `struct DevProc` whose `dvp_Port` is
//! the real `MsgPort` of the handler/file-system process responsible
//! for the path, and callers go on to send `DosPacket`s to it. For a device
//! that has such a handler that is what it is ([`crate::doshandler`]). The
//! runtime's own volumes have no handler processes, but one filesystem packet
//! port ([`crate::dosfile::DosState::fs_port_addr`]) whose `PutMsg` is
//! answered host-side by [`crate::dospkt::handle_fs_packet`] (issue
//! #186); every lock's `fl_Task` and every open file's `fh_Type` already
//! name it, and `dvp_Port` does too. (The console's handles name a port
//! of their own, [`crate::dosfile::DosState::console_port_addr`].) ixemul.library resolves every path
//! that way (`__plock()`: `GetDeviceProc`, then `ACTION_LOCATE_OBJECT`
//! and the action itself to `dvp_Port`), and gives up with
//! `ERROR_OBJECT_NOT_FOUND` when `dvp_Port` is `NULL`.
//!
//! `dvp_Lock` is a [`crate::doslock::SHARED_LOCK`] on the directory the
//! caller's packet name is *relative to* -- `GetDeviceProc`'s actual
//! role for e.g. `CreateDir()` internally, per the RKRM's own packet
//! documentation ("The lock in `dp_Arg1` is the directory to which the
//! path in `dp_Arg2` is relative. The `CreateDir()` function obtains it
//! from `GetDeviceProc()`"): for a name with a volume/assign prefix, the
//! root of that volume/assign (the caller sends the part after the
//! colon), and for a bare or relative name, the current directory (the
//! caller sends the name as given). The second half is measured on real
//! Kickstart 3.1 (r40.68, Copperline); real Kickstart returns a `NULL`
//! lock for a device-qualified name, but its per-volume `dvp_Port`
//! identifies the volume, where here every volume shares one port, so
//! the root lock is what carries it. The path itself is not checked:
//! `GetDeviceProc` finds the handler, not the file (issue #362).
//!
//! # More than one directory
//!
//! Called again with what it gave before, `GetDeviceProc` goes on to the next
//! directory of an assign, and gives `NULL` after the last, or at once for any
//! other name; what it gave before is freed either way. `dvp_Flags` has
//! `DVPF_ASSIGN` while there is another directory to come. For an assign to a
//! path the lock is made for the caller, with `DVPF_UNLOCK`, and freed with the
//! `DevProc` (all measured on Kickstart 3.1 and 3.2, `fixtures/dircalls
//! assigns`).

use crate::cpu::{Cpu, DataRegister};
use crate::dispatch::{DOS_LIBRARY_BASE, DispatchError, HandlerContext, LibraryTable};
use crate::dosfile::DosState;
use crate::dosfilepkt::free_lock;
use crate::doslock::SHARED_LOCK;
use crate::dossteps::{Done, Flow, Search, Stop, call, find_dir, once, step};
use crate::guestmem::{GuestHeap, addr_from_bptr, read_c_string};
use crate::lvos::dos::DOS_LVOS;
use crate::memory::AddressSpace;

const DVP_PORT_OFFSET: u32 = 0;
const DVP_LOCK_OFFSET: u32 = 4;
const DVP_FLAGS_OFFSET: u32 = 8;
const DVP_DEVNODE_OFFSET: u32 = 12;
const DEVPROC_SIZE: u32 = 16;

/// `dvp_Flags` (NDK `dos/dosextens.h`).
const DVPF_UNLOCK: u32 = 1;
const DVPF_ASSIGN: u32 = 2;

/// Releases a `DevProc` at `addr` (its `dvp_Lock`, then the struct
/// itself). Used by both `FreeDeviceProc` and `GetDeviceProc`'s own
/// "no more matches" path (which must free the caller's previous
/// `DevProc`, per the RKRM: "In case of failure, this function ...
/// releases all resources, including the `DevProc` structure provided
/// as second argument").
fn free_device_proc(
    heap: &mut GuestHeap,
    mem: &mut dyn AddressSpace,
    dos: &mut DosState,
    addr: u32,
) {
    if addr == 0 {
        return;
    }
    let lock_bptr = mem.read_u32(addr + DVP_LOCK_OFFSET);
    dos.unlock(heap, addr_from_bptr(lock_bptr));
    let _ = heap.free(addr);
}

/// A `DevProc` with these fields; `None` if the guest heap is full.
fn new_devproc(
    heap: &mut GuestHeap,
    mem: &mut dyn AddressSpace,
    port: u32,
    lock: u32,
    entry: u32,
) -> Option<u32> {
    let addr = heap.alloc(&mut *mem, DEVPROC_SIZE).ok()?;
    mem.write_u32(addr + DVP_PORT_OFFSET, port);
    mem.write_u32(addr + DVP_LOCK_OFFSET, lock);
    mem.write_u32(addr + DVP_FLAGS_OFFSET, 0);
    mem.write_u32(addr + DVP_DEVNODE_OFFSET, entry);
    Some(addr)
}

/// The packet port and a new lock for a name on one of the runtime's own
/// volumes.
pub(crate) fn port_and_lock(
    heap: &mut GuestHeap,
    mem: &mut dyn AddressSpace,
    dos: &mut DosState,
    name: &str,
) -> Result<(u32, u32), i32> {
    // `dvp_Lock` is what the caller's packet names are relative to (RKRM:
    // the part of `name` after the colon, or the whole name if there is
    // none, is "a path relative to dvp_Lock"). So:
    //
    // - a name with a volume/assign prefix gets a lock on that
    //   volume/assign *root*, and the caller sends the remainder. Real
    //   Kickstart hands back a NULL lock for a device (measured with
    //   Copperline) because its per-volume `dvp_Port` identifies the
    //   volume; here every volume shares one packet port, so the lock is
    //   what carries the volume.
    // - a bare or relative name gets a lock on the *current directory*
    //   (measured on real Kickstart 3.1: `GetDeviceProc("sub/f.txt")` and
    //   `GetDeviceProc("probe")` both return the cwd lock).
    //
    // This used to lock the name's containing directory, so the caller's
    // relative path was applied twice (`SYS:work` + `work/f.txt`), and a
    // bare name with the cwd at a volume root tried to lock `SYS:/`, the
    // parent of the root, and failed (issue #362).
    let lock_path = match name.find(':') {
        Some(i) => name[..=i].to_string(),
        None => dos
            .vfs
            .as_ref()
            .map(|v| v.cwd().to_string())
            .unwrap_or_default(),
    };

    let lock_bptr = dos
        .lock(heap, mem, &lock_path, SHARED_LOCK)
        .map_err(|code| {
            if code == crate::dosfile::ERROR_OBJECT_NOT_FOUND && name.contains(':') {
                // No such device: what Kickstart 3.1 and 3.2 say.
                crate::doshandler::ERROR_DEVICE_NOT_MOUNTED
            } else {
                code
            }
        })?;
    // The packet port every lock's fl_Task and file's fh_Type name:
    // see the module docs.
    let port = match dos.fs_port_addr(heap, mem) {
        Ok(port) => port,
        Err(code) => {
            dos.unlock(heap, addr_from_bptr(lock_bptr));
            return Err(code);
        }
    };
    Ok((port, lock_bptr))
}

/// What `GetDeviceProc` gave, for the call after it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Given {
    /// Which directory of an assign it was, and whether there is another.
    dir: usize,
    more: bool,
    /// Whether `dvp_Lock` is a handler's lock that was made for it.
    temporary: bool,
}

/// Where a name leads: the fields of a `DevProc`.
struct Way {
    port: u32,
    lock: u32,
    entry: u32,
    more: bool,
    temporary: bool,
    /// Whether it is an assign's to a path, one of the runtime's own.
    own_path: bool,
}

/// Makes the `DevProc` for directory `dir` of an assign, or for any other name;
/// as part of a step. `None` if the assign has no such directory.
fn directory<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    name: &[u8],
    dir: usize,
) -> Result<Option<Way>, i32> {
    let text = crate::guestmem::guest_name(name);
    let volume = text.split_once(':').map_or("", |(volume, _)| volume);
    if let Some(entry) = crate::dosdevlist::entry_for_path(ctx.mem, ctx.dos, volume)
        .filter(|&entry| crate::dosdevlist::is_assign(ctx.mem, entry))
    {
        let locks = crate::dosdevlist::assigned_locks(ctx.mem, entry);
        let Some(&lock) = locks.get(dir) else {
            return Ok(None);
        };
        // `dvp_Lock` stays its owner's, and `FreeDeviceProc()` leaves a
        // handler's lock alone. It frees one of the runtime's own, which so
        // gets a copy.
        let (port, lock) = match crate::dosfilepkt::lock_port(ctx.dos, ctx.mem, lock) {
            Some(port) => (port, lock),
            None => {
                let port = ctx.dos.fs_port_addr(ctx.heap, ctx.mem)?;
                let lock = addr_from_bptr(lock);
                (port, ctx.dos.dup_any_lock(ctx.heap, ctx.mem, lock)?)
            }
        };
        return Ok(Some(Way {
            port,
            lock,
            entry,
            more: dir + 1 < locks.len(),
            temporary: false,
            own_path: false,
        }));
    }
    // An assign of the runtime's own, or none.
    let targets = match ctx.dos.vfs.as_ref() {
        Some(vfs) if vfs.is_assign_name(volume) => {
            vfs.assign_target_list(volume).unwrap_or_default()
        }
        _ => Vec::new(),
    };
    let vfs = ctx.dos.vfs.as_ref();
    let own_path = vfs.is_some_and(|vfs| vfs.path_assign_is_late(volume) == Some(false));
    let more = dir + 1 < targets.len();
    let (port, lock) = if dir == 0 {
        port_and_lock(ctx.heap, ctx.mem, ctx.dos, &text)?
    } else {
        let Some(target) = targets.get(dir) else {
            return Ok(None);
        };
        let port = ctx.dos.fs_port_addr(ctx.heap, ctx.mem)?;
        let lock = ctx.dos.lock(ctx.heap, ctx.mem, target, SHARED_LOCK)?;
        (port, lock)
    };
    Ok(Some(Way {
        port,
        lock,
        entry: 0,
        more,
        temporary: false,
        own_path,
    }))
}

/// What `GetDeviceProc` answers: when it found a way, Kickstart 3.1 and 3.2
/// leave `IoErr()` at "device not mounted" (`fixtures/doscalls`).
fn found_way(addr: u32) -> (u32, Option<i32>) {
    let error = (addr != 0).then_some(crate::dosfile::ERROR_DEVICE_NOT_MOUNTED);
    (addr, error)
}

/// `GetDeviceProc` (`D1` = name `CString*`, `D2` = previous
/// `DevProc*`). `D0` = a new `DevProc*`, or `0` if `name` doesn't resolve or
/// there is no other directory after the previous one. A name on a device or
/// volume that a handler serves is [`crate::doshandler`]'s.
fn get_device_proc_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let what = "GetDeviceProc";
    let name = read_c_string(ctx.mem, ctx.cpu.data_register(DataRegister(1)));
    let prev = ctx.cpu.data_register(DataRegister(2));
    call(ctx, 0, |ctx| {
        let mut dir = 0;
        if prev != 0 {
            let (next, more) = once(ctx, |ctx| {
                let given = ctx.dos.handlers.dev_procs.get(&prev);
                given.map_or((0, 0), |given| (given.dir as u32 + 1, given.more.into()))
            })?;
            give_back(ctx, what, prev)?;
            if more == 0 {
                // The end of the iteration. `IoErr()` is left alone, as on
                // Kickstart 3.1 and 3.2, where the autodoc has
                // ERROR_NO_MORE_ENTRIES.
                return Ok((0, None));
            }
            dir = next as usize;
        }
        // An assign to a path, which is locked anew: only its name, as the lock
        // is to be on that directory.
        let colon = name.iter().position(|&c| c == b':').map_or(0, |at| at + 1);
        let (to_path, _) = once(ctx, |ctx| {
            let volume = crate::guestmem::guest_name(&name[..colon.saturating_sub(1)]);
            let entry = crate::dosdevlist::entry_for_path(ctx.mem, ctx.dos, &volume);
            let path = entry.and_then(|entry| crate::dosdevlist::assigned_path(ctx.mem, entry));
            (path.is_some().into(), 0)
        })?;
        let found = if to_path != 0 {
            find_dir(ctx, what, &name[..colon], Search::First, 0).map(|target| {
                target.map(|target| Way {
                    port: target.port,
                    lock: target.lock,
                    entry: target.entry,
                    more: false,
                    temporary: target.temporary,
                    own_path: false,
                })
            })
        } else {
            device(ctx, what, &name)
        };
        let elsewhere = match found {
            Err(Stop::Elsewhere(path)) => Some(path),
            Err(Stop::Host) => None,
            Err(stop) => return Err(stop),
            Ok(way) => {
                let (addr, _) = step(ctx, |ctx| {
                    let way = way.ok_or(Stop::Dos(crate::dosfile::ERROR_OBJECT_NOT_FOUND))?;
                    give(ctx, &way, 0)
                })?
                .pair();
                return Ok(found_way(addr));
            }
        };
        let (addr, _) = step(ctx, |ctx| {
            let way = match &elsewhere {
                Some(path) => {
                    let path = crate::guestmem::guest_name(path);
                    let port = ctx.dos.fs_port_addr(ctx.heap, ctx.mem);
                    let lock = ctx.dos.lock(ctx.heap, ctx.mem, &path, SHARED_LOCK);
                    Some(Way {
                        port: port.map_err(Stop::Dos)?,
                        lock: lock.map_err(Stop::Dos)?,
                        entry: 0,
                        more: false,
                        temporary: false,
                        own_path: false,
                    })
                }
                // One that isn't there is passed over, unless it is the first.
                None => loop {
                    match directory(ctx, &name, dir) {
                        Err(_) if dir > 0 => dir += 1,
                        way => break way.map_err(Stop::Dos)?,
                    }
                },
            };
            match way {
                Some(way) => give(ctx, &way, dir),
                None => Ok(Done::Pair(0, 0)),
            }
        })?
        .pair();
        Ok(found_way(addr))
    })?;
    Ok(())
}

/// The handler of a name that is not in an assign; [`Stop::Host`] for the rest.
fn device<C: Cpu>(ctx: &mut HandlerContext<'_, C>, what: &str, name: &[u8]) -> Flow<Option<Way>> {
    let found = step(ctx, |ctx| {
        use crate::dospipe::Outcome;
        let volume = name.iter().position(|&c| c == b':');
        let volume = crate::guestmem::guest_name(&name[..volume.unwrap_or(0)]);
        let assign = crate::dosdevlist::entry_for_path(ctx.mem, ctx.dos, &volume)
            .is_some_and(|entry| crate::dosdevlist::is_assign(ctx.mem, entry));
        if assign && !volume.eq_ignore_ascii_case("PROGDIR") {
            return Err(Stop::Host);
        }
        match crate::doshandler::device_proc(ctx, name, what)? {
            None => Err(Stop::Host),
            Some(Outcome::Switched) => Err(Stop::Parked),
            Some(Outcome::Done(Err(code))) => Err(Stop::Dos(code)),
            Some(Outcome::Done(Ok(found))) => {
                Ok(Done::Locks(vec![found.port, found.lock, found.entry]))
            }
        }
    })?
    .locks();
    let [port, lock, entry] = found[..] else {
        return Err(Stop::Host);
    };
    Ok(Some(Way {
        port,
        lock,
        entry,
        more: false,
        temporary: false,
        own_path: false,
    }))
}

/// Makes the `DevProc`, as part of a step.
fn give<C: Cpu>(ctx: &mut HandlerContext<'_, C>, way: &Way, dir: usize) -> Flow<Done> {
    let made = new_devproc(ctx.heap, ctx.mem, way.port, way.lock, way.entry);
    let Some(addr) = made else {
        ctx.dos.unlock(ctx.heap, addr_from_bptr(way.lock));
        return Err(Stop::Dos(crate::dosfile::ERROR_NO_FREE_STORE));
    };
    // As measured: the last directory has no DVPF_ASSIGN.
    let flags = match (way.more, way.temporary || way.own_path) {
        (true, _) => DVPF_ASSIGN,
        (false, true) => DVPF_UNLOCK,
        (false, false) => 0,
    };
    ctx.mem.write_u32(addr + DVP_FLAGS_OFFSET, flags);
    let given = Given {
        dir,
        more: way.more,
        temporary: way.temporary,
    };
    ctx.dos.handlers.dev_procs.insert(addr, given);
    Ok(Done::Pair(addr, 0))
}

/// Frees a `DevProc`, and its lock if that was made for it.
fn give_back<C: Cpu>(ctx: &mut HandlerContext<'_, C>, what: &str, addr: u32) -> Flow<()> {
    let (lock, _) = once(ctx, |ctx| {
        let given = ctx.dos.handlers.dev_procs.remove(&addr);
        let temporary = given.is_some_and(|given| given.temporary);
        let lock = ctx.mem.read_u32(addr.wrapping_add(DVP_LOCK_OFFSET));
        free_device_proc(ctx.heap, ctx.mem, ctx.dos, addr);
        (if temporary { lock } else { 0 }, 0)
    })?;
    if lock != 0 {
        free_lock(ctx, what, lock)?;
    }
    Ok(())
}

/// `FreeDeviceProc` (`D1` = `DevProc*`). No return value.
fn free_device_proc_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let addr = ctx.cpu.data_register(DataRegister(1));
    let d0 = ctx.cpu.data_register(DataRegister(0));
    call(ctx, d0, |ctx| {
        give_back(ctx, "FreeDeviceProc", addr)?;
        Ok((d0, None))
    })?;
    Ok(())
}

/// Registers `GetDeviceProc`/`FreeDeviceProc` onto [`DOS_LIBRARY_BASE`],
/// looked up by name through [`DOS_LVOS`]. Called from
/// [`crate::dispatch::Runtime::new`] alongside the other `dos.library`
/// registrations.
pub fn register_dosdevproc_handlers<C: Cpu + 'static>(
    table: &mut LibraryTable<C>,
    mem: &mut C::Memory,
) {
    macro_rules! reg {
        ($name:literal, $handler:expr) => {
            table
                .register_by_name(
                    mem,
                    DOS_LIBRARY_BASE,
                    DOS_LVOS,
                    "dos.library",
                    $name,
                    $handler,
                )
                .unwrap_or_else(|e| panic!("{} should be in DOS_LVOS: {e}", $name));
        };
    }
    reg!("GetDeviceProc", get_device_proc_handler::<C>);
    reg!("FreeDeviceProc", free_device_proc_handler::<C>);
    reg!("DeviceProc", crate::doshandler::device_proc_handler::<C>);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Core of `GetDeviceProc`: the lock `name` is relative to (see the
    /// comment in the body), locked ([`SHARED_LOCK`]) and wrapped in a
    /// heap-allocated `DevProc`.
    fn get_device_proc(
        heap: &mut GuestHeap,
        mem: &mut dyn AddressSpace,
        dos: &mut DosState,
        name: &str,
    ) -> Result<u32, i32> {
        let (port, lock) = port_and_lock(heap, mem, dos, name)?;
        new_devproc(heap, mem, port, lock, 0).ok_or_else(|| {
            dos.unlock(heap, addr_from_bptr(lock));
            crate::dosfile::ERROR_NO_FREE_STORE
        })
    }
    use crate::backend::{M68kCpu, TRAP_TABLE_END};
    use crate::dispatch::{Runtime, StartConfig};
    use crate::guestmem::write_c_string;
    use crate::memory::FlatMemory;
    use crate::vfs::{Vfs, VfsConfig};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let path =
                std::env::temp_dir().join(format!("volamos-dosdevproc-test-{tag}-{pid}-{n}"));
            fs::create_dir_all(&path).expect("create temp dir");
            TempDir { path }
        }
        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn vfs_over(root: &Path) -> Vfs {
        Vfs::new(VfsConfig {
            volumes: vec![("SYS".to_string(), root.to_path_buf())],
            assigns: vec![],
            auto_assign_root: None,
            cwd: "SYS:".to_string(),
            ..Default::default()
        })
        .expect("build vfs")
    }

    fn setup(root: &Path) -> (GuestHeap, FlatMemory, DosState) {
        let heap = GuestHeap::new(0x1000, 0x40000);
        let mem = FlatMemory::new(0x40000);
        let dos = DosState::new(Some(vfs_over(root)));
        (heap, mem, dos)
    }

    // --- get_device_proc / free_device_proc: unit-level ---

    #[test]
    fn get_device_proc_locks_what_the_name_is_relative_to_362() {
        let tmp = TempDir::new("unit-basic");
        fs::create_dir(tmp.path().join("work")).unwrap();
        fs::write(tmp.path().join("work/f.txt"), b"hi").unwrap();
        let (mut heap, mut mem, mut dos) = setup(tmp.path());

        // A qualified name: the volume root (the caller sends `work/f.txt`).
        let addr = get_device_proc(&mut heap, &mut mem, &mut dos, "SYS:work/f.txt").unwrap();
        assert_ne!(addr, 0);
        let port = mem.read_u32(addr + DVP_PORT_OFFSET);
        assert_eq!(
            port,
            dos.fs_port_addr(&mut heap, &mut mem).unwrap(),
            "dvp_Port should be the filesystem packet port"
        );
        let lock_addr = addr_from_bptr(mem.read_u32(addr + DVP_LOCK_OFFSET));
        assert_eq!(
            dos.locks.get(&lock_addr).unwrap().host_path,
            tmp.path(),
            "not SYS:work, or `work/f.txt` would be applied twice"
        );

        // A bare name at the volume root used to try to lock `SYS:/` (the
        // parent of the root) and fail.
        let addr = get_device_proc(&mut heap, &mut mem, &mut dos, "f.txt").unwrap();
        let lock_addr = addr_from_bptr(mem.read_u32(addr + DVP_LOCK_OFFSET));
        assert_eq!(dos.locks.get(&lock_addr).unwrap().host_path, tmp.path());

        // Bare and relative names: the current directory (real Kickstart
        // 3.1 returns the cwd lock for `sub/f.txt` and for a bare name).
        dos.vfs.as_mut().unwrap().set_cwd("SYS:work").unwrap();
        for name in ["f.txt", "sub/f.txt"] {
            let addr = get_device_proc(&mut heap, &mut mem, &mut dos, name).unwrap();
            let lock_addr = addr_from_bptr(mem.read_u32(addr + DVP_LOCK_OFFSET));
            assert_eq!(
                dos.locks.get(&lock_addr).unwrap().host_path,
                tmp.path().join("work"),
                "{name}"
            );
        }
    }

    #[test]
    fn get_device_proc_finds_the_handler_not_the_file_362() {
        let tmp = TempDir::new("unit-missing");
        let (mut heap, mut mem, mut dos) = setup(tmp.path());
        // The path under the volume need not exist; the volume must.
        assert!(get_device_proc(&mut heap, &mut mem, &mut dos, "SYS:nope/f.txt").is_ok());
        assert!(get_device_proc(&mut heap, &mut mem, &mut dos, "NOPE:f.txt").is_err());
    }

    #[test]
    fn free_device_proc_releases_the_lock_and_the_struct() {
        let tmp = TempDir::new("unit-free");
        fs::write(tmp.path().join("f.txt"), b"hi").unwrap();
        let (mut heap, mut mem, mut dos) = setup(tmp.path());
        // Pre-warm the lazily-created filesystem handler port (issue
        // #186: every lock now populates `fl_Task` with it, so the
        // *first* lock ever created in a `DosState`'s lifetime also
        // pays for this one-time, never-freed allocation -- see
        // `DosState::fs_port_addr`'s doc). Allocating it before
        // `free_before` is captured keeps this test measuring only the
        // lock's own, genuinely round-trippable cost.
        dos.fs_port_addr(&mut heap, &mut mem)
            .expect("fs port should be allocatable");
        let free_before = heap.free_bytes();

        let addr = get_device_proc(&mut heap, &mut mem, &mut dos, "SYS:f.txt").unwrap();
        assert!(heap.free_bytes() < free_before);
        let lock_bptr = mem.read_u32(addr + DVP_LOCK_OFFSET);
        let lock_addr = addr_from_bptr(lock_bptr);
        assert!(dos.locks.contains_key(&lock_addr));

        free_device_proc(&mut heap, &mut mem, &mut dos, addr);
        assert!(!dos.locks.contains_key(&lock_addr));
        assert_eq!(heap.free_bytes(), free_before);
    }

    #[test]
    fn free_device_proc_zero_is_a_no_op() {
        let tmp = TempDir::new("unit-free-zero");
        let (mut heap, mut mem, mut dos) = setup(tmp.path());
        free_device_proc(&mut heap, &mut mem, &mut dos, 0); // should not panic
    }

    // --- End-to-end: real A-line trap dispatch ---

    fn load_words(mem: &mut FlatMemory, addr: u32, words: &[u16]) {
        let mut offset = addr;
        for &w in words {
            mem.write_u16(offset, w);
            offset += 2;
        }
    }

    fn move_imm_to_d(n: u16) -> u16 {
        0x203C | (n << 9)
    }

    fn jsr_disp16(an: u16) -> u16 {
        0x4EA8 | an
    }

    const RTS: u16 = 0x4E75;

    fn push_move_imm_to_d(words: &mut Vec<u16>, dn: u16, imm: u32) -> usize {
        let idx = words.len();
        words.push(move_imm_to_d(dn));
        words.push((imm >> 16) as u16);
        words.push(imm as u16);
        idx
    }

    fn push_jsr(words: &mut Vec<u16>, an: u16, disp: i32) {
        words.push(jsr_disp16(an));
        words.push(disp as u16);
    }

    fn patch_imm32(words: &mut [u16], idx: usize, value: u32) {
        words[idx + 1] = (value >> 16) as u16;
        words[idx + 2] = value as u16;
    }

    #[test]
    fn end_to_end_get_device_proc_returns_a_lock_on_the_containing_dir() {
        let tmp = TempDir::new("getdeviceproc");
        fs::create_dir(tmp.path().join("work")).unwrap();
        fs::write(tmp.path().join("work/f.txt"), b"hi").unwrap();
        let name = b"SYS:work/f.txt\0";

        let mut words = Vec::new();
        let name_idx = push_move_imm_to_d(&mut words, 1, 0);
        push_move_imm_to_d(&mut words, 2, 0); // D2 = NULL (first call)
        push_jsr(&mut words, 6, -642); // GetDeviceProc(a6): D0 = DevProc*
        words.push(RTS);

        let name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        patch_imm32(&mut words, name_idx, name_addr);

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        write_c_string(&mut mem, name_addr, name);

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: name_addr + 0x40,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        rt.set_vfs(vfs_over(tmp.path()));

        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_ne!(code, 0, "should return a non-NULL DevProc*");

        let addr = code as u32;
        assert_ne!(
            rt.memory().read_u32(addr + DVP_PORT_OFFSET),
            0,
            "dvp_Port should be the filesystem packet port"
        );
        let lock_bptr = rt.memory().read_u32(addr + DVP_LOCK_OFFSET);
        assert_ne!(lock_bptr, 0, "dvp_Lock should be a real lock");
    }

    #[test]
    fn end_to_end_get_device_proc_unknown_volume_returns_null() {
        let tmp = TempDir::new("getdeviceproc-missing");

        let mut words = Vec::new();
        let name_idx = push_move_imm_to_d(&mut words, 1, 0);
        push_move_imm_to_d(&mut words, 2, 0);
        push_jsr(&mut words, 6, -642);
        words.push(RTS);

        let name = b"NOPE:f.txt\0";
        let name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        patch_imm32(&mut words, name_idx, name_addr);

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        write_c_string(&mut mem, name_addr, name);

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: name_addr + 0x40,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        rt.set_vfs(vfs_over(tmp.path()));

        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 0);
    }

    #[test]
    fn end_to_end_get_device_proc_then_free_unlocks_and_frees() {
        let tmp = TempDir::new("getdeviceproc-free");
        fs::write(tmp.path().join("f.txt"), b"hi").unwrap();
        let name = b"SYS:f.txt\0";

        let mut words = Vec::new();
        let name_idx = push_move_imm_to_d(&mut words, 1, 0);
        push_move_imm_to_d(&mut words, 2, 0);
        push_jsr(&mut words, 6, -642); // GetDeviceProc(a6): D0 = DevProc*
        words.push(0x2200); // move.l d0,d1 (save for FreeDeviceProc)
        push_jsr(&mut words, 6, -648); // FreeDeviceProc(a6)
        words.push(RTS);

        let name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        patch_imm32(&mut words, name_idx, name_addr);

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        write_c_string(&mut mem, name_addr, name);

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: name_addr + 0x40,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        rt.set_vfs(vfs_over(tmp.path()));

        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");
        // No direct accessor for post-run DosState from this harness;
        // this test's purpose is to confirm the trap-dispatch wiring for
        // both calls works end-to-end without panicking -- the actual
        // unlock-and-free effect is covered by the unit-level
        // `free_device_proc_releases_the_lock_and_the_struct` above.
    }
}
