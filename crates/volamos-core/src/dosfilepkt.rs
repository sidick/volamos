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
//! - An assign to several directories is searched, one packet for each until one
//!   has the object, by the calls [`Search`] says ([`crate::dosassign`]).
//! - `Examine()` and the like turn the two strings of the `FileInfoBlock` from
//!   BSTRs, which a handler writes, into the C strings the caller gets.
//! - A name with a soft link in it is asked for again where the link leads
//!   ([`crate::dossteps`]), but not by `Rename()`, which fails with 233.
//! - A failed `Close()` leaves the handle open (*AmigaDOS Manual*, `Close()`).
//!
//! # Limits
//!
//! - The buffered calls (`FGetC`, `FRead`, `FGets`) read a byte at a time, a
//!   packet each: slow, with the same bytes in the end.
//! - Calls that are not here or in [`crate::dosanchorpkt`],
//!   [`crate::dosexallpkt`], [`crate::dosprogpkt`], [`crate::dosrecord`] and
//!   [`crate::dosnotify`] know nothing of handlers, and fail. While the current directory is a
//!   handler's, [`HANDLER_CWD`] sees to it that a relative name given to one of
//!   them is not looked up in the directory before.

use crate::cpu::{Cpu, DataRegister};
use crate::dispatch::{DispatchError, HandlerContext};
use crate::dosfile::{DOSFALSE, DOSTRUE, DosState, MODE_NEWFILE, MODE_OLDFILE, MODE_READWRITE};
use crate::dosguest::{Reply, Transfer, exchange, handler_port, is_guest_port, post};
use crate::doslock::{LOCK_DIFFERENT, LOCK_SAME, LOCK_SAME_VOLUME};
use crate::dospipe::{Outcome, dos_lvo};
use crate::dossteps::{
    Done, ERROR_IS_SOFT_LINK, Flow, Search, Stop, Target, alloc, call, caught, find, following,
    once, packet, release, released_if_failed, step,
};
use crate::guestmem::{addr_from_bptr, bptr_from_addr, guest_name, read_c_string, write_c_string};
use crate::memory::AddressSpace;

/// The current directory of the runtime's own volumes while the process's is a
/// handler's: a name no volume can have, so that nothing is found there.
pub(crate) const HANDLER_CWD: &str = "\u{1}handler:";

/// Packet types (`<dos/dosextens.h>`).
pub(crate) const ACTION_LOCATE_OBJECT: u32 = 8;
pub(crate) const ACTION_RENAME_DISK: u32 = 9;
pub(crate) const ACTION_FREE_LOCK: u32 = 15;
pub(crate) const ACTION_DELETE_OBJECT: u32 = 16;
pub(crate) const ACTION_RENAME_OBJECT: u32 = 17;
pub(crate) const ACTION_MORE_CACHE: u32 = 18;
pub(crate) const ACTION_COPY_DIR: u32 = 19;
pub(crate) const ACTION_SET_PROTECT: u32 = 21;
pub(crate) const ACTION_CREATE_DIR: u32 = 22;
pub(crate) const ACTION_EXAMINE_OBJECT: u32 = 23;
pub(crate) const ACTION_EXAMINE_NEXT: u32 = 24;
pub(crate) const ACTION_INFO: u32 = 26;
pub(crate) const ACTION_SET_COMMENT: u32 = 28;
pub(crate) const ACTION_PARENT: u32 = 29;
pub(crate) const ACTION_INHIBIT: u32 = 31;
pub(crate) const ACTION_SET_DATE: u32 = 34;
pub(crate) const ACTION_SAME_LOCK: u32 = 40;
pub(crate) const ACTION_READ: u32 = 82;
pub(crate) const ACTION_WRITE: u32 = 87;
pub(crate) const ACTION_END: u32 = 1007;
pub(crate) const ACTION_SEEK: u32 = 1008;
pub(crate) const ACTION_FORMAT: u32 = 1020;
pub(crate) const ACTION_MAKE_LINK: u32 = 1021;
pub(crate) const ACTION_SET_FILE_SIZE: u32 = 1022;
pub(crate) const ACTION_READ_LINK: u32 = 1024;
pub(crate) const ACTION_FH_FROM_LOCK: u32 = 1026;
pub(crate) const ACTION_IS_FILESYSTEM: u32 = 1027;
pub(crate) const ACTION_CHANGE_MODE: u32 = 1028;
pub(crate) const ACTION_COPY_DIR_FH: u32 = 1030;
pub(crate) const ACTION_PARENT_FH: u32 = 1031;
pub(crate) const ACTION_EXAMINE_FH: u32 = 1034;
pub(crate) const ACTION_SET_OWNER: u32 = 1036;

/// `struct FileLock` (`<dos/dosextens.h>`).
const FL_VOLUME: u32 = 16;
const FILE_LOCK_SIZE: u32 = 20;

/// `struct FileHandle`.
const FH_TYPE: u32 = 8;
pub(crate) const FH_ARG1: u32 = 36;
const FILE_HANDLE_SIZE: u32 = 44;

/// `fib_FileName` and `fib_Comment`, with their sizes.
const FIB_STRINGS: [(u32, u32); 2] = [(8, 108), (144, 80)];

/// `fib_DirEntryType`.
const FIB_DIR_ENTRY_TYPE: u32 = 4;

/// `ERROR_TOO_MANY_LEVELS` (`<dos/dos.h>`).
const ERROR_TOO_MANY_LEVELS: i32 = 217;

/// The longest comment that is sent on.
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
    let port = mem.read_u32(addr + crate::doslock::FL_TASK_OFFSET);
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

/// Whether the call being entered is one of several steps that has done some.
fn under_way<C: Cpu>(ctx: &HandlerContext<'_, C>) -> bool {
    ctx.dos.handlers.steps.contains_key(&ctx.current_task)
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

/// [`send`] for a step of a longer call ([`crate::dossteps`]).
pub(crate) fn send_names<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    port: u32,
    action: u32,
    args: [u32; 7],
    names: &[(usize, &[u8])],
) -> Flow<Reply> {
    match send(ctx, what, port, action, args, names)? {
        Answer::Reply(reply) => Ok(reply),
        Answer::Failed(code) => Err(Stop::Dos(code)),
        Answer::Parked => Err(Stop::Parked),
        Answer::Host => unreachable!("it was sent"),
    }
}

/// A call that is one packet about the object `D1` names, following soft links:
/// the lock goes in argument `at`, the name in the one behind it, and `more` as
/// for [`send`].
fn on_path<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    action: u32,
    args: [u32; 7],
    at: usize,
    more: Option<(usize, &[u8])>,
) -> Handled {
    let path = string(ctx, 1);
    let search = match action {
        ACTION_CREATE_DIR | ACTION_MAKE_LINK => Search::Parent,
        _ => Search::Object,
    };
    call(ctx, 0, |ctx| {
        let send = |ctx: &mut HandlerContext<'_, C>, target: Target, path: &[u8]| {
            let mut args = args;
            args[at] = target.lock;
            let mut names = vec![(at + 1, path)];
            names.extend(more);
            packet(ctx, what, target.port, action, args, &names)
        };
        let ((res1, res2), target) = following(ctx, what, &path, None, search, send)?;
        release(ctx, what, target)?;
        Ok((res1, Some(res2 as i32)))
    })
}

/// A call that is one packet to the handler behind the name in `D1`, whatever is
/// after the colon.
fn on_volume<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    action: u32,
    args: [u32; 7],
    names: &[(usize, &[u8])],
) -> Handled {
    let path = string(ctx, 1);
    call(ctx, 0, |ctx| {
        let target = find(ctx, what, &path, Search::First)?;
        let sent = packet(ctx, what, target.port, action, args, names);
        let (res1, res2) = released_if_failed(ctx, what, target, sent)?;
        release(ctx, what, target)?;
        Ok((res1, Some(res2 as i32)))
    })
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
    let args = [0, 0, reg(ctx, 2), 0, 0, 0, 0];
    on_path(ctx, "Lock", ACTION_LOCATE_OBJECT, args, 0, None)
}

/// `CreateDir(name)`.
pub(crate) fn create_dir<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    on_path(ctx, "CreateDir", ACTION_CREATE_DIR, [0; 7], 0, None)
}

/// `DeleteFile(name)`.
pub(crate) fn delete_file<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    on_path(ctx, "DeleteFile", ACTION_DELETE_OBJECT, [0; 7], 0, None)
}

/// `MakeLink(name, dest, soft)`: `dest` is a lock or a C string, and the
/// handler's to look at.
pub(crate) fn make_link<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    let args = [0, 0, reg(ctx, 2), reg(ctx, 3), 0, 0, 0];
    on_path(ctx, "MakeLink", ACTION_MAKE_LINK, args, 0, None)
}

/// `ReadLink(port, lock, path, buffer, size)` for a handler's `port`.
pub(crate) fn read_link<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    let port = reg(ctx, 1);
    if !in_flight(ctx)
        && (crate::dospkt::is_host_port(ctx.dos, port) || !is_guest_port(ctx.mem, port))
    {
        return Ok(false);
    }
    let args = [reg(ctx, 2), reg(ctx, 3), reg(ctx, 4), reg(ctx, 5), 0, 0, 0];
    let answer = send(ctx, "ReadLink", port, ACTION_READ_LINK, args, &[])?;
    Ok(finish(ctx, &answer, u32::MAX))
}

/// `Inhibit(name, flag)`.
pub(crate) fn inhibit<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    let args = [reg(ctx, 2), 0, 0, 0, 0, 0, 0];
    on_volume(ctx, "Inhibit", ACTION_INHIBIT, args, &[])
}

/// `Format(name, label, dostype)`.
pub(crate) fn format<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    let label = string(ctx, 2);
    let args = [0, reg(ctx, 3), 0, 0, 0, 0, 0];
    on_volume(ctx, "Format", ACTION_FORMAT, args, &[(0, &label)])
}

/// `Relabel(name, label)`.
pub(crate) fn relabel<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    let label = string(ctx, 2);
    on_volume(ctx, "Relabel", ACTION_RENAME_DISK, [0; 7], &[(0, &label)])
}

/// `AddBuffers(name, number)`.
pub(crate) fn add_buffers<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    let args = [reg(ctx, 2), 0, 0, 0, 0, 0, 0];
    on_volume(ctx, "AddBuffers", ACTION_MORE_CACHE, args, &[])
}

/// `Info(lock, info)`.
pub(crate) fn info<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    let (lock, info) = (reg(ctx, 1), reg(ctx, 2));
    let args = [lock, bptr_from_addr(info), 0, 0, 0, 0, 0];
    let answer = on_lock(ctx, "Info", lock, ACTION_INFO, args)?;
    Ok(finish(ctx, &answer, DOSFALSE))
}

/// `Rename(old, new)`. Of an assign with several directories it looks in the
/// first only, for either name (measured on Kickstart 3.1 and 3.2).
pub(crate) fn rename<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    let what = "Rename";
    let (old, new) = (string(ctx, 1), string(ctx, 2));
    call(ctx, DOSFALSE, |ctx| {
        let from = served(find(ctx, what, &old, Search::First))?;
        let to = served(find(ctx, what, &new, Search::First));
        let to = match &from {
            Ok(from) => released_if_failed(ctx, what, *from, to)?,
            Err(_) => to?,
        };
        let done = match (&from, &to) {
            (Ok(from), Ok(to)) if from.port == to.port => {
                let args = [from.lock, 0, to.lock, 0, 0, 0, 0];
                let names: [(usize, &[u8]); 2] = [(1, &old), (3, &new)];
                packet(ctx, what, from.port, ACTION_RENAME_OBJECT, args, &names)
            }
            (Err(None), Err(None)) => return Err(Stop::Host),
            // By way of an assign to a path.
            (Err(from), Err(to)) => {
                let from = guest_name(from.as_deref().unwrap_or(&old));
                let to = guest_name(to.as_deref().unwrap_or(&new));
                step(ctx, |ctx| {
                    ctx.dos.rename(&from, &to).map_err(Stop::Dos)?;
                    Ok(Done::Pair(DOSTRUE, 0))
                })
                .map(Done::pair)
            }
            // One is not on a handler's volume, and maybe on none at all.
            (Ok(_), Err(host)) if on_no_volume(ctx, host, &new) => {
                Err(Stop::Dos(crate::dosfile::ERROR_DEVICE_NOT_MOUNTED))
            }
            (Err(host), Ok(_)) if on_no_volume(ctx, host, &old) => {
                Err(Stop::Dos(crate::dosfile::ERROR_DEVICE_NOT_MOUNTED))
            }
            _ => Err(Stop::Dos(crate::dosfile::ERROR_RENAME_ACROSS_DEVICES)),
        };
        if matches!(done, Err(Stop::Parked)) {
            return Err(Stop::Parked);
        }
        for target in [from, to].into_iter().flatten() {
            release(ctx, what, target)?;
        }
        let (res1, res2) = done?;
        Ok((res1, Some(res2 as i32)))
    })
}

/// Whether there is no volume for `name`, which [`served`] says is none of a
/// handler's.
fn on_no_volume<C: Cpu>(ctx: &HandlerContext<'_, C>, host: &Option<Vec<u8>>, name: &[u8]) -> bool {
    let name = guest_name(host.as_deref().unwrap_or(name));
    ctx.dos.on_no_volume(&name)
}

/// Where a name is, or for one on the runtime's own volumes the name it has
/// there if an assign led to it.
fn served(found: Flow<Target>) -> Flow<Result<Target, Option<Vec<u8>>>> {
    match found {
        Ok(target) => Ok(Ok(target)),
        Err(Stop::Host) => Ok(Err(None)),
        Err(Stop::Elsewhere(name)) => Ok(Err(Some(name))),
        Err(stop) => Err(stop),
    }
}

/// `SetProtection(name, mask)`, `SetFileDate(name, date)` and `SetOwner(name,
/// owner)`: `D2` goes in the fourth argument.
///
/// The date goes as the address it is: Kickstart 3.1 and 3.2 do that
/// (`fixtures/packetcalls`), though the *AmigaDOS Manual* has a BPTR there.
fn set<C: Cpu>(ctx: &mut HandlerContext<'_, C>, what: &str, action: u32) -> Handled {
    let args = [0, 0, 0, reg(ctx, 2), 0, 0, 0];
    on_path(ctx, what, action, args, 1, None)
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
    let mut comment = string(ctx, 2);
    // Too long for any handler, which is for the handler to say.
    comment.truncate(MAX_NAME);
    let more = Some((3, &comment[..]));
    on_path(ctx, "SetComment", ACTION_SET_COMMENT, [0; 7], 1, more)
}

/// `IsFileSystem(name)`.
pub(crate) fn is_file_system<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    let path = string(ctx, 1);
    if path == b"*" {
        // The console, wherever the current directory is.
        return Ok(false);
    }
    call(ctx, DOSFALSE, |ctx| {
        file_system(ctx, "IsFileSystem", &path).map(|(yes, error)| (yes, Some(error as i32)))
    })
}

/// Whether the handler behind `path` is a file system: one that does not know
/// the question is if its root can be locked (measured).
pub(crate) fn file_system<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    path: &[u8],
) -> Flow<(u32, u32)> {
    let target = find(ctx, what, path, Search::First)?;
    let answer = target_is_file_system(ctx, what, path, target);
    let answer = released_if_failed(ctx, what, target, answer)?;
    release(ctx, what, target)?;
    Ok(answer)
}

fn target_is_file_system<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    path: &[u8],
    target: Target,
) -> Flow<(u32, u32)> {
    let Target { port, lock, .. } = target;
    let (yes, error) = packet(ctx, what, port, ACTION_IS_FILESYSTEM, [0; 7], &[])?;
    if yes != 0 || error as i32 != crate::dosfile::ERROR_ACTION_NOT_KNOWN {
        return Ok((yes, error));
    }
    let colon = path.iter().position(|&c| c == b':');
    let root = &path[..colon.map_or(0, |colon| colon + 1)];
    let args = [lock, 0, crate::doslock::SHARED_LOCK as u32, 0, 0, 0, 0];
    let names = [(1, root)];
    let (root, error) = packet(ctx, what, port, ACTION_LOCATE_OBJECT, args, &names)?;
    if root == 0 {
        return Ok((DOSFALSE, error));
    }
    free_lock(ctx, what, root)?;
    Ok((DOSTRUE, 0))
}

/// Frees a lock, a handler's or one of the runtime's own, as a step.
pub(crate) fn free_lock<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    lock: u32,
) -> Flow<()> {
    let freed = step(ctx, |ctx| {
        let port = if in_flight(ctx) {
            0
        } else {
            match lock_port(ctx.dos, ctx.mem, lock) {
                Some(port) => port,
                None => {
                    ctx.dos.unlock(ctx.heap, addr_from_bptr(lock));
                    return Ok(Done::Pair(0, 0));
                }
            }
        };
        let args = [lock, 0, 0, 0, 0, 0, 0];
        send_names(ctx, what, port, ACTION_FREE_LOCK, args, &[]).map(|_| Done::Pair(0, 0))
    });
    match freed {
        Err(Stop::Dos(_)) => Ok(()),
        freed => freed.map(|_| ()),
    }
}

/// Fills the `FileInfoBlock` at `fib` by `ACTION_EXAMINE_OBJECT` or
/// `ACTION_EXAMINE_NEXT`, and gives the name and type. With `wanted`, the packet
/// is sent until that says yes to an entry.
pub(crate) fn examine_now<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    lock: u32,
    fib: u32,
    next: bool,
    wanted: impl Fn(&[u8], i32) -> bool,
) -> Flow<(Vec<u8>, i32)> {
    let action = if next {
        ACTION_EXAMINE_NEXT
    } else {
        ACTION_EXAMINE_OBJECT
    };
    loop {
        let port = if in_flight(ctx) {
            Some(0)
        } else {
            lock_port(ctx.dos, ctx.mem, lock)
        };
        if let Some(port) = port {
            let args = [lock, bptr_from_addr(fib), 0, 0, 0, 0, 0];
            let reply = send_names(ctx, what, port, action, args, &[])?;
            if reply.res1 == 0 {
                return Err(Stop::Dos(reply.res2 as i32));
            }
            fib_strings(ctx, fib);
        } else {
            // Where a soft link led to.
            let addr = addr_from_bptr(lock);
            let done = if next {
                ctx.dos.ex_next(ctx.mem, addr, fib)
            } else {
                ctx.dos.examine(ctx.mem, addr, fib)
            };
            done.map_err(Stop::Dos)?;
        }
        let name = read_c_string(ctx.mem, fib + FIB_STRINGS[0].0);
        let kind = ctx.mem.read_u32(fib + FIB_DIR_ENTRY_TYPE) as i32;
        if wanted(&name, kind) {
            return Ok((name, kind));
        }
    }
}

/// [`examine_now`] as a step.
pub(crate) fn examine_into<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    lock: u32,
    fib: u32,
    next: bool,
    wanted: impl Fn(&[u8], i32) -> bool,
) -> Flow<(Vec<u8>, i32)> {
    step(ctx, |ctx| {
        examine_now(ctx, what, lock, fib, next, wanted).map(|(name, kind)| Done::Object(name, kind))
    })
    .map(Done::object)
}

/// `NameFromLock(lock, buffer, size)`.
pub(crate) fn name_from_lock<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    let (lock, buffer, size) = (reg(ctx, 1), reg(ctx, 2), reg(ctx, 3));
    if !under_way(ctx) && lock_port(ctx.dos, ctx.mem, lock).is_none() {
        return Ok(false);
    }
    named(ctx, buffer, size, |ctx, fib| {
        lock_name(ctx, "NameFromLock", lock, size, fib)
    })
}

/// `NameFromFH(file, buffer, size)`.
pub(crate) fn name_from_fh<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    let what = "NameFromFH";
    let (file, buffer, size) = (reg(ctx, 1), reg(ctx, 2), reg(ctx, 3));
    let addr = addr_from_bptr(file);
    if !under_way(ctx) && handler_port(ctx, addr).is_none() {
        return Ok(false);
    }
    named(ctx, buffer, size, |ctx, fib| {
        let (port, id) = once(ctx, |ctx| {
            (
                handler_port(ctx, addr).unwrap_or(0),
                ctx.mem.read_u32(addr + FH_ARG1),
            )
        })?;
        let args = [id, 0, 0, 0, 0, 0, 0];
        let (parent, error) = packet(ctx, what, port, ACTION_PARENT_FH, args, &[])?;
        if parent == 0 {
            return Err(Stop::Dos(error as i32));
        }
        let name = step(ctx, |ctx| {
            let args = [id, bptr_from_addr(fib), 0, 0, 0, 0, 0];
            let reply = send_names(ctx, what, port, ACTION_EXAMINE_FH, args, &[])?;
            if reply.res1 == 0 {
                return Err(Stop::Dos(reply.res2 as i32));
            }
            fib_strings(ctx, fib);
            let name = read_c_string(ctx.mem, fib + FIB_STRINGS[0].0);
            Ok(Done::Object(name, 0))
        });
        let dir = match name {
            Err(Stop::Dos(code)) => Err(Stop::Dos(code)),
            Err(stop) => return Err(stop),
            Ok(name) => match lock_name(ctx, what, parent, size, fib) {
                Err(Stop::Dos(code)) => Err(Stop::Dos(code)),
                dir => Ok((dir?, name.object().0)),
            },
        };
        free_lock(ctx, what, parent)?;
        let (mut path, name) = dir?;
        let dir_len = path.len();
        if !path.ends_with(b":") {
            path.push(b'/');
        }
        path.extend(name);
        if path.len() >= size as usize {
            // AddPart() leaves what is there alone if there is no room.
            path.truncate(dir_len);
            write_c_string(ctx.mem, buffer, &path);
            return Err(Stop::Elsewhere(Vec::new()));
        }
        Ok(path)
    })
}

/// Runs `find`, which gives a name, with a `FileInfoBlock` to use, and puts the
/// name in the buffer; if there is none, an empty one.
fn named<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    buffer: u32,
    size: u32,
    find: impl FnOnce(&mut HandlerContext<'_, C>, u32) -> Flow<Vec<u8>>,
) -> Handled {
    call(ctx, DOSFALSE, |ctx| {
        let fib = alloc(ctx, crate::doslock::FIB_SIZE)?;
        let found = find(ctx, fib);
        if !matches!(found, Err(Stop::Parked)) {
            let _ = ctx.heap.free(fib);
        }
        match found {
            Ok(name) => {
                write_c_string(ctx.mem, buffer, &name);
                Ok((DOSTRUE, Some(0)))
            }
            // The buffer has what fits.
            Err(Stop::Elsewhere(_)) => Err(Stop::Dos(crate::dospattern::ERROR_LINE_TOO_LONG)),
            Err(Stop::Dos(code)) => {
                if size > 0 {
                    ctx.mem.write_u8(buffer, 0);
                }
                Err(Stop::Dos(code))
            }
            Err(stop) => Err(stop),
        }
    })
}

/// The whole name of what a handler's `lock` is on, if it fits in `size` bytes
/// with its NUL: up through the parents to the root, whose name is that of the
/// volume on the device list.
///
/// The packets are those of Kickstart 3.1 and 3.2, which also notice that the
/// name won't fit where this does. If `ACTION_EXAMINE_OBJECT` fails they leave
/// the last lock behind, and this doesn't.
pub(crate) fn lock_name<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    lock: u32,
    size: u32,
    fib: u32,
) -> Flow<Vec<u8>> {
    let (port, _) = once(ctx, |ctx| {
        (lock_port(ctx.dos, ctx.mem, lock).unwrap_or(0), 0)
    })?;
    let args = |lock| [lock, 0, 0, 0, 0, 0, 0];
    let (mut lock, error) = packet(ctx, what, port, ACTION_COPY_DIR, args(lock), &[])?;
    if lock == 0 {
        return Err(Stop::Dos(error as i32));
    }
    let mut path = Vec::new();
    loop {
        let (parent, error) = packet(ctx, what, port, ACTION_PARENT, args(lock), &[])?;
        if parent == 0 && error != 0 {
            free_lock(ctx, what, lock)?;
            return Err(Stop::Dos(error as i32));
        }
        if parent == 0 {
            break;
        }
        let first = path.is_empty();
        let examined = match examine_into(ctx, what, lock, fib, false, |_, _| true) {
            Ok((mut name, _)) => {
                if !first {
                    name.push(b'/');
                }
                name.append(&mut path);
                path = name;
                // The first has to leave a byte more.
                let room = if first { 5 } else { 4 };
                if path.len() + room > size as usize {
                    Err(crate::dospattern::ERROR_LINE_TOO_LONG)
                } else {
                    Ok(())
                }
            }
            Err(Stop::Dos(code)) => Err(code),
            Err(stop) => return Err(stop),
        };
        if let Err(code) = examined {
            free_lock(ctx, what, parent)?;
            free_lock(ctx, what, lock)?;
            return Err(Stop::Dos(code));
        }
        free_lock(ctx, what, lock)?;
        lock = parent;
    }
    let (mut name, _) = step(ctx, |ctx| {
        let volume = lock_volume(ctx.mem, lock);
        let name = if volume == 0 {
            Vec::new()
        } else {
            crate::dosdev::latin1_bytes(&crate::dosdevlist::entry_name(ctx.mem, volume))
        };
        Ok(Done::Object(name, 0))
    })?
    .object();
    free_lock(ctx, what, lock)?;
    if name.is_empty() {
        return Err(Stop::Dos(crate::doshandler::ERROR_DEVICE_NOT_MOUNTED));
    }
    name.push(b':');
    name.append(&mut path);
    if name.len() >= size as usize {
        return Err(Stop::Dos(crate::dospattern::ERROR_LINE_TOO_LONG));
    }
    Ok(name)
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
    process_field(ctx, crate::exectask::PR_CURRENT_DIR_OFFSET)
}

/// `pr_HomeDir`, 0 for a task that is no process.
pub(crate) fn home_dir_lock<C: Cpu>(ctx: &HandlerContext<'_, C>) -> u32 {
    process_field(ctx, crate::exectask::PR_HOMEDIR_OFFSET)
}

fn process_field<C: Cpu>(ctx: &HandlerContext<'_, C>, offset: u32) -> u32 {
    let task = ctx.current_task;
    if ctx.mem.read_u8(task + crate::execlist::LN_TYPE) != crate::exectask::NT_PROCESS {
        return 0;
    }
    ctx.mem.read_u32(task + offset)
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
    filled(ctx, &answer, fib);
    Ok(finish(ctx, &answer, DOSFALSE))
}

/// `ExamineFH(file, fib)`.
pub(crate) fn examine_fh<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    let (file, fib) = (reg(ctx, 1), reg(ctx, 2));
    let args = [bptr_from_addr(fib), 0];
    let answer = on_file(ctx, "ExamineFH", file, ACTION_EXAMINE_FH, args)?;
    filled(ctx, &answer, fib);
    Ok(finish(ctx, &answer, DOSFALSE))
}

/// Makes C strings of the BSTRs a handler put in the `FileInfoBlock`.
fn fib_strings<C: Cpu>(ctx: &mut HandlerContext<'_, C>, fib: u32) {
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

/// [`fib_strings`] if the handler filled the block.
fn filled<C: Cpu>(ctx: &mut HandlerContext<'_, C>, answer: &Answer, fib: u32) {
    if matches!(answer, Answer::Reply(reply) if reply.res1 != 0) {
        fib_strings(ctx, fib);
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
    let handled = call(ctx, 0, |ctx| {
        let file = open_file(ctx, "Open", &name, None, action)?;
        release(ctx, "Open", file.target)?;
        Ok((bptr_from_addr(file.handle), Some(file.error)))
    })?;
    if handled && !under_way(ctx) {
        let name = String::from_utf8_lossy(&name);
        *ctx.call_detail = Some(if ctx.cpu.data_register(DataRegister(0)) != 0 {
            format!("file {name:?} -> ok")
        } else {
            let code = ctx.dos.io_err();
            format!("file {name:?} -> FAILED (IoErr {code})")
        });
    }
    Ok(handled)
}

/// A file [`open_file`] opened.
pub(crate) struct OpenedFile {
    /// The address of its `FileHandle`.
    pub handle: u32,
    /// `dp_Res2` of the packet that opened it.
    pub error: i32,
    /// Where it is, with any soft links followed; the caller's to [`release`].
    pub target: Target,
    pub path: Vec<u8>,
}

/// In which directories of an assign `Open()` looks, by its packet (measured on
/// Kickstart 3.1 and 3.2).
pub(crate) fn open_search(action: u32) -> Search {
    match action as i32 {
        MODE_NEWFILE => Search::First,
        MODE_READWRITE => Search::Parent,
        _ => Search::Object,
    }
}

/// Opens a file of a handler as part of a longer call; `target` is where `name`
/// is, or `None` to look for it. `action` is one of the three packets that do.
pub(crate) fn open_file<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    name: &[u8],
    target: Option<Target>,
    action: u32,
) -> Flow<OpenedFile> {
    let search = open_search(action);
    // Found first, so that there is no handle to free if it is not a handler's.
    let target = match target {
        Some(target) => target,
        None => find(ctx, what, name, search)?,
    };
    let handle = step(ctx, |ctx| match new_handle(ctx, target.port) {
        Some(handle) => Ok(Done::Pair(handle, 0)),
        None => Err(Stop::Dos(crate::dosfile::ERROR_NO_FREE_STORE)),
    });
    let (handle, _) = released_if_failed(ctx, what, target, handle)?.pair();
    let mut path = name.to_vec();
    let opened = following(
        ctx,
        what,
        name,
        Some(target),
        search,
        |ctx, target, name| {
            path = name.to_vec();
            once(ctx, |ctx| {
                ctx.mem.write_u32(handle + FH_TYPE, target.port);
                (0, 0)
            })?;
            let args = [bptr_from_addr(handle), target.lock, 0, 0, 0, 0, 0];
            packet(ctx, what, target.port, action, args, &[(2, name)])
        },
    );
    match opened {
        Err(Stop::Parked) => Err(Stop::Parked),
        Ok(((res1, res2), target)) if res1 != 0 => {
            once(ctx, |ctx| {
                ctx.dos.handlers.files.insert(handle);
                (0, 0)
            })?;
            Ok(OpenedFile {
                handle,
                error: res2 as i32,
                target,
                path,
            })
        }
        failed => {
            once(ctx, |ctx| {
                let _ = ctx.heap.free(handle);
                (0, 0)
            })?;
            let (answer, target) = failed?;
            release(ctx, what, target)?;
            match answer {
                // Only here: the others leave the handler's error.
                (_, code) if code as i32 == ERROR_IS_SOFT_LINK => {
                    Err(Stop::Dos(ERROR_TOO_MANY_LEVELS))
                }
                (_, code) => Err(Stop::Dos(code as i32)),
            }
        }
    }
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
    if !in_flight(ctx) && is_handlers_nil(ctx, file) {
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

/// Whether the handle is on `NIL:`, which reads as empty and takes any data: the
/// runtime's own, or one [`open`] made whose handler set `fh_Type` to NULL
/// (*AmigaDOS Manual*, `struct FileHandle`).
pub(crate) fn is_nil<C: Cpu>(ctx: &HandlerContext<'_, C>, file: u32) -> bool {
    ctx.dos.is_null(addr_from_bptr(file)) || is_handlers_nil(ctx, file)
}

/// [`is_nil`] of a handle [`open`] made.
fn is_handlers_nil<C: Cpu>(ctx: &HandlerContext<'_, C>, file: u32) -> bool {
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

/// Has the handlers close the files that `UnLoadSeg` left to them (see
/// [`crate::doshandler::Handlers::to_close`]).
pub(crate) fn close_left<C: Cpu>(ctx: &mut HandlerContext<'_, C>) {
    for addr in std::mem::take(&mut ctx.dos.handlers.to_close) {
        close_later(ctx, addr);
    }
}

pub(crate) fn forget_handle<C: Cpu>(ctx: &mut HandlerContext<'_, C>, addr: u32) {
    ctx.dos.empty_read_buffer(addr);
    ctx.dos.read_fills.remove(&addr);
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

/// `Seek(file, position, mode)`: from where the program has read to, as far as
/// going back gets there.
pub(crate) fn seek<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    let (file, to) = (reg(ctx, 1), [reg(ctx, 2), reg(ctx, 3)]);
    let addr = addr_from_bptr(file);
    if !under_way(ctx) && handler_port(ctx, addr).is_none() {
        return Ok(false);
    }
    call(ctx, u32::MAX, |ctx| {
        let unread = unread_step(ctx, addr)?.unwrap_or(0);
        if unread != 0 {
            let _ = caught(seek_step(ctx, file, back(unread)))?;
        }
        let done = caught(seek_step(ctx, file, to))?;
        ctx.dos.empty_read_buffer(addr);
        let (res1, res2) = done.map_err(Stop::Dos)?;
        Ok((res1, Some(res2 as i32)))
    })
}

/// An `ACTION_SEEK` as a step: `dp_Res1` and `dp_Res2`.
fn seek_step<C: Cpu>(ctx: &mut HandlerContext<'_, C>, file: u32, to: [u32; 2]) -> Flow<(u32, u32)> {
    step(ctx, |ctx| {
        match on_file(ctx, "Seek", file, ACTION_SEEK, to)? {
            Answer::Host => Err(Stop::Host),
            Answer::Parked => Err(Stop::Parked),
            Answer::Failed(code) => Err(Stop::Dos(code)),
            Answer::Reply(reply) => Ok(Done::Pair(reply.res1, reply.res2)),
        }
    })
    .map(Done::pair)
}

/// The arguments of a `Seek` back by `count` bytes.
fn back(count: u32) -> [u32; 2] {
    [count.wrapping_neg(), crate::dosfile::OFFSET_CURRENT as u32]
}

/// `Flush(file)`, where it may have to go back.
pub(crate) fn flush<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Handled {
    let file = reg(ctx, 1);
    let addr = addr_from_bptr(file);
    if !under_way(ctx) && handler_port(ctx, addr).is_none() {
        return Ok(false);
    }
    call(ctx, u32::MAX, |ctx| {
        let error = match unread_step(ctx, addr)? {
            None => None,
            Some(unread) => Some(match caught(seek_step(ctx, file, back(unread)))? {
                Ok((u32::MAX, error)) => error as i32,
                Ok(_) => 0,
                Err(error) => error,
            }),
        };
        ctx.dos.empty_read_buffer(addr);
        Ok((DOSTRUE, error))
    })
}

/// [`crate::dosfile::DosState::unread_bytes`] as a step: another task may read from the
/// handle while this one waits.
fn unread_step<C: Cpu>(ctx: &mut HandlerContext<'_, C>, addr: u32) -> Flow<Option<u32>> {
    let (read, unread) = once(ctx, |ctx| match ctx.dos.unread_bytes(addr) {
        Some(unread) => (1, unread as u32),
        None => (0, 0),
    })?;
    Ok((read != 0).then_some(unread))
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
    if matches!(action, ACTION_READ | ACTION_WRITE) && !in_flight(ctx) && is_handlers_nil(ctx, file)
    {
        let done = if action == ACTION_READ { 0 } else { args[1] };
        ctx.cpu.set_data_register(DataRegister(0), done);
        return Ok(true);
    }
    let answer = on_file(ctx, what, file, action, args)?;
    Ok(finish(ctx, &answer, u32::MAX))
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
