//! `dos.library`'s assign calls: `AssignLock`, `AssignPath`, `AssignLate`,
//! `AssignAdd` and `RemAssignList`.
//!
//! # Where an assign is
//!
//! One with a directory on a volume that a handler serves is a real entry on the
//! device list ([`crate::dosdevlist`]), with what NDK 3.2 `dos/dosextens.h` has:
//!
//! - a `DLT_DIRECTORY` with the lock of the first directory in `dol_Lock`, its
//!   handler's port in `dol_Task` and those after it in `dol_List`;
//! - a `DLT_NONBINDING` (`AssignPath`) or `DLT_LATE` (`AssignLate`) with the
//!   path in `dol_AssignName`. The first use of a `DLT_LATE` turns it into a
//!   `DLT_DIRECTORY`.
//!
//! [`crate::dossteps::find_dir`] looks names up there, a packet to each
//! directory in turn. A lock in one may also be on one of the runtime's own
//! volumes.
//!
//! An assign with only directories on the runtime's own volumes is one of
//! [`crate::vfs::Vfs`]'s, as `-a` makes them, by the path of the directory: so
//! everything that finds a file without asking a handler finds it there. The
//! lock is freed. What the list has of it is a copy for a program to look at
//! ([`crate::dosdevlist`]). One of `AssignPath` or `AssignLate` is there as the
//! path it is given, looked up at each use, or for the second only until that
//! finds a directory. The first handler's directory that is
//! added makes such an assign a real entry ([`onto_the_list`]), and those to a
//! path that goes through it as well.
//!
//! A command that `System()` runs in a runtime of its own is given the assigns
//! of the second kind, and what it makes of them is its caller's afterwards
//! ([`crate::vfs::Assigns`]).
//!
//! # What the calls do
//!
//! Measured on Kickstart 3.1 and 3.2 with `fixtures/dircalls assigns`:
//!
//! - `AssignAdd` puts the directory last. It fails, with `IoErr()` left alone,
//!   if there is no such assign, or if the name is a device's or a volume's or
//!   an assign's to a path.
//! - `RemAssignList` compares the lock with each directory's as `SameLock()`
//!   does, removes the first that is the same and frees its lock; the assign goes
//!   with its last directory. `IoErr()` is 0 then, also if there was none.
//! - `AssignPath` and `AssignLate` don't look at the path.
//! - A name longer than 30 characters is error 210, one that a device or volume
//!   has 203.

use crate::cpu::{Cpu, DataRegister};
use crate::dispatch::{DOS_LIBRARY_BASE, DispatchError, HandlerContext, LibraryTable};
use crate::dosdevlist::{self, AssignTo};
use crate::dosfile::{
    ERROR_INVALID_COMPONENT_NAME, ERROR_INVALID_LOCK, ERROR_OBJECT_EXISTS, ERROR_OBJECT_NOT_FOUND,
};
use crate::dosfilepkt::{ACTION_SAME_LOCK, free_lock, lock_port, lock_volume};
use crate::doslock::{LOCK_SAME, SHARED_LOCK};
use crate::dossteps::{Done, Flow, Stop, call, once, packet, step};
use crate::guestmem::{addr_from_bptr, guest_name, read_c_string};
use crate::lvos::dos::DOS_LVOS;

const DOSTRUE: u32 = 0xFFFF_FFFF;
const DOSFALSE: u32 = 0;

/// Real assign names are limited to 30 characters (`dos/dos.h`'s
/// `MAXFILENAME`-adjacent convention, per the RKRM's own documented
/// `ERROR_INVALID_COMPONENT_NAME` condition).
pub(crate) const MAX_ASSIGN_NAME_LEN: usize = 30;

/// The entry of an assign on the device list.
fn listed<C: Cpu>(ctx: &HandlerContext<'_, C>, name: &str) -> Option<u32> {
    dosdevlist::entry_for_path(ctx.mem, ctx.dos, name)
        .filter(|&entry| dosdevlist::is_any_assign(ctx.mem, entry))
}

/// Makes `name` what `to` says, or with `None` nothing, in place of what assign
/// it was: the locks of that one, which are to be freed.
fn replace<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    name: &str,
    to: Option<AssignTo<'_>>,
) -> Result<Vec<u32>, i32> {
    if name.len() > MAX_ASSIGN_NAME_LEN {
        return Err(ERROR_INVALID_COMPONENT_NAME);
    }
    let old = listed(ctx, name);
    let vfs = ctx.dos.vfs.as_ref().ok_or(ERROR_OBJECT_NOT_FOUND)?;
    if to.is_some()
        && (old.is_none() && dosdevlist::has_entry_named(ctx.mem, ctx.dos, name)
            || vfs.find_volume(name).is_some())
    {
        return Err(ERROR_OBJECT_EXISTS);
    }
    // One of the runtime's own: the directory's name, and its lock.
    let own = match &to {
        Some(AssignTo::Lock(lock)) if lock_port(ctx.dos, ctx.mem, *lock).is_none() => {
            let addr = addr_from_bptr(*lock);
            if !ctx.dos.locks.contains_key(&addr) {
                return Err(ERROR_INVALID_LOCK);
            }
            Some(ctx.dos.name_from_lock(addr)?)
        }
        _ => None,
    };
    // The new entry is made first: if there is no memory for it, the old assign
    // stays.
    let new = match to {
        Some(AssignTo::Path { path, .. }) if is_own_path(ctx, path) => None,
        Some(to) if own.is_none() => Some(dosdevlist::new_assign(
            ctx.heap, ctx.mem, ctx.dos, name, to,
        )?),
        _ => None,
    };
    let mut locks = Vec::new();
    if let Some(old) = old {
        locks = dosdevlist::assigned_locks(ctx.mem, old);
        dosdevlist::remove_assign(ctx.heap, ctx.mem, ctx.dos, old);
    }
    let vfs = ctx.dos.vfs.as_mut().expect("there was one above");
    match (to, own) {
        (None, _) => vfs.remove_assign(name),
        (Some(AssignTo::Lock(lock)), Some(directory)) => {
            vfs.set_assign(name, vec![directory]);
            // "The lock ... is then absorbed into the assign and should no
            // longer be used by the calling program".
            ctx.dos.unlock(ctx.heap, addr_from_bptr(lock));
        }
        (Some(AssignTo::Path { path, late }), _) if new.is_none() => {
            let path = guest_name(path);
            let vfs = ctx.dos.vfs.as_mut().expect("there was one above");
            vfs.set_path_assign(name, &path, late);
        }
        (Some(_), _) => {}
    }
    if let Some(new) = new {
        dosdevlist::list_assign(ctx.heap, ctx.mem, ctx.dos, new);
    }
    Ok(locks)
}

/// Whether a path begins with a volume or assign of the runtime's own.
fn is_own_path<C: Cpu>(ctx: &HandlerContext<'_, C>, path: &[u8]) -> bool {
    let Some(colon) = path.iter().position(|&c| c == b':') else {
        return false;
    };
    let name = guest_name(&path[..colon]);
    dosdevlist::entry_for_path(ctx.mem, ctx.dos, &name).is_none() && ctx.dos.has_volume(&name)
}

/// The three calls that make an assign, whatever it was before.
fn assign<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    to: Option<AssignTo<'_>>,
) -> Result<(), DispatchError> {
    let name = guest_name(&read_c_string(
        ctx.mem,
        ctx.cpu.data_register(DataRegister(1)),
    ));
    let handled = call(ctx, DOSFALSE, |ctx| {
        // The new one is there before the locks of the old are freed: another
        // task may use the name while this one waits.
        let locks = step(ctx, |ctx| {
            replace(ctx, &name, to).map(Done::Locks).map_err(Stop::Dos)
        })?
        .locks();
        for lock in locks {
            free_lock(ctx, what, lock)?;
        }
        once(ctx, |ctx| {
            dosdevlist::assigns_changed(ctx.heap, ctx.mem, ctx.dos);
            (0, 0)
        })?;
        Ok((DOSTRUE, None))
    })?;
    debug_assert!(handled);
    Ok(())
}

/// `AssignLock` (`D1` = name `CString*`, `D2` = lock `BPTR`, 0 to cancel the
/// assign). `D0` = `DOSTRUE`/`DOSFALSE` (+ `IoErr()` set on failure).
fn assign_lock_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let lock = ctx.cpu.data_register(DataRegister(2));
    let to = (lock != 0).then_some(AssignTo::Lock(lock));
    assign(ctx, "AssignLock", to)
}

/// `AssignPath` and `AssignLate` (`D1` = name `CString*`, `D2` = path
/// `CString*`). `D0` as for `AssignLock`.
fn assign_path<C: Cpu>(ctx: &mut HandlerContext<'_, C>, late: bool) -> Result<(), DispatchError> {
    let path = read_c_string(ctx.mem, ctx.cpu.data_register(DataRegister(2)));
    let what = if late { "AssignLate" } else { "AssignPath" };
    assign(ctx, what, Some(AssignTo::Path { path: &path, late }))
}

fn assign_path_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    assign_path(ctx, false)
}

fn assign_late_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    assign_path(ctx, true)
}

/// Moves an assign of the runtime's own to the device list, for a handler's
/// directory to be added; `None` if the guest heap is full. A directory of it
/// that isn't there is left out, and the entry is `None` if that is all of them.
fn onto_the_list<C: Cpu>(ctx: &mut HandlerContext<'_, C>, name: &str) -> Option<Option<u32>> {
    let vfs = ctx.dos.vfs.as_ref()?;
    let targets = vfs.assign_target_list(name)?;
    let mut entry = None;
    for target in targets {
        let locked = ctx.dos.lock(ctx.heap, ctx.mem, &target, SHARED_LOCK);
        let Ok(lock) = locked else {
            continue;
        };
        let added = match entry {
            None => {
                let to = AssignTo::Lock(lock);
                let added = dosdevlist::add_assign(ctx.heap, ctx.mem, ctx.dos, name, to);
                entry = listed(ctx, name);
                added.ok()
            }
            Some(entry) => dosdevlist::add_assigned_lock(ctx.heap, ctx.mem, ctx.dos, entry, lock),
        };
        added?;
    }
    Some(entry)
}

/// Adds the directory of `lock` to the assign `name`; whether it could.
fn add<C: Cpu>(ctx: &mut HandlerContext<'_, C>, name: &str, lock: u32) -> bool {
    let own = if lock_port(ctx.dos, ctx.mem, lock).is_some() {
        None
    } else {
        match ctx.dos.name_from_lock(addr_from_bptr(lock)) {
            Ok(directory) if lock != 0 => Some(directory),
            _ => return false,
        }
    };
    let entry = match listed(ctx, name) {
        Some(entry) if dosdevlist::is_assign(ctx.mem, entry) => Some(entry),
        Some(_) => return false,
        None => {
            // `PROGDIR:` is only an assign here.
            let vfs = ctx.dos.vfs.as_mut();
            let Some(vfs) = vfs.filter(|vfs| {
                vfs.is_directory_assign(name) && !name.eq_ignore_ascii_case("PROGDIR")
            }) else {
                return false;
            };
            if let Some(directory) = own {
                let mut targets = vfs.assign_target_list(name).unwrap_or_default();
                targets.push(directory);
                vfs.set_assign(name, targets);
                ctx.dos.unlock(ctx.heap, addr_from_bptr(lock));
                return true;
            }
            match onto_the_list(ctx, name) {
                Some(entry) => entry,
                None => return false,
            }
        }
    };
    match entry {
        Some(entry) => {
            dosdevlist::add_assigned_lock(ctx.heap, ctx.mem, ctx.dos, entry, lock).is_some()
        }
        None => {
            let to = AssignTo::Lock(lock);
            dosdevlist::add_assign(ctx.heap, ctx.mem, ctx.dos, name, to).is_ok()
        }
    }
}

/// `AssignAdd` (`D1` = name `CString*`, `D2` = lock `BPTR`). `D0` =
/// `DOSTRUE`/`DOSFALSE`; `IoErr()` is left alone.
fn assign_add_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let name = read_c_string(ctx.mem, ctx.cpu.data_register(DataRegister(1)));
    let lock = ctx.cpu.data_register(DataRegister(2));
    let added = add(ctx, &guest_name(&name), lock);
    dosdevlist::assigns_changed(ctx.heap, ctx.mem, ctx.dos);
    ctx.cpu
        .set_data_register(DataRegister(0), if added { DOSTRUE } else { DOSFALSE });
    Ok(())
}

/// Whether two locks are on the same directory, as `SameLock()` has it.
fn same<C: Cpu>(ctx: &mut HandlerContext<'_, C>, a: u32, b: u32) -> Flow<bool> {
    // The port to ask, or 0 with the answer.
    let (port, known) = once(ctx, |ctx| {
        let ports = [a, b].map(|lock| lock_port(ctx.dos, ctx.mem, lock));
        match ports {
            [None, None] => {
                let answer = ctx.dos.same_lock(addr_from_bptr(a), addr_from_bptr(b));
                (0, (answer == LOCK_SAME).into())
            }
            _ if a == b => (0, 1),
            [Some(port), Some(other)]
                if port == other && lock_volume(ctx.mem, a) == lock_volume(ctx.mem, b) =>
            {
                (port, 0)
            }
            _ => (0, 0),
        }
    })?;
    if port == 0 {
        return Ok(known != 0);
    }
    let args = [a, b, 0, 0, 0, 0, 0];
    let (same, _) = packet(ctx, "RemAssignList", port, ACTION_SAME_LOCK, args, &[])?;
    Ok(same != 0)
}

/// Removes the directory of `lock` from an assign of the runtime's own; whether
/// it had it.
fn remove_own<C: Cpu>(ctx: &mut HandlerContext<'_, C>, name: &str, lock: u32) -> bool {
    let vfs = ctx.dos.vfs.as_ref();
    let mut targets = vfs
        .and_then(|vfs| vfs.assign_target_list(name))
        .unwrap_or_default();
    let at = targets.iter().position(|target| {
        let locked = ctx.dos.lock(ctx.heap, ctx.mem, target, SHARED_LOCK);
        locked.is_ok_and(|own| {
            let own = addr_from_bptr(own);
            let same = ctx.dos.same_lock(own, addr_from_bptr(lock)) == LOCK_SAME;
            ctx.dos.unlock(ctx.heap, own);
            same
        })
    });
    let (Some(at), Some(vfs)) = (at, ctx.dos.vfs.as_mut()) else {
        return false;
    };
    targets.remove(at);
    if targets.is_empty() {
        vfs.remove_assign(name);
    } else {
        vfs.set_assign(name, targets);
    }
    true
}

/// `RemAssignList` (`D1` = name `CString*`, `D2` = lock `BPTR`, which stays the
/// caller's). `D0` = `DOSTRUE`/`DOSFALSE`.
fn rem_assign_list_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let name = read_c_string(ctx.mem, ctx.cpu.data_register(DataRegister(1)));
    let name = guest_name(&name);
    let lock = ctx.cpu.data_register(DataRegister(2));
    call(ctx, DOSFALSE, |ctx| {
        let (entry, own) = once(ctx, |ctx| {
            let entry = listed(ctx, &name).unwrap_or(0);
            let vfs = ctx.dos.vfs.as_ref();
            // `PROGDIR:` is only an assign here.
            let own = entry == 0
                && !name.eq_ignore_ascii_case("PROGDIR")
                && vfs.is_some_and(|vfs| vfs.is_directory_assign(&name));
            (entry, own.into())
        })?;
        if own != 0 {
            let (removed, _) = once(ctx, |ctx| {
                let removed = remove_own(ctx, &name, lock);
                dosdevlist::assigns_changed(ctx.heap, ctx.mem, ctx.dos);
                (removed.into(), 0)
            })?;
            return Ok((if removed != 0 { DOSTRUE } else { DOSFALSE }, Some(0)));
        }
        let locks = step(ctx, |ctx| {
            Ok(Done::Locks(match entry {
                0 => Vec::new(),
                entry => dosdevlist::assigned_locks(ctx.mem, entry),
            }))
        })?
        .locks();
        if locks.is_empty() {
            return Ok((DOSFALSE, None));
        }
        for at in locks {
            if !same(ctx, at, lock)? {
                continue;
            }
            let (removed, _) = once(ctx, |ctx| {
                // Another task may have changed it since.
                let there = dosdevlist::is_listed(ctx.mem, ctx.dos, entry)
                    && dosdevlist::assigned_locks(ctx.mem, entry).contains(&at);
                if there {
                    dosdevlist::remove_assigned_lock(ctx.heap, ctx.mem, ctx.dos, entry, at);
                }
                (there.into(), 0)
            })?;
            if removed != 0 {
                free_lock(ctx, "RemAssignList", at)?;
                return Ok((DOSTRUE, Some(0)));
            }
        }
        Ok((DOSFALSE, Some(0)))
    })?;
    Ok(())
}

/// Registers this module's calls onto [`DOS_LIBRARY_BASE`], looked up by name
/// through [`DOS_LVOS`]. Called from [`crate::dispatch::Runtime::new`]
/// alongside the other `dos.library` registrations.
pub fn register_dosassign_handlers<C: Cpu + 'static>(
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
    reg!("AssignLock", assign_lock_handler::<C>);
    reg!("AssignPath", assign_path_handler::<C>);
    reg!("AssignLate", assign_late_handler::<C>);
    reg!("AssignAdd", assign_add_handler::<C>);
    reg!("RemAssignList", rem_assign_list_handler::<C>);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{M68kCpu, TRAP_TABLE_END};
    use crate::dispatch::{Runtime, StartConfig};
    use crate::guestmem::write_c_string;
    use crate::memory::{AddressSpace, FlatMemory};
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
            let path = std::env::temp_dir().join(format!("volamos-dosassign-test-{tag}-{pid}-{n}"));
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

    /// `Lock(target, SHARED_LOCK)` then `AssignLock(name, D0)`. `D0` at
    /// exit is `AssignLock`'s own result.
    fn run_assign_lock(name: &[u8], target: &[u8], vfs_root: &Path) -> i32 {
        let mut words = Vec::new();
        let target_idx = push_move_imm_to_d(&mut words, 1, 0);
        push_move_imm_to_d(&mut words, 2, crate::doslock::SHARED_LOCK as u32);
        push_jsr(&mut words, 6, -84); // Lock(a6): D0 = BPTR or 0
        words.push(0x2200); // move.l d0,d1 (lock -> D1 for AssignLock)
        let name_idx = push_move_imm_to_d(&mut words, 2, 0);
        // AssignLock wants name in D1, lock in D2 -- swap what we just
        // built: D1 currently holds lock, D2 will hold the name ptr, so
        // exchange them.
        words.push(0xC342); // exg d1,d2
        push_jsr(&mut words, 6, -612); // AssignLock(a6)
        words.push(RTS);

        let target_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        let name_addr = target_addr + target.len() as u32;
        patch_imm32(&mut words, target_idx, target_addr);
        patch_imm32(&mut words, name_idx, name_addr);

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        write_c_string(&mut mem, target_addr, target);
        write_c_string(&mut mem, name_addr, name);

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: name_addr + name.len() as u32 + 0x100,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        rt.set_vfs(vfs_over(vfs_root));

        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed")
    }

    #[test]
    fn assign_lock_creates_a_working_assign() {
        let tmp = TempDir::new("basic");
        fs::create_dir(tmp.path().join("libs")).unwrap();

        let code = run_assign_lock(b"FOO\0", b"SYS:libs\0", tmp.path());
        assert_eq!(code, DOSTRUE as i32);
    }

    #[test]
    fn assign_lock_colliding_with_a_volume_name_fails() {
        let tmp = TempDir::new("collide");
        let code = run_assign_lock(b"SYS\0", b"SYS:\0", tmp.path());
        assert_eq!(code, DOSFALSE as i32);
    }

    #[test]
    fn set_assign_then_resolve_through_it() {
        let tmp = TempDir::new("resolve");
        fs::create_dir(tmp.path().join("libs")).unwrap();
        let mut vfs = vfs_over(tmp.path());
        vfs.set_assign("FOO", vec!["SYS:libs".to_string()]);
        let resolved = vfs
            .resolve("FOO:", crate::vfs::ResolveMode::MustExist)
            .unwrap();
        assert_eq!(resolved, tmp.path().join("libs"));
    }

    #[test]
    fn remove_assign_then_resolve_fails() {
        let tmp = TempDir::new("remove");
        let mut vfs = vfs_over(tmp.path());
        vfs.set_assign("FOO", vec!["SYS:".to_string()]);
        vfs.remove_assign("FOO");
        assert!(
            vfs.resolve("FOO:", crate::vfs::ResolveMode::MustExist)
                .is_err()
        );
    }

    #[test]
    fn remove_assign_of_an_unknown_name_is_a_no_op() {
        let tmp = TempDir::new("remove-unknown");
        let mut vfs = vfs_over(tmp.path());
        vfs.remove_assign("NOPE");
    }
}
