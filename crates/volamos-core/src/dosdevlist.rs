//! `dos.library`'s device list: `LockDosList`/`AttemptLockDosList`/
//! `UnLockDosList`, `NextDosEntry`/`FindDosEntry`, and `MakeDosEntry`/
//! `AddDosEntry`/`RemDosEntry`/`FreeDosEntry`.
//!
//! First needed by the real Workbench 3.1.4 `C:/Info` binary, which walks
//! the list to report on every mounted volume. A filesystem handler puts
//! its own volumes on it (issue #115).
//!
//! # What is on it
//!
//! One list in guest memory for the whole run, made the first time
//! anything asks for it ([`ensure_list`]). It starts out with a `DLT_VOLUME`
//! entry for each volume this runtime has ([`crate::vfs::VfsConfig::volumes`],
//! then those mounted from disk images), and a program adds and removes
//! entries of its own. An entry stays where it is until it is removed, so
//! the one `InfoData`'s `id_VolumeNode` points at ([`volume_node`]) is the
//! one on the list.
//!
//! An assign with a directory that a handler serves is an entry as a real system
//! has it ([`crate::dosassign`]). One that is only to the runtime's own volumes
//! is [`crate::vfs`]'s, and the list has a copy of it, with locks of its own, for
//! a program to find: real `C:Assign ADD` looks for the assign, and calls
//! `AssignLock` if there is none. The copies are made to match when a program
//! locks the list for `LDF_ASSIGNS` ([`show_assigns`]); no lookup of a path uses
//! them, so writing to one changes nothing, but `RemDosEntry` of one ends the
//! assign. `PROGDIR:` is not shown: on a real system it is not on the list. A
//! directory that isn't there is left out, and so is an assign with no other.
//! `GetDeviceProc` starts the
//! handler of a `DLT_DEVICE` a program added ([`crate::doshandler`]).
//!
//! # Locking
//!
//! Measured with `fixtures/doslist` on real Kickstart 3.1 (A1200) and 3.2,
//! in Copperline. One lock covers the whole list, whichever of
//! `LDF_DEVICES`, `LDF_VOLUMES` and `LDF_ASSIGNS` are given, and it behaves
//! as a `SignalSemaphore`, which is what it is here ([`semaphore`]):
//!
//! - `LockDosList` takes it shared for `LDF_READ` and exclusive for
//!   `LDF_WRITE`, and waits for it. With neither flag it is refused.
//! - `AttemptLockDosList` always tries for it exclusively, so it fails while
//!   anyone else has the list, if only for reading, and also while the
//!   caller itself has it for reading.
//! - The holder has a `Forbid()` too, which `UnLockDosList` ends.
//! - A process that waits for a lock no one can give up (its own shared one,
//!   for an exclusive one) is stopped with an error, as for any semaphore.
//!
//! An `UnLockDosList` without a lock does nothing.
//!
//! # Without the calls
//!
//! The ROM's filesystem (`FastFileSystem` 40.1) puts its volumes on the list
//! and takes them off by hand, under `Forbid()`: it follows `dl_Root`,
//! `rn_Info` and `di_DevInfo` (NDK `dos/dosextens.h`), and links a node it
//! allocated itself in or out there. So those structures are where a real
//! system has them: the [`DOS_ROOT_NODE`] is at a fixed address, the
//! `DosInfo` is made with the list, and the handle `LockDosList` gives is the
//! address of its `di_DevInfo`. The semaphore is `di_DevLock`. Of the rest,
//! `rn_Time` is the time the run began -- while it is 0, that filesystem sets
//! the system's clock by the date of the disk -- `rn_CliList` is an empty list,
//! and the other fields are 0.
//!
//! # `struct DosList` layout
//!
//! ```text
//! offset  0  dol_Next      BPTR  (next DosList, or 0)
//! offset  4  dol_Type      LONG  (DLT_VOLUME, ...)
//! offset  8  dol_Task      APTR  (a fixed non-NULL sentinel, never a
//!                                 real dereferenceable MsgPort -- see
//!                                 crate::dosfile::DEFAULT_FILE_SYS_TASK)
//! offset 12  dol_Lock      BPTR  (always 0 here)
//! offset 16  dol_misc      union, 24 bytes -- dol_volume variant used:
//!            +0  dol_VolumeDate  struct DateStamp (3 LONGs: Days/Mins/Ticks)
//!            +12 dol_LockList    BPTR (always 0 here)
//!            +16 dol_DiskType    LONG (ID_DOS_DISK)
//! offset 40  dol_Name      BSTR  (length-prefixed, also NUL-terminated
//!                                 as a courtesy, per the RKRM)
//! -- total 44 bytes
//! ```
//! Byte offsets confirmed against the AmiBlitz3 `dosextens.ab3` include
//! (the same external reference this session already used for the
//! `LOCK_SAME`-family constants), since the RKRM's own prose doesn't
//! give literal struct offsets.

use crate::cpu::{Cpu, DataRegister};
use crate::dispatch::{
    DOS_LIBRARY_BASE, DOS_ROOT_NODE, DispatchError, HandlerContext, LibraryTable,
};
use crate::dosfile::{DOSTRUE, DosState};
use crate::execsem::{Obtained, SIGNAL_SEMAPHORE_SIZE, obtain_or_block, obtain_semaphore_impl};
use crate::guestmem::{GuestHeap, addr_from_bptr, bptr_from_addr, guest_name, write_bstr};
use crate::lvos::dos::DOS_LVOS;
use crate::memory::AddressSpace;

pub const DLT_DEVICE: i32 = 0;
pub const DLT_DIRECTORY: i32 = 1;
pub const DLT_VOLUME: i32 = 2;
pub const DLT_LATE: i32 = 3;
pub const DLT_NONBINDING: i32 = 4;
pub const DLT_PRIVATE: i32 = -1;

pub const LDF_READ: u32 = 1 << 0;
pub const LDF_WRITE: u32 = 1 << 1;
pub const LDF_DEVICES: u32 = 1 << 2;
pub const LDF_VOLUMES: u32 = 1 << 3;
pub const LDF_ASSIGNS: u32 = 1 << 4;

const ID_DOS_DISK: u32 = 0x444F_5300;

const DOL_NEXT_OFFSET: u32 = 0;
pub(crate) const DOL_TYPE_OFFSET: u32 = 4;
pub(crate) const DOL_TASK_OFFSET: u32 = 8;
/// `dol_Lock`: an assign's lock on its directory.
const DOL_LOCK_OFFSET: u32 = 12;
/// `dol_assign`'s fields: the path of a `DLT_LATE` or `DLT_NONBINDING`, a C
/// string, and the `struct AssignList` of an assign's directories after the
/// first.
const DOL_ASSIGNNAME_OFFSET: u32 = 16;
const DOL_LIST_OFFSET: u32 = 20;
/// `struct AssignList`: `al_Next`, an address, and `al_Lock`.
const AL_LOCK_OFFSET: u32 = 4;
const ASSIGN_LIST_SIZE: u32 = 8;
/// `dol_handler`'s fields, for a `DLT_DEVICE`.
pub(crate) const DOL_HANDLER_OFFSET: u32 = 16;
pub(crate) const DOL_STACKSIZE_OFFSET: u32 = 20;
pub(crate) const DOL_PRIORITY_OFFSET: u32 = 24;
pub(crate) const DOL_STARTUP_OFFSET: u32 = 28;
pub(crate) const DOL_SEGLIST_OFFSET: u32 = 32;
pub(crate) const DOL_GLOBVEC_OFFSET: u32 = 36;
/// `dol_VolumeDate`, a `struct DateStamp`: 12 bytes.
const DOL_VOLUMEDATE_OFFSET: u32 = 16;
const DOL_DISKTYPE_OFFSET: u32 = 32;
const DOL_NAME_OFFSET: u32 = 40;
const DOSLIST_SIZE: u32 = 44;

/// Returns a stable, process-lifetime, non-dereferenceable synthetic
/// `dol_Task` id for `volume_name`, allocated the first time it's
/// asked for and reused after that (so repeated `LockDosList` sessions
/// hand back the *same* id for the same volume, matching how a real
/// volume's handler task doesn't change across the process's lifetime).
/// Distinct from [`crate::dosfile::DEFAULT_FILE_SYS_TASK`] (which is a
/// single shared sentinel for `GetFileSysTask`) since `crate::dospkt`'s
/// `DoPkt` needs to tell *which* volume a packet's `port` identifies.
fn task_id_for_volume(dos: &mut DosState, volume_name: &str) -> u32 {
    let key = volume_name.to_ascii_uppercase();
    let next_id =
        crate::dosfile::DEFAULT_FILE_SYS_TASK + (dos.volume_task_ids.len() as u32 + 1) * 4;
    *dos.volume_task_ids.entry(key).or_insert(next_id)
}

/// The volume name (as configured, uppercased) that `task_id` was
/// allocated for by [`task_id_for_volume`], or `None` if `task_id`
/// isn't a known volume's task id. Used by `crate::dospkt`'s `DoPkt`.
pub(crate) fn volume_for_task_id(dos: &DosState, task_id: u32) -> Option<String> {
    dos.volume_task_ids
        .iter()
        .find(|&(_, &id)| id == task_id)
        .map(|(name, _)| name.clone())
}

/// Where the list's header is in the `struct DosInfo` it is a part of: at
/// `di_DevInfo`, the `BPTR` to the first entry.
const DEV_INFO_OFFSET: u32 = 4;

/// `di_DevLock` from the header on: the semaphore of the list.
const DEV_LOCK_OFFSET: u32 = 16;

/// `struct DosInfo`: five longwords, `di_DevLock`, `di_EntryLock` and
/// `di_DeleteLock` (NDK `dos/dosextens.h`).
const DOS_INFO_SIZE: u32 = 20 + 3 * SIGNAL_SEMAPHORE_SIZE;

/// Where the list's semaphore is.
fn semaphore(header: u32) -> u32 {
    header + DEV_LOCK_OFFSET
}

/// The guest address of the device list's header, making the list if there
/// is none yet and appending a volume mounted since the last call. `None` if
/// the guest heap has no room.
fn ensure_list(
    heap: &mut GuestHeap,
    mem: &mut dyn AddressSpace,
    dos: &mut DosState,
) -> Option<u32> {
    let header = if dos.dos_list != 0 {
        dos.dos_list
    } else {
        let info = heap.alloc(&mut *mem, DOS_INFO_SIZE).ok()?;
        for i in 0..DOS_INFO_SIZE {
            mem.write_u8(info + i, 0);
        }
        let header = info + DEV_INFO_OFFSET;
        for i in 0..3 {
            crate::execsem::init_semaphore_impl(mem, semaphore(header) + i * SIGNAL_SEMAPHORE_SIZE);
        }
        mem.write_u32(DOS_ROOT_NODE + RN_INFO_OFFSET, bptr_from_addr(info));
        dos.dos_list = header;
        header
    };

    let mut volumes: Vec<String> = dos
        .vfs
        .as_ref()
        .map(|vfs| vfs.volumes().iter().map(|(name, _)| name.clone()).collect())
        .unwrap_or_default();
    // The volumes mounted from disk images (issue #461) are volumes too.
    volumes.extend(dos.device_volume_names());
    for name in volumes {
        // One that has a node was put on the list with it, and is not put
        // back if the guest took it off.
        if dos.volume_nodes.contains_key(&name.to_ascii_uppercase()) {
            continue;
        }
        let node = new_volume_node(heap, mem, dos, &name)?;
        let last = entries(mem, header).last().unwrap_or(header);
        mem.write_u32(last + DOL_NEXT_OFFSET, bptr_from_addr(node));
    }
    Some(header)
}

/// An entry that shows one of [`crate::vfs`]'s assigns.
#[derive(Debug)]
pub(crate) struct ShownAssign {
    entry: u32,
    name: String,
    targets: Vec<String>,
    /// Whether it is to a path, and one that the first use binds.
    path: Option<bool>,
}

/// Takes the entries of [`show_assigns`] off the list whose assigns are gone or
/// have changed, and frees their locks.
fn drop_stale(heap: &mut GuestHeap, mem: &mut dyn AddressSpace, dos: &mut DosState) {
    let current: Vec<bool> = dos
        .shown_assigns
        .iter()
        .map(|shown| {
            entry_for_path(mem, dos, &shown.name).is_none()
                && dos.vfs.as_ref().is_some_and(|vfs| {
                    vfs.assign_target_list(&shown.name).as_ref() == Some(&shown.targets)
                        && vfs.path_assign_is_late(&shown.name) == shown.path
                })
        })
        .collect();
    let mut current = current.into_iter();
    let (keep, stale): (Vec<_>, Vec<_>) = std::mem::take(&mut dos.shown_assigns)
        .into_iter()
        .partition(|_| current.next() == Some(true));
    dos.shown_assigns = keep;
    for shown in stale {
        for lock in assigned_locks(mem, shown.entry) {
            dos.unlock(heap, addr_from_bptr(lock));
        }
        rem_dos_entry(mem, dos.dos_list, shown.entry);
        free_entry(heap, mem, shown.entry);
    }
}

/// After a call that may have changed the runtime's own assigns: what the list
/// still shows of them must not keep a directory locked. With the list locked it
/// is left to the next lock on it, as someone may be going through it.
pub(crate) fn assigns_changed(
    heap: &mut GuestHeap,
    mem: &mut dyn AddressSpace,
    dos: &mut DosState,
) {
    if dos.dos_list != 0 && crate::execsem::nest_count(mem, semaphore(dos.dos_list)) == 0 {
        drop_stale(heap, mem, dos);
    }
}

/// The assigns to a path that are on the list, for the program that started
/// this one.
pub(crate) fn listed_paths(mem: &dyn AddressSpace, dos: &DosState) -> Vec<crate::vfs::ListedPath> {
    entries(mem, dos.dos_list)
        .filter(|&entry| !is_shown(dos, entry))
        .filter_map(|entry| {
            let (path, late) = assigned_path(mem, entry)?;
            Some((entry_name(mem, entry), path, late))
        })
        .collect()
}

/// Takes over what a command made of the assigns, after
/// [`crate::vfs::Vfs::adopt_assigns`]: those to a path that were on its own
/// device list. One that doesn't fit the guest heap is lost.
pub(crate) fn after_command(heap: &mut GuestHeap, mem: &mut dyn AddressSpace, dos: &mut DosState) {
    for (name, path, late) in std::mem::take(&mut dos.command_paths) {
        let to = AssignTo::Path { path: &path, late };
        let _ = add_assign(heap, mem, dos, &name, to);
    }
    assigns_changed(heap, mem, dos);
}

/// Makes the entries for the runtime's own assigns match what they are now. The
/// caller is the only one with the list locked. One that doesn't fit the guest
/// heap is left out.
fn show_assigns(heap: &mut GuestHeap, mem: &mut dyn AddressSpace, dos: &mut DosState) {
    // One with a directory left out is made anew if that is there by now.
    let mut shown_assigns = std::mem::take(&mut dos.shown_assigns);
    for shown in shown_assigns.iter_mut().filter(|a| a.path.is_none()) {
        let locks = assigned_locks(mem, shown.entry).len();
        if locks < shown.targets.len() {
            let mut there = |target: &String| {
                let lock = dos.lock(heap, mem, target, crate::doslock::SHARED_LOCK);
                lock.map(|lock| dos.unlock(heap, addr_from_bptr(lock)))
                    .is_ok()
            };
            if shown.targets.iter().filter(|target| there(target)).count() != locks {
                shown.targets.clear();
            }
        }
    }
    dos.shown_assigns = shown_assigns;
    drop_stale(heap, mem, dos);
    let Some(vfs) = dos.vfs.as_ref() else {
        return;
    };
    let wanted: Vec<(String, Vec<String>, Option<bool>)> = vfs
        .assign_names()
        .filter(|name| !name.eq_ignore_ascii_case("PROGDIR"))
        .map(|name| {
            let targets = vfs.assign_target_list(name).unwrap_or_default();
            (name.to_string(), targets, vfs.path_assign_is_late(name))
        })
        .collect();
    for (name, targets, path) in wanted {
        if dos.shown_assigns.iter().any(|shown| shown.name == name)
            || has_entry_named(mem, dos, &name)
        {
            continue;
        }
        if let Some(entry) = show_assign(heap, mem, dos, &name, &targets, path) {
            dos.shown_assigns.push(ShownAssign {
                entry,
                name,
                targets,
                path,
            });
        }
    }
}

/// Makes the entry of [`show_assigns`] for one assign and puts it on the list.
fn show_assign(
    heap: &mut GuestHeap,
    mem: &mut dyn AddressSpace,
    dos: &mut DosState,
    name: &str,
    targets: &[String],
    path: Option<bool>,
) -> Option<u32> {
    let text = crate::dosdev::latin1_bytes(name);
    let entry = new_entry(heap, mem, &text, DLT_DIRECTORY as u32)?;
    let mut shown = path.is_some();
    if let Some(late) = path {
        let path = crate::dosdev::latin1_bytes(targets.first().map_or("", String::as_str));
        if set_path(heap, mem, entry, &path, late).is_none() {
            free_entry(heap, mem, entry);
            return None;
        }
    } else {
        let mut last = 0;
        for target in targets {
            let Ok(lock) = dos.lock(heap, mem, target, crate::doslock::SHARED_LOCK) else {
                continue;
            };
            name_volume(heap, mem, dos, lock);
            if !shown {
                set_first_lock(mem, entry, lock);
                shown = true;
            } else if let Some(node) = alloc_vec(heap, mem, ASSIGN_LIST_SIZE) {
                mem.write_u32(node + AL_LOCK_OFFSET, lock);
                let from = if last == 0 {
                    entry + DOL_LIST_OFFSET
                } else {
                    last
                };
                mem.write_u32(from, node);
                last = node;
            } else {
                dos.unlock(heap, addr_from_bptr(lock));
            }
        }
    }
    if !shown {
        free_entry(heap, mem, entry);
        return None;
    }
    put_on_list(mem, dos.dos_list, entry);
    Some(entry)
}

/// Gives a lock of the runtime's own that goes into an assign its `fl_Volume`,
/// which is 0 otherwise ([`crate::doslock`]): real `C:Assign` takes the volume's
/// name from there.
fn name_volume(heap: &mut GuestHeap, mem: &mut dyn AddressSpace, dos: &mut DosState, lock: u32) {
    let Ok(path) = dos.name_from_lock(addr_from_bptr(lock)) else {
        return;
    };
    if let Some((volume, _)) = path.split_once(':') {
        let node = volume_node(heap, mem, dos, volume);
        let at = addr_from_bptr(lock) + crate::doslock::FL_VOLUME_OFFSET;
        mem.write_u32(at, bptr_from_addr(node));
    }
}

/// Makes the first directory of an assign that of `lock`.
fn set_first_lock(mem: &mut dyn AddressSpace, entry: u32, lock: u32) {
    let port = lock_task(mem, lock);
    mem.write_u32(entry + DOL_TASK_OFFSET, port);
    mem.write_u32(entry + DOL_LOCK_OFFSET, lock);
}

/// Makes a new entry an assign to `path`; `None` if the guest heap is full.
fn set_path(
    heap: &mut GuestHeap,
    mem: &mut dyn AddressSpace,
    entry: u32,
    path: &[u8],
    late: bool,
) -> Option<()> {
    let copy = alloc_vec(heap, mem, path.len() as u32 + 1)?;
    crate::guestmem::write_c_string(mem, copy, path);
    let kind = if late { DLT_LATE } else { DLT_NONBINDING };
    mem.write_u32(entry + DOL_TYPE_OFFSET, kind as u32);
    mem.write_u32(entry + DOL_ASSIGNNAME_OFFSET, copy);
    Some(())
}

/// Puts `entry` at the head of the list.
fn put_on_list(mem: &mut dyn AddressSpace, list: u32, entry: u32) {
    let head = mem.read_u32(list + DOL_NEXT_OFFSET);
    mem.write_u32(entry + DOL_NEXT_OFFSET, head);
    mem.write_u32(list + DOL_NEXT_OFFSET, bptr_from_addr(entry));
}

/// Whether `entry` only shows an assign of the runtime's own.
fn is_shown(dos: &DosState, entry: u32) -> bool {
    dos.shown_assigns.iter().any(|shown| shown.entry == entry)
}

/// The entries after `dlist` (a header or an entry), in order. Bounded: every
/// `dol_Next` comes from guest memory, which can be cyclic (a stale pointer
/// into reused heap, a hand-built list), and the host must not spin on that
/// (issue #362).
fn entries(mem: &dyn AddressSpace, dlist: u32) -> impl Iterator<Item = u32> + '_ {
    let next = move |addr: u32| match mem.read_u32(addr.wrapping_add(DOL_NEXT_OFFSET)) {
        0 => None,
        bptr => Some(addr_from_bptr(bptr)),
    };
    let first = if dlist == 0 { None } else { next(dlist) };
    std::iter::successors(first, move |&addr| next(addr))
        .take(crate::guestmem::MAX_GUEST_LIST_WALK as usize)
}

/// Makes the `DosList` node of volume `name` and records it in
/// [`DosState::volume_nodes`], without putting it on the list.
fn new_volume_node(
    heap: &mut GuestHeap,
    mem: &mut dyn AddressSpace,
    dos: &mut DosState,
    name: &str,
) -> Option<u32> {
    let node = new_entry(heap, mem, name.as_bytes(), DLT_VOLUME as u32)?;
    // Non-NULL, matching a real live volume -- see
    // crate::dosfile::DEFAULT_FILE_SYS_TASK's doc comment for why callers
    // like Info() check this for NULL rather than dereferencing it, and
    // task_id_for_volume's for why each volume gets a distinct id rather
    // than sharing one.
    mem.write_u32(node + DOL_TASK_OFFSET, task_id_for_volume(dos, name));
    mem.write_u32(node + DOL_DISKTYPE_OFFSET, ID_DOS_DISK);
    dos.volume_nodes.insert(name.to_ascii_uppercase(), node);
    Some(node)
}

/// `rn_Time`, a `struct DateStamp`.
const RN_TIME_OFFSET: u32 = 8;
const RN_INFO_OFFSET: u32 = 24;
const RN_CLI_LIST_OFFSET: u32 = 32;
/// `struct RootNode`.
pub(crate) const ROOT_NODE_SIZE: u32 = 56;

/// Fills in the [`DOS_ROOT_NODE`], still without a device list.
pub(crate) fn init_root_node(mem: &mut dyn AddressSpace, now: [u32; 3]) {
    for i in 0..ROOT_NODE_SIZE {
        mem.write_u8(DOS_ROOT_NODE + i, 0);
    }
    for (i, part) in (0..).zip(now) {
        mem.write_u32(DOS_ROOT_NODE + RN_TIME_OFFSET + i * 4, part);
    }
    crate::execlist::init_list_header(mem, DOS_ROOT_NODE + RN_CLI_LIST_OFFSET);
}

/// Makes the list, for a program that looks at it without a call. Without
/// memory for it there is none, and the calls say so.
pub(crate) fn make_list(heap: &mut GuestHeap, mem: &mut dyn AddressSpace, dos: &mut DosState) {
    let _ = ensure_list(heap, mem, dos);
}

/// The size `AllocVec` keeps in front of a block.
const VEC_HEADER: u32 = 4;

/// A cleared block as `AllocVec` gives one, so that the guest may `FreeVec`
/// what `MakeDosEntry` allocated, and `FreeDosEntry` a name the guest put in
/// its place.
fn alloc_vec(heap: &mut GuestHeap, mem: &mut dyn AddressSpace, size: u32) -> Option<u32> {
    let block = heap.alloc(&mut *mem, size + VEC_HEADER).ok()?;
    mem.write_u32(block, size + VEC_HEADER);
    for i in 0..size {
        mem.write_u8(block + VEC_HEADER + i, 0);
    }
    Some(block + VEC_HEADER)
}

/// A `DosList` of `dol_Type` `kind` with a copy of `name`, all else 0; `None`
/// if the guest heap has no room.
fn new_entry(
    heap: &mut GuestHeap,
    mem: &mut dyn AddressSpace,
    name: &[u8],
    kind: u32,
) -> Option<u32> {
    let name = &name[..name.len().min(255)];
    let node = alloc_vec(heap, mem, DOSLIST_SIZE)?;
    // +1 length byte, +1 for the NUL after the text (see the module docs).
    let Some(name_addr) = alloc_vec(heap, mem, name.len() as u32 + 2) else {
        let _ = heap.free(node - VEC_HEADER);
        return None;
    };
    write_bstr(mem, name_addr, name);
    mem.write_u32(node + DOL_TYPE_OFFSET, kind);
    mem.write_u32(node + DOL_NAME_OFFSET, bptr_from_addr(name_addr));
    Some(node)
}

/// The `DosList` node of volume `name`, which stays valid for the rest of the
/// run: what an `InfoData`'s `id_VolumeNode` points at (see
/// `crate::dospkt`). Real `C:Info` reads the volume's name through it, and
/// without one prints "Invalid/unknown" for every disk. `0` if the heap is
/// exhausted.
pub(crate) fn volume_node(
    heap: &mut GuestHeap,
    mem: &mut dyn AddressSpace,
    dos: &mut DosState,
    name: &str,
) -> u32 {
    let _ = ensure_list(heap, mem, dos);
    match dos.volume_nodes.get(&name.to_ascii_uppercase()) {
        Some(&node) => node,
        None => new_volume_node(heap, mem, dos, name).unwrap_or(0),
    }
}

/// Core of `AddDosEntry`: puts `entry` at the head of the list, where real
/// DOS puts it, or fails with `ERROR_OBJECT_EXISTS` for a name that is taken.
///
/// A volume's is taken only by a volume with the same name and date, any
/// other's by any entry of that name: so a volume may have the name of a
/// device, but a device that comes after the volume may not. That is the
/// autodoc's rule, and what Kickstart 3.1 and 3.2 do; the AmigaDOS Manual
/// has a volume refused for a device's name.
fn add_dos_entry(mem: &mut dyn AddressSpace, dos: &DosState, entry: u32) -> Result<(), i32> {
    let name = entry_name(mem, entry);
    let is_volume = |mem: &dyn AddressSpace, addr: u32| {
        mem.read_u32(addr.wrapping_add(DOL_TYPE_OFFSET)) as i32 == DLT_VOLUME
    };
    let date = |mem: &dyn AddressSpace, addr: u32| {
        [0, 4, 8].map(|i| mem.read_u32(addr.wrapping_add(DOL_VOLUMEDATE_OFFSET + i)))
    };
    let volume = is_volume(mem, entry);
    let taken = entries(mem, dos.dos_list).any(|other| {
        !is_shown(dos, other)
            && entry_name(mem, other).eq_ignore_ascii_case(&name)
            && (!volume || is_volume(mem, other) && date(mem, other) == date(mem, entry))
    });
    // The runtime's own assigns are names on a real list as well.
    let assign = !volume
        && dos
            .vfs
            .as_ref()
            .is_some_and(|vfs| vfs.assign_target(&name).is_some());
    if taken || assign {
        return Err(crate::dosfile::ERROR_OBJECT_EXISTS);
    }
    put_on_list(mem, dos.dos_list, entry);
    Ok(())
}

/// Core of `RemDosEntry`: whether `entry` was on the list.
fn rem_dos_entry(mem: &mut dyn AddressSpace, list: u32, entry: u32) -> bool {
    if entry == 0 {
        return false;
    }
    let Some(before) = std::iter::once(list)
        .chain(entries(mem, list))
        .find(|&addr| addr != 0 && mem.read_u32(addr + DOL_NEXT_OFFSET) == bptr_from_addr(entry))
    else {
        return false;
    };
    let next = mem.read_u32(entry + DOL_NEXT_OFFSET);
    mem.write_u32(before + DOL_NEXT_OFFSET, next);
    true
}

/// The name of `entry` as text, to compare with another: a volume's own is
/// UTF-8 like its paths, where a program may well give it in Latin-1
/// ([`guest_name`] reads both).
pub(crate) fn entry_name(mem: &dyn AddressSpace, entry: u32) -> String {
    let bptr = mem.read_u32(entry.wrapping_add(DOL_NAME_OFFSET));
    guest_name(&crate::guestmem::read_bstr(mem, addr_from_bptr(bptr)))
}

/// The entry a path that starts with `name` and a colon is for: the first
/// device, volume or assign of that name on the list, unless it is one of the
/// runtime's own volumes, which [`crate::vfs`] serves, as it does its own
/// assigns.
pub(crate) fn entry_for_path(mem: &dyn AddressSpace, dos: &DosState, name: &str) -> Option<u32> {
    entries(mem, dos.dos_list)
        .find(|&addr| {
            let kind = mem.read_u32(addr.wrapping_add(DOL_TYPE_OFFSET)) as i32;
            kind != DLT_PRIVATE
                && !is_shown(dos, addr)
                && entry_name(mem, addr).eq_ignore_ascii_case(name)
        })
        .filter(|entry| !dos.volume_nodes.values().any(|node| node == entry))
}

/// Whether there is anything on the list that is not one of the runtime's own
/// volumes or assigns: a command run in guest memory of its own could not reach
/// it.
pub(crate) fn has_guest_entries(mem: &dyn AddressSpace, dos: &DosState) -> bool {
    entries(mem, dos.dos_list).any(|addr| {
        let kind = mem.read_u32(addr.wrapping_add(DOL_TYPE_OFFSET)) as i32;
        kind != DLT_PRIVATE
            && !is_shown(dos, addr)
            && !dos.volume_nodes.values().any(|&node| node == addr)
    })
}

/// Whether `entry` is on the list.
pub(crate) fn is_listed(mem: &dyn AddressSpace, dos: &DosState, entry: u32) -> bool {
    entries(mem, dos.dos_list).any(|addr| addr == entry)
}

/// Makes a `DLT_DEVICE` entry called `name` and puts it on the list, which is
/// known not to have the name. `None` if the guest heap is full.
pub(crate) fn add_device(
    heap: &mut GuestHeap,
    mem: &mut dyn AddressSpace,
    dos: &mut DosState,
    name: &str,
) -> Option<u32> {
    ensure_list(heap, mem, dos)?;
    let entry = new_entry(heap, mem, name.as_bytes(), DLT_DEVICE as u32)?;
    add_dos_entry(mem, dos, entry).ok()?;
    Some(entry)
}

/// Whether `entry` is an assign to one or more directories.
pub(crate) fn is_assign(mem: &dyn AddressSpace, entry: u32) -> bool {
    mem.read_u32(entry + DOL_TYPE_OFFSET) as i32 == DLT_DIRECTORY
}

/// Whether `entry` is an assign of any kind.
pub(crate) fn is_any_assign(mem: &dyn AddressSpace, entry: u32) -> bool {
    is_assign(mem, entry) || assigned_path(mem, entry).is_some()
}

/// The path of an assign that is one, and whether it is to become an assign to
/// the directory at the first use (`DLT_LATE`).
pub(crate) fn assigned_path(mem: &dyn AddressSpace, entry: u32) -> Option<(Vec<u8>, bool)> {
    let kind = mem.read_u32(entry + DOL_TYPE_OFFSET) as i32;
    if !matches!(kind, DLT_LATE | DLT_NONBINDING) {
        return None;
    }
    let path = match mem.read_u32(entry + DOL_ASSIGNNAME_OFFSET) {
        0 => Vec::new(),
        path => crate::guestmem::read_c_string(mem, path),
    };
    Some((path, kind == DLT_LATE))
}

/// The nodes of an assign's directories after the first.
fn more_dirs(mem: &dyn AddressSpace, entry: u32) -> impl Iterator<Item = u32> + '_ {
    let some = |addr: u32| (addr != 0).then_some(addr);
    let first = some(mem.read_u32(entry + DOL_LIST_OFFSET));
    std::iter::successors(first, move |&node| some(mem.read_u32(node)))
        .take(crate::guestmem::MAX_GUEST_LIST_WALK as usize)
}

/// The locks of an assign's directories, in the order they are searched; none
/// for an assign to a path.
pub(crate) fn assigned_locks(mem: &dyn AddressSpace, entry: u32) -> Vec<u32> {
    if !is_assign(mem, entry) {
        return Vec::new();
    }
    let more = more_dirs(mem, entry).map(|node| mem.read_u32(node + AL_LOCK_OFFSET));
    std::iter::once(assigned_lock(mem, entry))
        .chain(more)
        .collect()
}

/// `dol_Lock` of an assign, a BPTR.
pub(crate) fn assigned_lock(mem: &dyn AddressSpace, entry: u32) -> u32 {
    mem.read_u32(entry + DOL_LOCK_OFFSET)
}

/// What a new assign is to.
#[derive(Clone, Copy)]
pub(crate) enum AssignTo<'a> {
    /// The directory of this lock, a BPTR.
    Lock(u32),
    /// This path, looked up at each use, or only at the first if `late`.
    Path { path: &'a [u8], late: bool },
}

/// `fl_Task` of a lock.
fn lock_task(mem: &dyn AddressSpace, lock: u32) -> u32 {
    mem.read_u32(addr_from_bptr(lock) + crate::doslock::FL_TASK_OFFSET)
}

/// Makes `name` an assign on the list, in place of one of the runtime's own; an
/// `IoErr()` code if the name is a device's or a volume's, or the guest heap is
/// full.
pub(crate) fn add_assign(
    heap: &mut GuestHeap,
    mem: &mut dyn AddressSpace,
    dos: &mut DosState,
    name: &str,
    to: AssignTo<'_>,
) -> Result<(), i32> {
    if has_entry_named(mem, dos, name) {
        return Err(crate::dosfile::ERROR_OBJECT_EXISTS);
    }
    let entry = new_assign(heap, mem, dos, name, to)?;
    list_assign(heap, mem, dos, entry);
    Ok(())
}

/// Makes `name` an assign to the directories of all of `locks`, of which there is
/// at least one, in place of one of the runtime's own. `None`, with nothing
/// changed, if the guest heap is full.
pub(crate) fn add_assign_to(
    heap: &mut GuestHeap,
    mem: &mut dyn AddressSpace,
    dos: &mut DosState,
    name: &str,
    locks: &[u32],
) -> Option<()> {
    let (&first, more) = locks.split_first()?;
    let entry = new_assign(heap, mem, dos, name, AssignTo::Lock(first)).ok()?;
    for &lock in more {
        if append_lock(heap, mem, dos, entry, lock).is_none() {
            free_entry(heap, mem, entry);
            return None;
        }
    }
    list_assign(heap, mem, dos, entry);
    Some(())
}

/// Makes the entry of an assign, but doesn't put it on the list yet
/// ([`list_assign`]): an `IoErr()` code if the guest heap is full.
pub(crate) fn new_assign(
    heap: &mut GuestHeap,
    mem: &mut dyn AddressSpace,
    dos: &mut DosState,
    name: &str,
    to: AssignTo<'_>,
) -> Result<u32, i32> {
    let full = crate::dosfile::ERROR_NO_FREE_STORE;
    ensure_list(heap, mem, dos).ok_or(full)?;
    let text = crate::dosdev::latin1_bytes(name);
    let entry = new_entry(heap, mem, &text, DLT_DIRECTORY as u32).ok_or(full)?;
    match to {
        AssignTo::Lock(lock) => {
            name_volume(heap, mem, dos, lock);
            set_first_lock(mem, entry, lock);
        }
        AssignTo::Path { path, late } => {
            if set_path(heap, mem, entry, path, late).is_none() {
                free_entry(heap, mem, entry);
                return Err(full);
            }
        }
    }
    Ok(entry)
}

/// Puts an assign on the list, where nothing has its name, in place of one of the
/// runtime's own.
pub(crate) fn list_assign(
    heap: &mut GuestHeap,
    mem: &mut dyn AddressSpace,
    dos: &mut DosState,
    entry: u32,
) {
    let name = entry_name(mem, entry);
    if let Some(vfs) = dos.vfs.as_mut() {
        vfs.remove_assign(&name);
    }
    put_on_list(mem, dos.dos_list, entry);
    is_on_list(heap, mem, dos, entry);
}

/// What the assign `entry`, new on the list, changes for the runtime's own: it
/// has the host directories of it, and an assign of its own to a path that goes
/// through the new one has to be on the list as well, to be found with the
/// packets that takes.
fn is_on_list(heap: &mut GuestHeap, mem: &mut dyn AddressSpace, dos: &mut DosState, entry: u32) {
    if is_assign(mem, entry) {
        share_assign(mem, dos, entry);
    }
    let name = entry_name(mem, entry);
    let paths = dos.vfs.as_ref().map(|vfs| vfs.path_assigns_to(&name));
    for (name, path, late) in paths.unwrap_or_default() {
        let path = crate::dosdev::latin1_bytes(&path);
        let to = AssignTo::Path { path: &path, late };
        let _ = add_assign(heap, mem, dos, &name, to);
    }
}

/// Tells [`crate::vfs`] which directories of the assign `entry` are on the
/// runtime's own volumes: what looks for a file without asking a handler
/// (`ENV:`, `DEVS:`) goes on finding them.
fn share_assign(mem: &dyn AddressSpace, dos: &mut DosState, entry: u32) {
    let name = entry_name(mem, entry);
    let own: Vec<String> = assigned_locks(mem, entry)
        .into_iter()
        .filter(|&lock| lock != 0)
        .filter_map(|lock| dos.name_from_lock(addr_from_bptr(lock)).ok())
        .collect();
    if let Some(vfs) = dos.vfs.as_mut() {
        if own.is_empty() {
            vfs.remove_assign(&name);
        } else {
            vfs.set_assign(&name, own);
        }
    }
}

/// Adds the directory of `lock` at the end of an assign to directories; `None`
/// if the guest heap is full.
pub(crate) fn add_assigned_lock(
    heap: &mut GuestHeap,
    mem: &mut dyn AddressSpace,
    dos: &mut DosState,
    entry: u32,
    lock: u32,
) -> Option<()> {
    append_lock(heap, mem, dos, entry, lock)?;
    share_assign(mem, dos, entry);
    Some(())
}

fn append_lock(
    heap: &mut GuestHeap,
    mem: &mut dyn AddressSpace,
    dos: &mut DosState,
    entry: u32,
    lock: u32,
) -> Option<()> {
    let node = alloc_vec(heap, mem, ASSIGN_LIST_SIZE)?;
    name_volume(heap, mem, dos, lock);
    mem.write_u32(node + AL_LOCK_OFFSET, lock);
    let last = more_dirs(mem, entry).last();
    mem.write_u32(last.unwrap_or(entry + DOL_LIST_OFFSET), node);
    Some(())
}

/// Takes the directory of `lock` out of an assign, which goes with its last one.
/// The lock is not freed.
pub(crate) fn remove_assigned_lock(
    heap: &mut GuestHeap,
    mem: &mut dyn AddressSpace,
    dos: &mut DosState,
    entry: u32,
    lock: u32,
) {
    let nodes: Vec<u32> = more_dirs(mem, entry).collect();
    // The node to free, and what pointed to it.
    let (node, from) = if assigned_lock(mem, entry) == lock {
        let Some(&next) = nodes.first() else {
            remove_assign(heap, mem, dos, entry);
            return;
        };
        let lock = mem.read_u32(next + AL_LOCK_OFFSET);
        set_first_lock(mem, entry, lock);
        (next, entry + DOL_LIST_OFFSET)
    } else {
        let at = nodes
            .iter()
            .position(|&node| mem.read_u32(node + AL_LOCK_OFFSET) == lock);
        let Some(at) = at else {
            return;
        };
        let from = match at {
            0 => entry + DOL_LIST_OFFSET,
            at => nodes[at - 1],
        };
        (nodes[at], from)
    };
    let next = mem.read_u32(node);
    mem.write_u32(from, next);
    let _ = heap.free(node - VEC_HEADER);
    share_assign(mem, dos, entry);
}

/// Makes a `DLT_LATE` assign one to the directory of `lock`, as its first use
/// does.
pub(crate) fn bind_assign(
    heap: &mut GuestHeap,
    mem: &mut dyn AddressSpace,
    dos: &mut DosState,
    entry: u32,
    lock: u32,
) {
    let path = mem.read_u32(entry + DOL_ASSIGNNAME_OFFSET);
    let _ = heap.free(path.wrapping_sub(VEC_HEADER));
    mem.write_u32(entry + DOL_ASSIGNNAME_OFFSET, 0);
    mem.write_u32(entry + DOL_TYPE_OFFSET, DLT_DIRECTORY as u32);
    name_volume(heap, mem, dos, lock);
    set_first_lock(mem, entry, lock);
    share_assign(mem, dos, entry);
}

/// Frees the memory of an assign that is not on the list, but not its locks.
fn free_entry(heap: &mut GuestHeap, mem: &dyn AddressSpace, entry: u32) {
    let mut blocks: Vec<u32> = more_dirs(mem, entry).collect();
    blocks.push(mem.read_u32(entry + DOL_ASSIGNNAME_OFFSET));
    blocks.push(addr_from_bptr(mem.read_u32(entry + DOL_NAME_OFFSET)));
    blocks.push(entry);
    for block in blocks.into_iter().filter(|&block| block != 0) {
        let _ = heap.free(block.wrapping_sub(VEC_HEADER));
    }
}

/// Takes an assign off the list and frees it, but not its locks.
pub(crate) fn remove_assign(
    heap: &mut GuestHeap,
    mem: &mut dyn AddressSpace,
    dos: &mut DosState,
    entry: u32,
) {
    if rem_dos_entry(mem, dos.dos_list, entry) {
        if let Some(vfs) = dos.vfs.as_mut() {
            vfs.remove_assign(&entry_name(mem, entry));
        }
        free_entry(heap, mem, entry);
    }
}

/// Whether anything on the list has this name, which `AssignLock` then refuses
/// (measured on Kickstart 3.1 and 3.2).
pub(crate) fn has_entry_named(mem: &dyn AddressSpace, dos: &DosState, name: &str) -> bool {
    entries(mem, dos.dos_list)
        .any(|addr| !is_shown(dos, addr) && entry_name(mem, addr).eq_ignore_ascii_case(name))
}

/// Whether an entry of `dol_Type` `kind` is one `flags` asks for.
fn type_matches(kind: u32, flags: u32) -> bool {
    match kind as i32 {
        DLT_VOLUME => flags & LDF_VOLUMES != 0,
        DLT_DEVICE => flags & LDF_DEVICES != 0,
        DLT_DIRECTORY | DLT_LATE | DLT_NONBINDING => flags & LDF_ASSIGNS != 0,
        _ => false,
    }
}

/// Core of `NextDosEntry`: walks forward from `dlist` (a header or entry
/// address), returning the first entry whose `dol_Type` matches `flags`,
/// or `0` at the end of the list.
fn next_dos_entry(mem: &dyn AddressSpace, dlist: u32, flags: u32) -> u32 {
    entries(mem, dlist)
        .find(|&addr| type_matches(mem.read_u32(addr.wrapping_add(DOL_TYPE_OFFSET)), flags))
        .unwrap_or(0)
}

/// Core of `FindDosEntry`: scans starting at (and *including*) `dlist`
/// itself -- measured on real Kickstart 3.1 (r40.68, Copperline): calling
/// it again with its own result returns that same entry, as the autodoc's
/// "Starts with the entry dlist" says (the autodoc's `while (dl =
/// FindDosEntry(dl, ...))` example would not terminate on a match), returning the first entry whose `dol_Type` matches `flags`
/// and, if `name` is `Some`, whose `dol_Name` case-insensitively equals
/// it -- `None` matches any name of a matching type. `0` at the end of
/// the list.
///
/// Measured on real Kickstart 3.1 (r40.68, Copperline): calling it again
/// with its own result returns that same entry, as the autodoc's "Starts
/// with the entry dlist" says (the autodoc's `while (dl = FindDosEntry(dl,
/// ...))` example would not terminate on a match).
fn find_dos_entry(
    mem: &dyn AddressSpace,
    list: u32,
    dlist: u32,
    name: Option<&str>,
    flags: u32,
) -> u32 {
    if dlist == 0 {
        return 0;
    }
    // The header is no entry, though its `dol_Type` (`di_Devices`, 0) reads
    // as DLT_DEVICE.
    std::iter::once(dlist)
        .filter(|&addr| addr != list)
        .chain(entries(mem, dlist))
        .find(|&addr| {
            type_matches(mem.read_u32(addr.wrapping_add(DOL_TYPE_OFFSET)), flags)
                && name.is_none_or(|name| entry_name(mem, addr).eq_ignore_ascii_case(name))
        })
        .unwrap_or(0)
}

/// The list for a caller about to lock it; `None`, with `D0` and `IoErr()`
/// set, if there is no memory for it. Real `LockDosList` cannot fail for that,
/// so there is no real error code (issue #362).
fn list_or_no_memory<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Option<u32> {
    let list = ensure_list(ctx.heap, ctx.mem, ctx.dos);
    if list.is_none() {
        ctx.dos.set_io_err(crate::dosfile::ERROR_NO_FREE_STORE);
        ctx.cpu.set_data_register(DataRegister(0), 0);
    }
    list
}

/// Takes the list's semaphore for the call `name`, waiting if need be;
/// `false` if the caller must return and is entered again.
fn obtain<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
    list: u32,
    shared: bool,
    name: &str,
) -> Result<bool, DispatchError> {
    match obtain_or_block(ctx, semaphore(list), shared, None) {
        Ok(obtained) => Ok(obtained == Obtained::Yes),
        Err(DispatchError::HandlerFailed { message, .. }) => Err(DispatchError::HandlerFailed {
            library: "dos.library".to_string(),
            lvo: crate::dospipe::dos_lvo(name),
            handler_name: name.to_string(),
            message: format!("{name}: the device list is locked: {message}"),
        }),
        Err(other) => Err(other),
    }
}

/// Gives up one level of the list's semaphore; whether the caller had it.
fn release<C: Cpu>(ctx: &mut HandlerContext<'_, C>, list: u32) -> bool {
    crate::execsem::release_and_hand_over(
        ctx.mem,
        ctx.heap,
        ctx.tasks,
        semaphore(list),
        ctx.current_task,
    )
    .is_ok()
}

/// [`show_assigns`] for a caller that has just locked the list with `flags`,
/// unless someone, itself included, may be going through it already.
fn show_if_asked<C: Cpu>(ctx: &mut HandlerContext<'_, C>, list: u32, flags: u32) {
    if flags & LDF_ASSIGNS != 0 && crate::execsem::nest_count(ctx.mem, semaphore(list)) == 1 {
        show_assigns(ctx.heap, ctx.mem, ctx.dos);
    }
}

/// `LockDosList` (`D1` = flags). `D0` = an opaque `struct DosList *`
/// handle, valid for `NextDosEntry`; NULL without `LDF_READ` or `LDF_WRITE`.
/// See the module docs' "Locking" section.
fn lock_dos_list_handler<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    let flags = ctx.cpu.data_register(DataRegister(1));
    if flags & (LDF_READ | LDF_WRITE) == 0 {
        ctx.cpu.set_data_register(DataRegister(0), 0);
        return Ok(());
    }
    let Some(list) = list_or_no_memory(ctx) else {
        return Ok(());
    };
    if obtain(ctx, list, flags & LDF_WRITE == 0, "LockDosList")? {
        crate::exectask::forbid(ctx);
        show_if_asked(ctx, list, flags);
        ctx.cpu.set_data_register(DataRegister(0), list);
    }
    Ok(())
}

/// `AttemptLockDosList` (`D1` = flags): as `LockDosList`, but `D0` = NULL if
/// anyone has the list. `IoErr()` is left alone.
fn attempt_lock_dos_list_handler<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    let flags = ctx.cpu.data_register(DataRegister(1));
    if flags & (LDF_READ | LDF_WRITE) == 0 {
        ctx.cpu.set_data_register(DataRegister(0), 0);
        return Ok(());
    }
    let Some(list) = list_or_no_memory(ctx) else {
        return Ok(());
    };
    let task = ctx.current_task;
    let locked = obtain_semaphore_impl(ctx.mem, semaphore(list), task, task).is_ok();
    if locked {
        crate::exectask::forbid(ctx);
        show_if_asked(ctx, list, flags);
    }
    ctx.cpu
        .set_data_register(DataRegister(0), if locked { list } else { 0 });
    Ok(())
}

/// `MakeDosEntry` (`D1` = name `CString*`, `D2` = type). `D0` = a `DosList`
/// with that type and name and all else 0, or NULL with
/// `ERROR_NO_FREE_STORE`.
fn make_dos_entry_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let name = crate::guestmem::read_c_string(ctx.mem, ctx.cpu.data_register(DataRegister(1)));
    let kind = ctx.cpu.data_register(DataRegister(2));
    let entry = new_entry(ctx.heap, ctx.mem, &name, kind);
    match entry {
        Some(entry) => {
            let name_addr = addr_from_bptr(ctx.mem.read_u32(entry + DOL_NAME_OFFSET));
            for addr in [entry, name_addr] {
                crate::execmem::poison_allocation_edges(ctx, addr - VEC_HEADER, false);
            }
        }
        None => {
            ctx.dos.set_io_err(crate::dosfile::ERROR_NO_FREE_STORE);
        }
    }
    ctx.cpu
        .set_data_register(DataRegister(0), entry.unwrap_or(0));
    Ok(())
}

/// `FreeDosEntry` (`D1` = the entry). No return value. Frees the `DosList` and
/// its name, nothing else. An entry still on the list, or one that
/// `MakeDosEntry` did not make, is a guest bug that would corrupt a real
/// system's memory, and stops the run.
fn free_dos_entry_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let entry = ctx.cpu.data_register(DataRegister(1));
    if entry == 0 {
        return Ok(());
    }
    let fail = |message: &str| DispatchError::HandlerFailed {
        library: "dos.library".to_string(),
        lvo: crate::dospipe::dos_lvo("FreeDosEntry"),
        handler_name: "FreeDosEntry".to_string(),
        message: format!("FreeDosEntry({entry:#010x}): {message}"),
    };
    if ctx.dos.dos_list != 0 && entries(ctx.mem, ctx.dos.dos_list).any(|addr| addr == entry) {
        return Err(fail("the entry is still on the device list"));
    }
    if ctx.dos.volume_nodes.values().any(|&node| node == entry) {
        return Err(fail(
            "the entry belongs to a volume of volamos's, not to the program",
        ));
    }
    if ctx
        .heap
        .size_of_live_alloc(entry.wrapping_sub(VEC_HEADER))
        .is_none()
    {
        return Err(fail(
            "not an entry MakeDosEntry made, or one that was freed already",
        ));
    }
    let name = addr_from_bptr(ctx.mem.read_u32(entry + DOL_NAME_OFFSET));
    // A name the guest freed and cleared itself is no matter, as on a real
    // Kickstart.
    if name != 0
        && ctx
            .heap
            .size_of_live_alloc(name.wrapping_sub(VEC_HEADER))
            .is_none()
    {
        return Err(fail("its dol_Name is not an AllocVec block"));
    }
    for addr in [name, entry].into_iter().filter(|&addr| addr != 0) {
        crate::execmem::poison_freed_block(ctx, addr - VEC_HEADER);
        ctx.heap
            .free(addr - VEC_HEADER)
            .map_err(|e| fail(&e.to_string()))?;
    }
    Ok(())
}

/// `AddDosEntry` (`D1` = the entry). `D0` = whether it was added, `IoErr()`
/// saying why not; see [`add_dos_entry`]. It locks the list for writing
/// itself.
fn add_dos_entry_handler<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    let entry = ctx.cpu.data_register(DataRegister(1));
    if entry == 0 {
        ctx.cpu.set_data_register(DataRegister(0), 0);
        return Ok(());
    }
    let Some(list) = list_or_no_memory(ctx) else {
        return Ok(());
    };
    if !obtain(ctx, list, false, "AddDosEntry")? {
        return Ok(());
    }
    let added = add_dos_entry(ctx.mem, ctx.dos, entry);
    if added.is_ok() && is_any_assign(ctx.mem, entry) {
        is_on_list(ctx.heap, ctx.mem, ctx.dos, entry);
    }
    release(ctx, list);
    if let Err(code) = added {
        ctx.dos.set_io_err(code);
    }
    ctx.cpu
        .set_data_register(DataRegister(0), if added.is_ok() { DOSTRUE } else { 0 });
    Ok(())
}

/// `RemDosEntry` (`D1` = the entry). `D0` = whether it was on the list;
/// `IoErr()` is left alone. The caller has to have the list locked, which is
/// not checked. An entry whose handler is being started stays until it has
/// answered, as measured on Kickstart 3.1 and 3.2.
fn rem_dos_entry_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let entry = ctx.cpu.data_register(DataRegister(1));
    let Some(list) = list_or_no_memory(ctx) else {
        return Ok(());
    };
    if !crate::doshandler::wait_for_start(ctx, entry, "RemDosEntry")? {
        return Ok(());
    }
    let removed = rem_dos_entry(ctx.mem, list, entry);
    // The entry and its locks are the program's now, as on a real system.
    if removed && is_any_assign(ctx.mem, entry) {
        ctx.dos.shown_assigns.retain(|shown| shown.entry != entry);
        if let Some(vfs) = ctx.dos.vfs.as_mut() {
            vfs.remove_assign(&entry_name(ctx.mem, entry));
        }
    }
    ctx.cpu
        .set_data_register(DataRegister(0), if removed { DOSTRUE } else { 0 });
    Ok(())
}

/// `NextDosEntry` (`D1` = previous `DosList*`/handle, `D2` = flags).
/// `D0` = the next entry whose `dol_Type` matches `flags`, or `0` at the
/// end of the list.
fn next_dos_entry_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let dlist = ctx.cpu.data_register(DataRegister(1));
    let flags = ctx.cpu.data_register(DataRegister(2));
    let result = next_dos_entry(ctx.mem, dlist, flags);
    ctx.cpu.set_data_register(DataRegister(0), result);
    Ok(())
}

/// `FindDosEntry` (`D1` = `DosList*`/handle, `D2` = name `CString*` or
/// `0`, `D3` = flags). `D0` = the matching entry, or `0`.
fn find_dos_entry_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let dlist = ctx.cpu.data_register(DataRegister(1));
    let name_ptr = ctx.cpu.data_register(DataRegister(2));
    let flags = ctx.cpu.data_register(DataRegister(3));
    let name = if name_ptr == 0 {
        None
    } else {
        Some(guest_name(&crate::guestmem::read_c_string(
            ctx.mem, name_ptr,
        )))
    };
    let result = find_dos_entry(ctx.mem, ctx.dos.dos_list, dlist, name.as_deref(), flags);
    ctx.cpu.set_data_register(DataRegister(0), result);
    Ok(())
}

/// `UnLockDosList` (`D1` = flags, unused: one lock covers the whole list).
/// No return value.
fn unlock_dos_list_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let list = ctx.dos.dos_list;
    if list != 0 && release(ctx, list) {
        crate::exectask::permit(ctx);
    }
    Ok(())
}

/// `AddBuffers` (`D1` = filesystem name `CString*`, ignored -- one
/// host-backed VFS, no per-device caches; `D2` = buffer delta, may be
/// negative). Pretends to succeed: there is no real cache to size, but
/// the call's guest-visible contract is fully honorable -- `D0` =
/// `DOSTRUE`, `IoErr()` = the (tracked, adjusted) buffer count, exactly
/// the V36+ Autodoc's documented success outcome ("If it succeeds, the
/// number of current buffers is returned in IoErr()"). A guest doing
/// add-then-restore bookkeeping (the real `DiskSpeed` benchmark's
/// pattern, which is what surfaced this gap) sees consistent, stable
/// numbers. The count never drops below 1 -- a real filesystem keeps a
/// minimum working set regardless of how negative the delta goes.
fn add_buffers_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    if crate::dosfilepkt::add_buffers(ctx)? {
        return Ok(());
    }
    let delta = ctx.cpu.data_register(DataRegister(2)) as i32;
    let count = ctx.dos.fs_buffers.saturating_add(delta).max(1);
    ctx.dos.fs_buffers = count;
    ctx.dos.set_io_err(count);
    ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF); // DOSTRUE
    Ok(())
}

/// Registers this module's calls onto [`DOS_LIBRARY_BASE`], looked up by name
/// through [`DOS_LVOS`]. Called from [`crate::dispatch::Runtime::new`]
/// alongside the other `dos.library` registrations.
pub fn register_dosdevlist_handlers<C: Cpu + 'static>(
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
    reg!("LockDosList", lock_dos_list_handler::<C>);
    reg!("AttemptLockDosList", attempt_lock_dos_list_handler::<C>);
    reg!("UnLockDosList", unlock_dos_list_handler::<C>);
    reg!("NextDosEntry", next_dos_entry_handler::<C>);
    reg!("FindDosEntry", find_dos_entry_handler::<C>);
    reg!("MakeDosEntry", make_dos_entry_handler::<C>);
    reg!("FreeDosEntry", free_dos_entry_handler::<C>);
    reg!("AddDosEntry", add_dos_entry_handler::<C>);
    reg!("RemDosEntry", rem_dos_entry_handler::<C>);
    reg!("AddBuffers", add_buffers_handler::<C>);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dosfile::DosState;
    use crate::guestmem::{GuestHeap, read_bstr};
    use crate::memory::{AddressSpace, FlatMemory};
    use crate::vfs::{Vfs, VfsConfig};
    use std::path::PathBuf;

    fn setup(volumes: &[&str]) -> (GuestHeap, FlatMemory, DosState) {
        let heap = GuestHeap::new(0x1000, 0x1_0000);
        let mem = FlatMemory::new(0x2_0000);
        let vfs = Vfs::new(VfsConfig {
            volumes: volumes
                .iter()
                .map(|v| (v.to_string(), PathBuf::from("/tmp")))
                .collect(),
            assigns: vec![],
            auto_assign_root: None,
            cwd: format!("{}:", volumes[0]),
            ..Default::default()
        })
        .expect("build vfs");
        (heap, mem, DosState::new(Some(vfs)))
    }

    #[test]
    fn a_volume_node_keeps_the_volumes_own_spelling_whatever_it_is_asked_as() {
        let (mut heap, mut mem, mut dos) = setup(&["Work"]);
        let node = volume_node(&mut heap, &mut mem, &mut dos, "WORK");
        assert_ne!(node, 0);
        let name = addr_from_bptr(mem.read_u32(node + DOL_NAME_OFFSET));
        assert_eq!(read_bstr(&mem, name), b"Work");
        assert_eq!(volume_node(&mut heap, &mut mem, &mut dos, "work"), node);
    }

    #[test]
    fn the_list_has_one_entry_per_volume_with_bstr_names() {
        let (mut heap, mut mem, mut dos) = setup(&["SYS", "WORK"]);

        let header = ensure_list(&mut heap, &mut mem, &mut dos).unwrap();
        assert_ne!(header, 0);

        let first = next_dos_entry(&mem, header, LDF_VOLUMES);
        assert_ne!(first, 0);
        assert_eq!(mem.read_u32(first + DOL_TYPE_OFFSET), DLT_VOLUME as u32);
        let name_bptr = mem.read_u32(first + DOL_NAME_OFFSET);
        let name_addr = addr_from_bptr(name_bptr);
        let name = read_bstr(&mem, name_addr);
        assert_eq!(name, b"SYS");
        // NUL courtesy byte right after the BSTR data (per the RKRM).
        assert_eq!(mem.read_u8(name_addr + 1 + name.len() as u32), 0);

        let second = next_dos_entry(&mem, first, LDF_VOLUMES);
        assert_ne!(second, 0);
        let second_name = read_bstr(&mem, addr_from_bptr(mem.read_u32(second + DOL_NAME_OFFSET)));
        assert_eq!(second_name, b"WORK");

        assert_eq!(next_dos_entry(&mem, second, LDF_VOLUMES), 0, "end of list");
    }

    #[test]
    fn a_volume_mounted_from_a_disk_image_is_on_the_list_with_its_own_task_and_info() {
        let (mut heap, mut mem, mut dos) = setup(&["SYS"]);
        let disk = crate::diskimage::MemBlockDevice::from_bytes(
            crate::ffsvol::tests::build_test_volume(),
            false,
        );
        let vol = crate::ffsvol::FfsVolume::open(
            std::rc::Rc::new(std::cell::RefCell::new(disk)),
            false,
            None,
        )
        .unwrap();
        dos.mount_device_volume("DH0", std::rc::Rc::new(std::cell::RefCell::new(vol)))
            .unwrap();

        let header = ensure_list(&mut heap, &mut mem, &mut dos).unwrap();
        let sys = next_dos_entry(&mem, header, LDF_VOLUMES);
        let dh0 = next_dos_entry(&mem, sys, LDF_VOLUMES);
        assert_ne!(dh0, 0, "the image's volume follows the host ones");
        assert_eq!(
            read_bstr(&mem, addr_from_bptr(mem.read_u32(dh0 + DOL_NAME_OFFSET))),
            b"DH0"
        );
        assert_eq!(next_dos_entry(&mem, dh0, LDF_VOLUMES), 0);

        // Its dol_Task names it, so a DoPkt(ACTION_DISK_INFO) to it reaches
        // the filesystem (`volume_for_task_id` is how DoPkt finds the volume).
        let task = mem.read_u32(dh0 + DOL_TASK_OFFSET);
        let name = volume_for_task_id(&dos, task).expect("a task id for DH0");
        dos.dev_info_named(&mut heap, &mut mem, &name, 0x1_8000)
            .expect("DH0 is a device volume")
            .unwrap();
        assert_eq!(mem.read_u32(0x1_8000 + 12), 2000, "id_NumBlocks");
        let node = addr_from_bptr(mem.read_u32(0x1_8000 + 28));
        assert_eq!(
            read_bstr(&mem, addr_from_bptr(mem.read_u32(node + DOL_NAME_OFFSET))),
            b"DH0",
            "id_VolumeNode names the volume"
        );
    }

    #[test]
    fn next_dos_entry_filters_by_type_flags() {
        let (mut heap, mut mem, mut dos) = setup(&["SYS"]);
        let header = ensure_list(&mut heap, &mut mem, &mut dos).unwrap();
        // Real volumes exist, but asking for devices only should yield
        // nothing -- see the module docs' "volumes only" scope note.
        assert_eq!(next_dos_entry(&mem, header, LDF_DEVICES), 0);
        assert_ne!(next_dos_entry(&mem, header, LDF_VOLUMES), 0);
    }

    #[test]
    fn find_dos_entry_matches_by_name_case_insensitively() {
        let (mut heap, mut mem, mut dos) = setup(&["SYS", "WORK"]);
        let header = ensure_list(&mut heap, &mut mem, &mut dos).unwrap();

        let found = find_dos_entry(&mem, dos.dos_list, header, Some("work"), LDF_VOLUMES);
        assert_ne!(found, 0);
        let name = read_bstr(&mem, addr_from_bptr(mem.read_u32(found + DOL_NAME_OFFSET)));
        assert_eq!(name, b"WORK");
    }

    #[test]
    fn find_dos_entry_with_no_name_matches_the_first_of_the_type() {
        let (mut heap, mut mem, mut dos) = setup(&["SYS", "WORK"]);
        let header = ensure_list(&mut heap, &mut mem, &mut dos).unwrap();
        let found = find_dos_entry(&mem, dos.dos_list, header, None, LDF_VOLUMES);
        assert_eq!(found, next_dos_entry(&mem, header, LDF_VOLUMES));
    }

    #[test]
    fn find_dos_entry_never_matches_the_private_header_node() {
        let (mut heap, mut mem, mut dos) = setup(&["SYS"]);
        let header = ensure_list(&mut heap, &mut mem, &mut dos).unwrap();
        // Where an entry has its dol_Type the header has a 0, as DLT_DEVICE
        // is, but it must not
        // spuriously match a DEVICES-flagged, name-less search.
        assert_eq!(
            find_dos_entry(&mem, dos.dos_list, header, None, LDF_DEVICES),
            0
        );
    }

    #[test]
    fn find_dos_entry_missing_name_returns_zero() {
        let (mut heap, mut mem, mut dos) = setup(&["SYS"]);
        let header = ensure_list(&mut heap, &mut mem, &mut dos).unwrap();
        assert_eq!(
            find_dos_entry(&mem, dos.dos_list, header, Some("NOPE"), LDF_VOLUMES),
            0
        );
    }

    #[test]
    fn the_list_is_one_list_for_the_whole_run() {
        let (mut heap, mut mem, mut dos) = setup(&["SYS", "WORK"]);
        let node = volume_node(&mut heap, &mut mem, &mut dos, "work");
        let list = ensure_list(&mut heap, &mut mem, &mut dos).unwrap();
        let free = heap.total_free();
        assert_eq!(ensure_list(&mut heap, &mut mem, &mut dos), Some(list));
        assert_eq!(heap.total_free(), free);
        assert_eq!(
            find_dos_entry(&mem, dos.dos_list, list, Some("WORK"), LDF_VOLUMES),
            node,
            "id_VolumeNode is the entry on the list"
        );
        // A volume the guest took off is not put back.
        assert!(rem_dos_entry(&mut mem, list, node));
        ensure_list(&mut heap, &mut mem, &mut dos).unwrap();
        assert_eq!(
            find_dos_entry(&mem, dos.dos_list, list, Some("WORK"), LDF_VOLUMES),
            0
        );
        assert!(!rem_dos_entry(&mut mem, list, node));
        assert!(
            !rem_dos_entry(&mut mem, list, 0),
            "NULL is not the end of the list"
        );
    }

    #[test]
    fn an_accented_volume_name_is_found_in_utf8_and_latin1() {
        let (mut heap, mut mem, mut dos) = setup(&["B\u{fc}ro"]);
        let list = ensure_list(&mut heap, &mut mem, &mut dos).unwrap();
        let latin1 = b"B\xfcro";
        for bytes in ["B\u{fc}ro".as_bytes(), latin1] {
            let name = guest_name(bytes);
            assert_ne!(
                find_dos_entry(&mem, dos.dos_list, list, Some(&name), LDF_VOLUMES),
                0
            );
        }
        let device = new_entry(&mut heap, &mut mem, latin1, DLT_DEVICE as u32).unwrap();
        assert_eq!(
            add_dos_entry(&mut mem, &dos, device),
            Err(crate::dosfile::ERROR_OBJECT_EXISTS)
        );
    }

    #[test]
    fn a_name_of_the_runtimes_own_is_taken_for_a_new_entry() {
        let (mut heap, mut mem, mut dos) = setup(&["SYS"]);
        dos.vfs
            .as_mut()
            .unwrap()
            .set_assign("LIBS", vec!["SYS:".to_string()]);
        ensure_list(&mut heap, &mut mem, &mut dos).unwrap();
        for name in [&b"sys"[..], b"libs"] {
            let device = new_entry(&mut heap, &mut mem, name, DLT_DEVICE as u32).unwrap();
            assert_eq!(
                add_dos_entry(&mut mem, &dos, device),
                Err(crate::dosfile::ERROR_OBJECT_EXISTS)
            );
        }
    }

    #[test]
    fn a_list_that_does_not_fit_the_heap_is_none_not_a_panic_362() {
        let mut mem = FlatMemory::new(0x2_0000);
        let mut heap = GuestHeap::new(0x1000, 0x80); // room for ~one entry
        let vfs = Vfs::new(VfsConfig {
            volumes: ["A", "B", "C"]
                .iter()
                .map(|v| (v.to_string(), PathBuf::from("/tmp")))
                .collect(),
            cwd: "A:".to_string(),
            ..Default::default()
        })
        .unwrap();
        let mut dos = DosState::new(Some(vfs));
        assert_eq!(ensure_list(&mut heap, &mut mem, &mut dos), None);
    }

    // --- End-to-end: real A-line trap dispatch ---

    use crate::backend::{M68kCpu, TRAP_TABLE_END};
    use crate::dispatch::{Runtime, StartConfig};

    fn move_imm_to_d(n: u16) -> u16 {
        0x203C | (n << 9)
    }
    fn jsr_disp16(an: u16) -> u16 {
        0x4EA8 | an
    }
    const RTS: u16 = 0x4E75;
    const MOVE_L_D0_D1: u16 = 0x2200;

    fn push_move_imm_to_d(words: &mut Vec<u16>, dn: u16, imm: u32) {
        words.push(move_imm_to_d(dn));
        words.push((imm >> 16) as u16);
        words.push(imm as u16);
    }
    fn push_jsr(words: &mut Vec<u16>, an: u16, disp: i32) {
        words.push(jsr_disp16(an));
        words.push(disp as u16);
    }
    fn load_words(mem: &mut FlatMemory, addr: u32, words: &[u16]) {
        let mut offset = addr;
        for &w in words {
            mem.write_u16(offset, w);
            offset += 2;
        }
    }

    #[test]
    fn end_to_end_lock_next_dos_entry_walks_a_real_volume() {
        // LockDosList(LDF_VOLUMES) -> D0 = header
        // D1 = D0 (header); D2 = LDF_VOLUMES
        // NextDosEntry(header, LDF_VOLUMES) -> D0 = first entry addr
        let mut words = Vec::new();
        push_move_imm_to_d(&mut words, 1, LDF_VOLUMES | LDF_READ);
        push_jsr(&mut words, 6, -654); // LockDosList(a6)
        words.push(MOVE_L_D0_D1); // D1 = header
        push_move_imm_to_d(&mut words, 2, LDF_VOLUMES);
        push_jsr(&mut words, 6, -690); // NextDosEntry(a6)
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, &words);

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: TRAP_TABLE_END + (words.len() as u32) * 2 + 0x100,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let vfs = Vfs::new(VfsConfig {
            volumes: vec![("SYS".to_string(), PathBuf::from("/tmp"))],
            assigns: vec![],
            auto_assign_root: None,
            cwd: "SYS:".to_string(),
            ..Default::default()
        })
        .expect("build vfs");
        rt.set_vfs(vfs);

        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_ne!(code, 0, "should have found the SYS: entry");

        let entry_addr = code as u32;
        assert_eq!(
            rt.memory().read_u32(entry_addr + DOL_TYPE_OFFSET),
            DLT_VOLUME as u32
        );
        let name_bptr = rt.memory().read_u32(entry_addr + DOL_NAME_OFFSET);
        assert_eq!(read_bstr(rt.memory(), addr_from_bptr(name_bptr)), b"SYS");
    }

    #[test]
    fn end_to_end_find_dos_entry_locates_a_volume_by_name() {
        // LockDosList(LDF_VOLUMES) -> D0 = header
        // D1 = D0 (header); D2 = name ptr; D3 = LDF_VOLUMES
        // FindDosEntry(header, "WORK", LDF_VOLUMES) -> D0 = entry addr
        let mut words = Vec::new();
        push_move_imm_to_d(&mut words, 1, LDF_VOLUMES | LDF_READ);
        push_jsr(&mut words, 6, -654); // LockDosList(a6)
        words.push(MOVE_L_D0_D1); // D1 = header
        let name_idx = words.len();
        push_move_imm_to_d(&mut words, 2, 0); // D2 = name ptr (patched)
        push_move_imm_to_d(&mut words, 3, LDF_VOLUMES);
        push_jsr(&mut words, 6, -684); // FindDosEntry(a6)
        words.push(RTS);

        let name = b"WORK\0";
        let name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        words[name_idx + 1] = (name_addr >> 16) as u16;
        words[name_idx + 2] = name_addr as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        crate::guestmem::write_c_string(&mut mem, name_addr, name);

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
        let vfs = Vfs::new(VfsConfig {
            volumes: vec![
                ("SYS".to_string(), PathBuf::from("/tmp")),
                ("WORK".to_string(), PathBuf::from("/tmp")),
            ],
            assigns: vec![],
            auto_assign_root: None,
            cwd: "SYS:".to_string(),
            ..Default::default()
        })
        .expect("build vfs");
        rt.set_vfs(vfs);

        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_ne!(code, 0, "should have found the WORK: entry");

        let entry_addr = code as u32;
        let name_bptr = rt.memory().read_u32(entry_addr + DOL_NAME_OFFSET);
        assert_eq!(read_bstr(rt.memory(), addr_from_bptr(name_bptr)), b"WORK");
    }

    #[test]
    fn walks_over_a_cyclic_dos_list_terminate_362() {
        let mut mem = FlatMemory::new(0x1000);
        // One non-matching node whose dol_Next points at itself.
        let node = 0x100u32;
        mem.write_u32(node + DOL_TYPE_OFFSET, DLT_PRIVATE as u32);
        mem.write_u32(node + DOL_NEXT_OFFSET, bptr_from_addr(node));
        assert_eq!(next_dos_entry(&mem, node, LDF_VOLUMES), 0);
        assert_eq!(find_dos_entry(&mem, 0, node, Some("X"), LDF_VOLUMES), 0);
    }

    #[test]
    fn find_dos_entry_starts_with_the_entry_it_is_given_362() {
        // Measured on real Kickstart 3.1: FindDosEntry(entry, same name)
        // returns `entry` itself, however many times it is called.
        let (mut heap, mut mem, mut dos) = setup(&["SYS", "WORK"]);
        let header = ensure_list(&mut heap, &mut mem, &mut dos).unwrap();
        let first = find_dos_entry(&mem, dos.dos_list, header, Some("SYS"), LDF_VOLUMES);
        assert_ne!(first, 0);
        assert_eq!(
            find_dos_entry(&mem, dos.dos_list, first, Some("SYS"), LDF_VOLUMES),
            first
        );
    }

    #[test]
    fn the_list_is_where_a_program_that_makes_no_call_looks_for_it_115() {
        let (mut heap, mut mem, mut dos) = setup(&["SYS", "WORK"]);
        init_root_node(&mut mem, [17000, 60, 50]);
        let handle = ensure_list(&mut heap, &mut mem, &mut dos).unwrap();
        assert_eq!(mem.read_u32(DOS_ROOT_NODE + RN_TIME_OFFSET), 17000);

        let info = addr_from_bptr(mem.read_u32(DOS_ROOT_NODE + RN_INFO_OFFSET));
        let first = addr_from_bptr(mem.read_u32(info + DEV_INFO_OFFSET));
        assert_eq!(first, next_dos_entry(&mem, handle, LDF_VOLUMES));
        assert_eq!(entry_name(&mem, first), "SYS");

        // As FastFileSystem does: a node of its own, linked in at the head.
        let node = new_entry(&mut heap, &mut mem, b"Disk", DLT_VOLUME as u32).unwrap();
        mem.write_u32(node, bptr_from_addr(first));
        mem.write_u32(info + DEV_INFO_OFFSET, bptr_from_addr(node));
        let list = dos.dos_list;
        assert_eq!(
            find_dos_entry(&mem, list, handle, Some("disk"), LDF_VOLUMES),
            node
        );
        assert_eq!(entry_for_path(&mem, &dos, "DISK"), Some(node));
    }
}
