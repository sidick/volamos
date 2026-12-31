//! The file calls on a volume that a handler process serves (issue #115):
//! `Lock`, `Open`, `Examine` and the rest, as packets.
//!
//! `dos.library` keeps nothing of its own about such a volume. A lock is a
//! `struct FileLock` the handler made, whose `fl_Task` is the handler's port;
//! an open file is a `struct FileHandle` that DOS made and the handler wrote
//! `fh_Arg1` of, with the port in `fh_Type`. So each call here asks whether its
//! name ([`crate::doshandler::device_proc`]), lock ([`lock_port`]) or handle
//! ([`crate::dosguest::handler_port`]) is a handler's, and is left to the
//! runtime's own volumes if not: the functions here return `false` then, and
//! the caller goes on. `true` means that the call has been dealt with, which
//! includes the task being parked until the handler answers, when the call is
//! entered again from the start ([`crate::dosguest`]).
//!
//! # What is sent
//!
//! Measured on Kickstart 3.1 and 3.2 with `fixtures/packetcalls`, whose output
//! the tests expect:
//!
//! - The name goes in the packet whole, device and all (`HTDEV:dir/a`), with
//!   the lock it is relative to: 0 for a device or volume, the assign's for an
//!   assign, the current directory's for a name without a colon, and 0 for one
//!   that starts with it, which goes to the current directory's handler.
//! - `IoErr()` is `dp_Res2` whether the call worked or not, except that
//!   `UnLock()` never touches it and `Close()` only if it fails.
//! - `Read()` and `Write()` give the handler the caller's own buffer.
//! - `SameLock()` asks the handler only about two different locks on one volume.
//!   `Rename()` from one handler to another is error 215 with no packet, and so
//!   is a rename to or from a volume of the runtime's own.
//! - `Examine()` and the like turn the two strings of the `FileInfoBlock` from
//!   BSTRs, which a handler writes, into the C strings the caller gets.
//! - A failed `Close()` leaves the handle open (*AmigaDOS Manual*, `Close()`).
//!
//! # Limits
//!
//! - The buffered calls (`FGetC`, `FRead`, `FGets`) read a byte at a time, a
//!   packet each: slow, with the same bytes in the end.
//! - A soft link is not followed: the call fails with the handler's
//!   `ERROR_IS_SOFT_LINK` (233).
//! - Calls that are not here (`NameFromLock`, `MatchFirst`, `ExAll`, `Info`,
//!   `LoadSeg` and others) know nothing of handlers, and fail. While the current
//!   directory is a handler's, [`HANDLER_CWD`] sees to it that a relative name
//!   given to one of them is not looked up in the directory before.

use crate::cpu::{Cpu, DataRegister};
use crate::dispatch::{DispatchError, HandlerContext};
use crate::dosfile::{DOSFALSE, DOSTRUE, DosState, MODE_NEWFILE, MODE_OLDFILE, MODE_READWRITE};
use crate::dosguest::{Reply, Transfer, exchange, handler_port, is_guest_port, post};
use crate::doslock::{LOCK_DIFFERENT, LOCK_SAME, LOCK_SAME_VOLUME};
use crate::dospipe::{Outcome, dos_lvo};
use crate::guestmem::{addr_from_bptr, bptr_from_addr, read_c_string};
use crate::memory::AddressSpace;

/// The current directory of the runtime's own volumes while the process's is a
/// handler's: a name no volume can have, so that nothing is found there.
pub(crate) const HANDLER_CWD: &str = "\u{1}handler:";

/// Packet types (`<dos/dosextens.h>`).
const ACTION_LOCATE_OBJECT: u32 = 8;
const ACTION_FREE_LOCK: u32 = 15;
const ACTION_DELETE_OBJECT: u32 = 16;
const ACTION_RENAME_OBJECT: u32 = 17;
const ACTION_COPY_DIR: u32 = 19;
const ACTION_SET_PROTECT: u32 = 21;
const ACTION_CREATE_DIR: u32 = 22;
const ACTION_EXAMINE_OBJECT: u32 = 23;
const ACTION_EXAMINE_NEXT: u32 = 24;
const ACTION_SET_COMMENT: u32 = 28;
const ACTION_PARENT: u32 = 29;
const ACTION_SET_DATE: u32 = 34;
const ACTION_SAME_LOCK: u32 = 40;
const ACTION_READ: u32 = 82;
const ACTION_WRITE: u32 = 87;
const ACTION_END: u32 = 1007;
const ACTION_SEEK: u32 = 1008;
const ACTION_SET_FILE_SIZE: u32 = 1022;
const ACTION_FH_FROM_LOCK: u32 = 1026;
const ACTION_IS_FILESYSTEM: u32 = 1027;
const ACTION_CHANGE_MODE: u32 = 1028;
const ACTION_COPY_DIR_FH: u32 = 1030;
const ACTION_PARENT_FH: u32 = 1031;
const ACTION_EXAMINE_FH: u32 = 1034;
const ACTION_SET_OWNER: u32 = 1036;

/// `struct FileLock` (`<dos/dosextens.h>`).
const FL_TASK: u32 = 12;
const FL_VOLUME: u32 = 16;
const FILE_LOCK_SIZE: u32 = 20;

/// `struct FileHandle`.
const FH_TYPE: u32 = 8;
const FH_ARG1: u32 = 36;
const FILE_HANDLE_SIZE: u32 = 44;

/// `fib_FileName` and `fib_Comment`, with their sizes.
const FIB_STRINGS: [(u32, u32); 2] = [(8, 108), (144, 80)];

/// The longest name a BSTR holds.
const MAX_NAME: usize = 255;

/// Whose a call is, and what came of asking.
enum Answer {
    /// The runtime's own volumes'.
    Host,
    /// The task is parked: return, and the call is entered again.
    Parked,
    Failed(i32),
    Reply(Reply),
}

/// Where a name is ([`place`]).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Place {
    port: u32,
    /// The lock it is relative to, a BPTR.
    lock: u32,
}

enum Placed {
    Host,
    Parked,
    Failed(i32),
    At(Place),
}

/// The port of the handler that made the lock at the BPTR `lock`; `None` if it
/// is 0 or one of the runtime's own.
pub(crate) fn lock_port(dos: &DosState, mem: &dyn AddressSpace, lock: u32) -> Option<u32> {
    let addr = addr_from_bptr(lock);
    if addr == 0
        || dos.locks.contains_key(&addr)
        || dos.is_device_lock(addr)
        || !mem.is_mapped(addr, FILE_LOCK_SIZE)
    {
        return None;
    }
    let port = mem.read_u32(addr + FL_TASK);
    (!crate::dospkt::is_host_port(dos, port) && is_guest_port(mem, port)).then_some(port)
}

/// The volume a handler's lock is on, `fl_Volume` as an address.
pub(crate) fn lock_volume(mem: &dyn AddressSpace, lock: u32) -> u32 {
    addr_from_bptr(mem.read_u32(addr_from_bptr(lock) + FL_VOLUME))
}

/// Whether the call being entered is one that has sent its packet: nothing is
/// looked up again then, since the lock may be gone and the name's handler
/// ended. (A startup packet is [`crate::doshandler`]'s.)
fn in_flight<C: Cpu>(ctx: &HandlerContext<'_, C>) -> bool {
    ctx.dos.guest_io.waiting(ctx.current_task) && !ctx.dos.handlers.is_starting(ctx.current_task)
}

/// Finds the handler of `path`, starting it if need be.
fn place<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    path: &[u8],
    what: &str,
) -> Result<Placed, DispatchError> {
    let found = match crate::doshandler::device_proc(ctx, path, what)? {
        None => return Ok(Placed::Host),
        Some(Outcome::Switched) => return Ok(Placed::Parked),
        Some(Outcome::Done(Err(code))) => return Ok(Placed::Failed(code)),
        Some(Outcome::Done(Ok(found))) => found,
    };
    if crate::dospkt::is_host_port(ctx.dos, found.port) {
        return Ok(Placed::Host);
    }
    if path.len() > MAX_NAME {
        return Ok(Placed::Failed(crate::dospattern::ERROR_LINE_TOO_LONG));
    }
    Ok(Placed::At(Place {
        port: found.port,
        lock: found.lock,
    }))
}

/// Sends a packet and waits for the answer. Each of `names` goes in the argument
/// of its number as a BSTR.
fn send<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    port: u32,
    action: u32,
    args: [u32; 7],
    names: &[(usize, &[u8])],
) -> Result<Answer, DispatchError> {
    let reason = "would deadlock: the handler of the volume has not answered, no other task is \
                  runnable and no pending timer could ever change that";
    let transfer = Transfer::Names(names);
    Ok(
        match exchange(
            ctx,
            port,
            action,
            args,
            transfer,
            dos_lvo(what),
            what,
            reason,
        )? {
            Outcome::Switched => Answer::Parked,
            Outcome::Done(Ok(reply)) => Answer::Reply(reply),
            Outcome::Done(Err(code)) => Answer::Failed(code),
        },
    )
}

/// A packet about the object `path` names: the lock goes in argument `at`, the
/// name in the one behind it, and `more` as for [`send`].
fn on_path<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    path: &[u8],
    action: u32,
    mut args: [u32; 7],
    at: usize,
    more: Option<(usize, &[u8])>,
) -> Result<Answer, DispatchError> {
    let mut port = 0;
    if !in_flight(ctx) {
        match place(ctx, path, what)? {
            Placed::Host => return Ok(Answer::Host),
            Placed::Parked => return Ok(Answer::Parked),
            Placed::Failed(code) => return Ok(Answer::Failed(code)),
            Placed::At(place) => {
                port = place.port;
                args[at] = place.lock;
            }
        }
    }
    let mut names = vec![(at + 1, path)];
    names.extend(more);
    send(ctx, what, port, action, args, &names)
}

/// A packet to the handler that made `lock`.
fn on_lock<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    lock: u32,
    action: u32,
    args: [u32; 7],
) -> Result<Answer, DispatchError> {
    let port = if in_flight(ctx) {
        0
    } else {
        match lock_port(ctx.dos, ctx.mem, lock) {
            Some(port) => port,
            None => return Ok(Answer::Host),
        }
    };
    send(ctx, what, port, action, args, &[])
}

/// A packet about the file open on the handle at the BPTR `handle`; `args` are
/// those behind `fh_Arg1`.
fn on_file<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    handle: u32,
    action: u32,
    args: [u32; 2],
) -> Result<Answer, DispatchError> {
    let addr = addr_from_bptr(handle);
    let (port, file) = if in_flight(ctx) {
        (0, 0)
    } else {
        match handler_port(ctx, addr) {
            Some(port) => (port, ctx.mem.read_u32(addr + FH_ARG1)),
            None => return Ok(Answer::Host),
        }
    };
    let args = [file, args[0], args[1], 0, 0, 0, 0];
    send(ctx, what, port, action, args, &[])
}

/// Gives the caller `dp_Res1` in `D0` and `dp_Res2` as `IoErr()`, or `failure`
/// and the error of a packet that could not be sent; whether the call was a
/// handler's.
fn finish<C: Cpu>(ctx: &mut HandlerContext<'_, C>, answer: &Answer, failure: u32) -> bool {
    let (result, error) = match answer {
        Answer::Host => return false,
        Answer::Parked => return true,
        Answer::Failed(code) => (failure, *code),
        Answer::Reply(reply) => (reply.res1, reply.res2 as i32),
    };
    ctx.dos.set_io_err(error);
    ctx.cpu.set_data_register(DataRegister(0), result);
    true
}

fn reg<C: Cpu>(ctx: &HandlerContext<'_, C>, n: u8) -> u32 {
    ctx.cpu.data_register(DataRegister(n))
}

/// The C string `Dn` points at.
fn string<C: Cpu>(ctx: &HandlerContext<'_, C>, n: u8) -> Vec<u8> {
    read_c_string(ctx.mem, reg(ctx, n))
}

type Handled = Result<bool, DispatchError>;

/// `Lock(name, mode)`.
pub(crate) fn lock<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    let (name, mode) = (string(ctx, 1), reg(ctx, 2));
    let args = [0, 0, mode, 0, 0, 0, 0];
    let answer = on_path(ctx, "Lock", &name, ACTION_LOCATE_OBJECT, args, 0, None)?;
    Ok(finish(ctx, &answer, 0))
}

/// `CreateDir(name)`.
pub(crate) fn create_dir<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    let name = string(ctx, 1);
    let answer = on_path(ctx, "CreateDir", &name, ACTION_CREATE_DIR, [0; 7], 0, None)?;
    Ok(finish(ctx, &answer, 0))
}

/// `DeleteFile(name)`.
pub(crate) fn delete_file<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    let name = string(ctx, 1);
    let action = ACTION_DELETE_OBJECT;
    let answer = on_path(ctx, "DeleteFile", &name, action, [0; 7], 0, None)?;
    Ok(finish(ctx, &answer, DOSFALSE))
}

/// `Rename(old, new)`.
pub(crate) fn rename<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    let (old, new) = (string(ctx, 1), string(ctx, 2));
    let mut port = 0;
    let mut args = [0; 7];
    if !in_flight(ctx) {
        let mut places = [None, None];
        // The old name's is kept while the new one's handler starts: asking for
        // it again would start another if the handler leaves `dol_Task` alone.
        let task = ctx.current_task;
        let known = ctx.dos.handlers.renames.remove(&task);
        for (i, name) in [&old, &new].into_iter().enumerate() {
            if let (0, Some(old_place)) = (i, known) {
                places[0] = old_place;
                continue;
            }
            places[i] = match place(ctx, name, "Rename")? {
                Placed::Host => None,
                Placed::Parked => {
                    if i == 1 {
                        ctx.dos.handlers.renames.insert(task, places[0]);
                    }
                    return Ok(true);
                }
                Placed::Failed(code) => return Ok(finish(ctx, &Answer::Failed(code), DOSFALSE)),
                Placed::At(place) => Some(place),
            };
        }
        match places {
            [None, None] => return Ok(false),
            [Some(from), Some(to)] if from.port == to.port => {
                port = from.port;
                args = [from.lock, 0, to.lock, 0, 0, 0, 0];
            }
            _ => {
                let answer = Answer::Failed(crate::dosfile::ERROR_RENAME_ACROSS_DEVICES);
                return Ok(finish(ctx, &answer, DOSFALSE));
            }
        }
    }
    let names: [(usize, &[u8]); 2] = [(1, &old), (3, &new)];
    let answer = send(ctx, "Rename", port, ACTION_RENAME_OBJECT, args, &names)?;
    Ok(finish(ctx, &answer, DOSFALSE))
}

/// `SetProtection(name, mask)`, `SetFileDate(name, date)` and `SetOwner(name,
/// owner)`: `D2` goes in the fourth argument.
fn set<C: Cpu>(ctx: &mut HandlerContext<'_, C>, what: &str, action: u32) -> Handled {
    let (name, value) = (string(ctx, 1), reg(ctx, 2));
    let args = [0, 0, 0, value, 0, 0, 0];
    let answer = on_path(ctx, what, &name, action, args, 1, None)?;
    Ok(finish(ctx, &answer, DOSFALSE))
}

pub(crate) fn set_protection<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    set(ctx, "SetProtection", ACTION_SET_PROTECT)
}

pub(crate) fn set_file_date<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    set(ctx, "SetFileDate", ACTION_SET_DATE)
}

pub(crate) fn set_owner<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    set(ctx, "SetOwner", ACTION_SET_OWNER)
}

/// `SetComment(name, comment)`.
pub(crate) fn set_comment<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    let (name, mut comment) = (string(ctx, 1), string(ctx, 2));
    // Too long for any handler, which is for the handler to say.
    comment.truncate(MAX_NAME);
    let more = Some((3, &comment[..]));
    let answer = on_path(
        ctx,
        "SetComment",
        &name,
        ACTION_SET_COMMENT,
        [0; 7],
        1,
        more,
    )?;
    Ok(finish(ctx, &answer, DOSFALSE))
}

/// `IsFileSystem(name)`.
pub(crate) fn is_file_system<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    let mut port = 0;
    if !in_flight(ctx) {
        let name = string(ctx, 1);
        match place(ctx, &name, "IsFileSystem")? {
            Placed::Host => return Ok(false),
            Placed::Parked => return Ok(true),
            Placed::Failed(code) => return Ok(finish(ctx, &Answer::Failed(code), DOSFALSE)),
            Placed::At(place) => port = place.port,
        }
    }
    let answer = send(ctx, "IsFileSystem", port, ACTION_IS_FILESYSTEM, [0; 7], &[])?;
    Ok(finish(ctx, &answer, DOSFALSE))
}

/// `UnLock(lock)`, which has no result.
pub(crate) fn unlock<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    let lock = reg(ctx, 1);
    let args = [lock, 0, 0, 0, 0, 0, 0];
    let answer = on_lock(ctx, "UnLock", lock, ACTION_FREE_LOCK, args)?;
    Ok(!matches!(answer, Answer::Host))
}

/// Frees a handler's lock without waiting for the answer, for a process that is
/// ending; whether it was one.
pub(crate) fn unlock_later<C: Cpu>(ctx: &mut HandlerContext<'_, C>, lock: u32) -> bool {
    let Some(port) = lock_port(ctx.dos, ctx.mem, lock) else {
        return false;
    };
    post(ctx, port, ACTION_FREE_LOCK, lock);
    true
}

/// `DupLock(lock)`.
pub(crate) fn dup_lock<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    of_lock(ctx, "DupLock", ACTION_COPY_DIR)
}

/// `ParentDir(lock)`.
pub(crate) fn parent_dir<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    of_lock(ctx, "ParentDir", ACTION_PARENT)
}

/// A new lock from the one in `D1`.
fn of_lock<C: Cpu>(ctx: &mut HandlerContext<'_, C>, what: &str, action: u32) -> Handled {
    let lock = reg(ctx, 1);
    let answer = on_lock(ctx, what, lock, action, [lock, 0, 0, 0, 0, 0, 0])?;
    Ok(finish(ctx, &answer, 0))
}

/// The current directory for a process about to be started by `what`: a new lock
/// on the caller's, if that is a handler's (`Done(None)` if not). Without room
/// for its stack the handler is not asked, as on a real system.
pub(crate) fn inherited_dir<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    stack_size: u32,
) -> Result<Outcome<Option<u32>>, DispatchError> {
    let lock = current_dir_lock(ctx);
    if !in_flight(ctx) && lock_port(ctx.dos, ctx.mem, lock).is_some() {
        match ctx.heap.alloc(&mut *ctx.mem, stack_size) {
            Ok(probe) => {
                let _ = ctx.heap.free(probe);
            }
            Err(_) => return Ok(Outcome::Done(Ok(None))),
        }
    }
    let args = [lock, 0, 0, 0, 0, 0, 0];
    Ok(match on_lock(ctx, what, lock, ACTION_COPY_DIR, args)? {
        Answer::Host | Answer::Failed(_) => Outcome::Done(Ok(None)),
        Answer::Parked => Outcome::Switched,
        Answer::Reply(reply) => Outcome::Done(Ok((reply.res1 != 0).then_some(reply.res1))),
    })
}

/// `pr_CurrentDir`, 0 for a task that is no process.
pub(crate) fn current_dir_lock<C: Cpu>(ctx: &HandlerContext<'_, C>) -> u32 {
    let task = ctx.current_task;
    if ctx.mem.read_u8(task + crate::execlist::LN_TYPE) != crate::exectask::NT_PROCESS {
        return 0;
    }
    ctx.mem
        .read_u32(task + crate::exectask::PR_CURRENT_DIR_OFFSET)
}

/// `CurrentDir(lock)` onto a handler's directory. No packet is sent.
pub(crate) fn current_dir<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    let lock = reg(ctx, 1);
    if lock_port(ctx.dos, ctx.mem, lock).is_none() {
        return Ok(false);
    }
    let old = ctx.dos.enter_handler_dir(addr_from_bptr(lock));
    let task = ctx.current_task;
    ctx.mem
        .write_u32(task + crate::exectask::PR_CURRENT_DIR_OFFSET, lock);
    ctx.cpu.set_data_register(DataRegister(0), old);
    Ok(true)
}

/// `SameLock(a, b)`, if either is a handler's.
pub(crate) fn same_lock<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    let (a, b) = (reg(ctx, 1), reg(ctx, 2));
    if !in_flight(ctx) {
        let ports = [a, b].map(|lock| lock_port(ctx.dos, ctx.mem, lock));
        if ports == [None, None] {
            return Ok(false);
        }
        let result = if a == b {
            Some(LOCK_SAME)
        } else if ports[0] != ports[1] || lock_volume(ctx.mem, a) != lock_volume(ctx.mem, b) {
            Some(LOCK_DIFFERENT)
        } else {
            None
        };
        if let Some(result) = result {
            ctx.cpu.set_data_register(DataRegister(0), result as u32);
            return Ok(true);
        }
    }
    let mut answer = on_lock(ctx, "SameLock", a, ACTION_SAME_LOCK, [a, b, 0, 0, 0, 0, 0])?;
    if let Answer::Reply(reply) = &mut answer {
        // Also what a handler gives that doesn't know the packet (measured).
        let same = reply.res1 != 0;
        reply.res1 = if same { LOCK_SAME } else { LOCK_SAME_VOLUME } as u32;
    }
    Ok(finish(ctx, &answer, LOCK_DIFFERENT as u32))
}

/// `SameDevice(a, b)`, if either is a handler's: whether both are the same
/// one's. No packet is sent.
pub(crate) fn same_device<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    let ports = [reg(ctx, 1), reg(ctx, 2)].map(|lock| lock_port(ctx.dos, ctx.mem, lock));
    if ports == [None, None] {
        return Ok(false);
    }
    let same = ports[0] == ports[1];
    ctx.cpu
        .set_data_register(DataRegister(0), if same { DOSTRUE } else { DOSFALSE });
    Ok(true)
}

/// `Examine(lock, fib)`.
pub(crate) fn examine<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    examine_lock(ctx, "Examine", ACTION_EXAMINE_OBJECT)
}

/// `ExNext(lock, fib)`.
pub(crate) fn ex_next<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    examine_lock(ctx, "ExNext", ACTION_EXAMINE_NEXT)
}

fn examine_lock<C: Cpu>(ctx: &mut HandlerContext<'_, C>, what: &str, action: u32) -> Handled {
    let (lock, fib) = (reg(ctx, 1), reg(ctx, 2));
    let args = [lock, bptr_from_addr(fib), 0, 0, 0, 0, 0];
    let answer = on_lock(ctx, what, lock, action, args)?;
    fib_strings(ctx, &answer, fib);
    Ok(finish(ctx, &answer, DOSFALSE))
}

/// `ExamineFH(file, fib)`.
pub(crate) fn examine_fh<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    let (file, fib) = (reg(ctx, 1), reg(ctx, 2));
    let args = [bptr_from_addr(fib), 0];
    let answer = on_file(ctx, "ExamineFH", file, ACTION_EXAMINE_FH, args)?;
    fib_strings(ctx, &answer, fib);
    Ok(finish(ctx, &answer, DOSFALSE))
}

/// Makes C strings of the BSTRs a handler put in the `FileInfoBlock`, if it did.
fn fib_strings<C: Cpu>(ctx: &mut HandlerContext<'_, C>, answer: &Answer, fib: u32) {
    if !matches!(answer, Answer::Reply(reply) if reply.res1 != 0) {
        return;
    }
    for (at, size) in FIB_STRINGS {
        let text = fib + at;
        let len = u32::from(ctx.mem.read_u8(text)).min(size - 1);
        for i in 0..len {
            let byte = ctx.mem.read_u8(text + 1 + i);
            ctx.mem.write_u8(text + i, byte);
        }
        ctx.mem.write_u8(text + len, 0);
    }
}

/// `ChangeMode(type, object, mode)`: 0 is a lock and 1 a file handle.
pub(crate) fn change_mode<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    let (kind, object, mode) = (reg(ctx, 1), reg(ctx, 2), reg(ctx, 3));
    let port = if in_flight(ctx) {
        0
    } else {
        let port = match kind {
            0 => lock_port(ctx.dos, ctx.mem, object),
            1 => handler_port(ctx, addr_from_bptr(object)),
            _ => None,
        };
        match port {
            Some(port) => port,
            None => return Ok(false),
        }
    };
    let args = [kind, object, mode, 0, 0, 0, 0];
    let answer = send(ctx, "ChangeMode", port, ACTION_CHANGE_MODE, args, &[])?;
    Ok(finish(ctx, &answer, DOSFALSE))
}

/// `Open(name, mode)`.
pub(crate) fn open<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    let (name, mode) = (string(ctx, 1), reg(ctx, 2));
    // The console, wherever the current directory is.
    if name == b"*" {
        return Ok(false);
    }
    // The packet types are the modes' own numbers.
    let action = match mode as i32 {
        MODE_NEWFILE | MODE_READWRITE => mode,
        _ => MODE_OLDFILE as u32,
    };
    let mut port = 0;
    let mut args = [0; 7];
    if !in_flight(ctx) {
        match place(ctx, &name, "Open")? {
            Placed::Host => return Ok(false),
            Placed::Parked => return Ok(true),
            Placed::Failed(code) => return Ok(finish(ctx, &Answer::Failed(code), 0)),
            Placed::At(place) => match new_handle(ctx, place.port) {
                None => return Ok(no_memory(ctx)),
                Some(handle) => {
                    port = place.port;
                    args = [bptr_from_addr(handle), place.lock, 0, 0, 0, 0, 0];
                }
            },
        }
    }
    let answer = send(ctx, "Open", port, action, args, &[(2, &name)])?;
    let opened = finish_open(ctx, answer, args[0]);
    if !matches!(opened, Answer::Parked) {
        *ctx.call_detail = Some(match &opened {
            Answer::Reply(reply) if reply.res1 != 0 => {
                format!("file {:?} -> ok", String::from_utf8_lossy(&name))
            }
            Answer::Reply(Reply { res2, .. }) => {
                let name = String::from_utf8_lossy(&name);
                format!("file {name:?} -> FAILED (IoErr {res2})")
            }
            _ => format!("file {:?} -> FAILED", String::from_utf8_lossy(&name)),
        });
    }
    Ok(finish(ctx, &opened, 0))
}

/// `OpenFromLock(lock)`. The lock is the handler's to free once it worked.
pub(crate) fn open_from_lock<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    let lock = reg(ctx, 1);
    let mut port = 0;
    let mut args = [0; 7];
    if !in_flight(ctx) {
        let Some(found) = lock_port(ctx.dos, ctx.mem, lock) else {
            return Ok(false);
        };
        let Some(handle) = new_handle(ctx, found) else {
            return Ok(no_memory(ctx));
        };
        port = found;
        args = [bptr_from_addr(handle), lock, 0, 0, 0, 0, 0];
    }
    let answer = send(ctx, "OpenFromLock", port, ACTION_FH_FROM_LOCK, args, &[])?;
    let opened = finish_open(ctx, answer, args[0]);
    Ok(finish(ctx, &opened, 0))
}

fn no_memory<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> bool {
    finish(ctx, &Answer::Failed(crate::dosfile::ERROR_NO_FREE_STORE), 0)
}

/// A `struct FileHandle` for the handler at `port` to open a file on.
fn new_handle<C: Cpu>(ctx: &mut HandlerContext<'_, C>, port: u32) -> Option<u32> {
    let handle = ctx.heap.alloc(&mut *ctx.mem, FILE_HANDLE_SIZE).ok()?;
    for i in 0..FILE_HANDLE_SIZE {
        ctx.mem.write_u8(handle + i, 0);
    }
    ctx.mem.write_u32(handle + FH_TYPE, port);
    Some(handle)
}

/// The answer to a packet that opens a file, with the handle as the result; or
/// frees the handle, which is `unsent` if the packet could not be sent.
fn finish_open<C: Cpu>(ctx: &mut HandlerContext<'_, C>, answer: Answer, unsent: u32) -> Answer {
    let handle = match &answer {
        Answer::Host | Answer::Parked => return answer,
        Answer::Failed(_) => unsent,
        Answer::Reply(reply) => reply.arg1,
    };
    match answer {
        Answer::Reply(mut reply) if reply.res1 != 0 => {
            ctx.dos.handlers.files.insert(addr_from_bptr(handle));
            reply.res1 = handle;
            Answer::Reply(reply)
        }
        failed => {
            let _ = ctx.heap.free(addr_from_bptr(handle));
            failed
        }
    }
}

/// `Close(file)`: a handle the guest made itself (issue #611) stays the
/// guest's.
pub(crate) fn close<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    let file = reg(ctx, 1);
    if !in_flight(ctx) && is_nil(ctx, file) {
        forget_handle(ctx, addr_from_bptr(file));
        ctx.cpu.set_data_register(DataRegister(0), DOSTRUE);
        return Ok(true);
    }
    let answer = on_file(ctx, "Close", file, ACTION_END, [0; 2])?;
    let (closed, error) = match answer {
        Answer::Host => return Ok(false),
        Answer::Parked => return Ok(true),
        Answer::Failed(code) => (DOSFALSE, code),
        Answer::Reply(reply) => (reply.res1, reply.res2 as i32),
    };
    if closed == DOSFALSE {
        ctx.dos.set_io_err(error);
    } else {
        forget_handle(ctx, addr_from_bptr(file));
    }
    ctx.cpu.set_data_register(DataRegister(0), closed);
    Ok(true)
}

/// Whether the handle is one [`open`] made whose handler set `fh_Type` to NULL:
/// that makes it one on `NIL:` (*AmigaDOS Manual*, `struct FileHandle`), which
/// reads as empty and takes any data.
fn is_nil<C: Cpu>(ctx: &HandlerContext<'_, C>, file: u32) -> bool {
    let addr = addr_from_bptr(file);
    ctx.dos.handlers.files.contains(&addr) && ctx.mem.read_u32(addr + FH_TYPE) == 0
}

/// Closes a standard handle of a process that is ending, without waiting for
/// the answer; whether it is one [`open`] made.
pub(crate) fn close_later<C: Cpu>(ctx: &mut HandlerContext<'_, C>, addr: u32) -> bool {
    if !ctx.dos.handlers.files.contains(&addr) {
        return false;
    }
    if let Some(port) = handler_port(ctx, addr) {
        let file = ctx.mem.read_u32(addr + FH_ARG1);
        post(ctx, port, ACTION_END, file);
    }
    forget_handle(ctx, addr);
    true
}

fn forget_handle<C: Cpu>(ctx: &mut HandlerContext<'_, C>, addr: u32) {
    ctx.dos.ungetc_buf.remove(&addr);
    ctx.dos.last_getc.remove(&addr);
    if ctx.dos.handlers.files.remove(&addr) {
        let _ = ctx.heap.free(addr);
    }
}

/// `Read(file, buffer, length)`.
pub(crate) fn read<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    file_call(ctx, "Read", ACTION_READ)
}

/// `Write(file, buffer, length)`.
pub(crate) fn write<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    file_call(ctx, "Write", ACTION_WRITE)
}

/// `Seek(file, position, mode)`.
pub(crate) fn seek<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    file_call(ctx, "Seek", ACTION_SEEK)
}

/// `SetFileSize(file, position, mode)`.
pub(crate) fn set_file_size<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    file_call(ctx, "SetFileSize", ACTION_SET_FILE_SIZE)
}

/// A call whose `D2` and `D3` are the packet's second and third arguments, and
/// that is -1 if it fails.
fn file_call<C: Cpu>(ctx: &mut HandlerContext<'_, C>, what: &str, action: u32) -> Handled {
    let file = reg(ctx, 1);
    let args = [reg(ctx, 2), reg(ctx, 3)];
    if matches!(action, ACTION_READ | ACTION_WRITE) && !in_flight(ctx) && is_nil(ctx, file) {
        let done = if action == ACTION_READ { 0 } else { args[1] };
        ctx.cpu.set_data_register(DataRegister(0), done);
        return Ok(true);
    }
    let answer = on_file(ctx, what, file, action, args)?;
    let done = finish(ctx, &answer, u32::MAX);
    if done && action == ACTION_SEEK && !matches!(answer, Answer::Parked) {
        // Pushed back with UnGetC(), at the place before.
        let addr = addr_from_bptr(file);
        ctx.dos.ungetc_buf.remove(&addr);
        ctx.dos.last_getc.remove(&addr);
    }
    Ok(done)
}

/// `DupLockFromFH(file)`.
pub(crate) fn dup_lock_from_fh<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    let file = reg(ctx, 1);
    let answer = on_file(ctx, "DupLockFromFH", file, ACTION_COPY_DIR_FH, [0; 2])?;
    Ok(finish(ctx, &answer, 0))
}

/// `ParentOfFH(file)`.
pub(crate) fn parent_of_fh<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    let file = reg(ctx, 1);
    let answer = on_file(ctx, "ParentOfFH", file, ACTION_PARENT_FH, [0; 2])?;
    Ok(finish(ctx, &answer, 0))
}

/// The first part of `AssignLock(name, lock)`: takes an assign of that name to
/// a handler's directory off the list, freeing its lock, and makes one if `lock`
/// is a handler's. `false` leaves the rest to the runtime's own assigns.
///
/// The assign is a real entry on the device list (`DLT_DIRECTORY`, `dol_Lock`,
/// `dol_Task`), where [`crate::doshandler::device_proc`] finds it.
pub(crate) fn assign_lock<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    let (name, lock) = (string(ctx, 1), reg(ctx, 2));
    let name = crate::guestmem::guest_name(&name);
    let port = lock_port(ctx.dos, ctx.mem, lock);
    loop {
        let mut old_lock = 0;
        if !in_flight(ctx) {
            let old = crate::dosdevlist::entry_for_path(ctx.mem, ctx.dos, &name)
                .filter(|&entry| crate::dosdevlist::is_assign(ctx.mem, entry));
            let Some(old) = old else {
                break;
            };
            // Off the list before its lock is freed: another task may use the
            // name while this one waits.
            old_lock = crate::dosdevlist::assigned_lock(ctx.mem, old);
            crate::dosdevlist::remove_assign(ctx.heap, ctx.mem, ctx.dos, old);
        }
        let args = [old_lock, 0, 0, 0, 0, 0, 0];
        if let Answer::Parked = on_lock(ctx, "AssignLock", old_lock, ACTION_FREE_LOCK, args)? {
            return Ok(true);
        }
    }
    let Some(port) = port else {
        return Ok(false);
    };
    let made = if name.len() > crate::dosassign::MAX_ASSIGN_NAME_LEN {
        Err(crate::dosfile::ERROR_INVALID_COMPONENT_NAME)
    } else {
        crate::dosdevlist::add_assign(ctx.heap, ctx.mem, ctx.dos, &name, port, lock)
    };
    if let Err(code) = made {
        ctx.dos.set_io_err(code);
    }
    let result = if made.is_ok() { DOSTRUE } else { DOSFALSE };
    ctx.cpu.set_data_register(DataRegister(0), result);
    Ok(true)
}
