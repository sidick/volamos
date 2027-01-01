//! Programs on the volume of a handler process (issue #115): `LoadSeg()` from
//! one, and what `System()`, `Execute()` and `Run` need of it to start a command
//! there.
//!
//! A file is read with `ACTION_FINDINPUT`, `ACTION_READ` and `ACTION_END`, whole
//! and then taken apart as one from anywhere else is ([`crate::dosseg`]). A real
//! `LoadSeg()` reads it hunk by hunk, so its reads are others; the packets that
//! open and close it are the same, and so is that a read of fewer bytes than
//! were asked for, with more of the file to come, is an error with `IoErr()` 0
//! (measured on Kickstart 3.1 and 3.2 with `fixtures/runcalls`).
//!
//! # Commands
//!
//! `System()` normally runs a command in guest memory of its own. A handler
//! can't be reached from there: it is a process, with its port, its locks and
//! its file handles, in the memory of the program that uses it. So once there is
//! a device on the list that is not the runtime's own
//! ([`crate::dosdevlist::has_guest_entries`]), a command is a process of this
//! runtime, whichever volume it comes from, and the caller waits for it.
//!
//! It has what the Shell gives one (measured with the same fixture): a lock of
//! its own on the caller's current directory, the program's directory as
//! its home (`PROGDIR:`), and redirections and `SYS_Output` that may be files of a
//! handler. It is looked for where the Shell looks: the current directory, the
//! command path, `C:`.
//!
//! # Limits
//!
//! `OpenLibrary()` and `OpenDevice()` load from a handler's volume, but
//! `--libs-dir` can't name a directory there.
//! `CreateNewProc()` with `NP_Cli` leaves directories of a handler out of the
//! command path it copies.

use crate::cpu::Cpu;
use crate::dispatch::HandlerContext;
use crate::dosfile::{
    ERROR_FILE_NOT_OBJECT, ERROR_OBJECT_NOT_FOUND, ERROR_OBJECT_WRONG_TYPE, MODE_OLDFILE,
    OFFSET_CURRENT, OFFSET_END,
};
use crate::dosfilepkt::{
    ACTION_COPY_DIR, ACTION_END, ACTION_LOCATE_OBJECT, ACTION_READ, ACTION_SEEK, FH_ARG1,
    OpenedFile, forget_handle, lock_port, open_file, open_search,
};
use crate::dosseg::Look;
use crate::dossteps::{
    Done, Flow, Search, Stop, Target, caught, find, once, packet, packet_with, release,
    released_if_failed, step,
};
use crate::guestmem::{addr_from_bptr, bptr_from_addr, guest_name};
use crate::memory::AddressSpace;

/// How much of a file is asked for at a time.
const CHUNK: u32 = 32 * 1024;

/// The most directories of a command path that are looked at, which may be a
/// ring.
const MAX_PATH: usize = 1024;

/// A program that was loaded to be started.
pub(crate) struct Program {
    pub seglist: u32,
    /// A lock on the directory it is in, a BPTR; 0 for none.
    pub home: u32,
}

/// `LoadSeg(name)`: the seglist. [`Stop::Host`] if `name` is not on a handler's
/// volume.
pub(crate) fn load_seg<C: Cpu>(ctx: &mut HandlerContext<'_, C>, name: &[u8]) -> Flow<u32> {
    let (seglist, file) = load(ctx, "LoadSeg", name, None)?;
    release(ctx, "LoadSeg", file.target)?;
    seglist.map_err(|bad| {
        Stop::Dos(match bad {
            Bad::NotAProgram => ERROR_OBJECT_WRONG_TYPE,
            Bad::Error(code) => code,
        })
    })
}

/// Loads the library or device `name` if it is on a handler's volume: in
/// `assign`, `LIBS:` or `DEVS:`, or else where the name alone leads. `None` leaves
/// it to the runtime's own volumes, which may have it in an assign of theirs.
pub(crate) fn load_module<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    assign: &str,
    name: &str,
) -> Flow<Option<u32>> {
    let given = crate::dosdev::latin1_bytes(name);
    let mut paths = vec![given.clone()];
    if !name.contains(':') {
        paths.insert(0, [assign.as_bytes(), &given[..]].concat());
    }
    for path in paths {
        match caught(load(ctx, "LoadSeg", &path, None)) {
            Ok(Ok((Ok(seglist), file))) => {
                release(ctx, "LoadSeg", file.target)?;
                return Ok(Some(seglist));
            }
            Ok(Ok((Err(bad), file))) => {
                release(ctx, "LoadSeg", file.target)?;
                return Err(Stop::Dos(match bad {
                    Bad::NotAProgram => ERROR_FILE_NOT_OBJECT,
                    Bad::Error(code) => code,
                }));
            }
            // Not there.
            Ok(Err(_)) => {}
            // A link from there to a volume of the runtime's own.
            Err(Stop::Elsewhere(target)) => {
                let loaded = caught(step(ctx, |ctx| {
                    let target = guest_name(&target);
                    let seglist = ctx.dos.load_seg(ctx.heap, ctx.mem, &target);
                    Ok(Done::Pair(seglist.map_err(Stop::Dos)?, 0))
                }))?;
                match loaded.map(Done::pair) {
                    Ok((seglist, _)) => return Ok(Some(seglist)),
                    Err(code) if is_missing(code) => {}
                    Err(code) => return Err(Stop::Dos(code)),
                }
            }
            Err(Stop::Host) => {
                let (found, _) = once(ctx, |ctx| {
                    let path = guest_name(&path);
                    let vfs = ctx.dos.vfs.as_ref();
                    let exists = crate::vfs::ResolveMode::MustExist;
                    let host = vfs.and_then(|vfs| vfs.resolve(&path, exists).ok());
                    (host.is_some_and(|host| host.is_file()).into(), 0)
                })?;
                if found != 0 {
                    return Ok(None);
                }
            }
            Err(stop) => return Err(stop),
        }
    }
    Ok(None)
}

/// Why a file that could be opened was not loaded.
enum Bad {
    /// It does not begin as a program does.
    NotAProgram,
    Error(i32),
}

/// Loads the program `name`, which is relative to `target` if that is given: its
/// seglist, and where it was found, which is the caller's to [`release`]. An error to open it is the call's; the inner
/// one is a file that is no program or can't be read.
fn load<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    name: &[u8],
    target: Option<Target>,
) -> Flow<(Result<u32, Bad>, OpenedFile)> {
    let file = open_file(ctx, what, name, target, MODE_OLDFILE as u32)?;
    let (port, id) = once(ctx, |ctx| {
        (file.target.port, ctx.mem.read_u32(file.handle + FH_ARG1))
    })?;
    let read = caught(read_all(ctx, what, port, id, None))?;
    let task = ctx.current_task;
    // The seglist, and whether the file stays open with it.
    let loaded = caught(step(ctx, |ctx| {
        let bytes = ctx.dos.handlers.loads.remove(&task).unwrap_or_default();
        read.map_err(Stop::Dos)?;
        if !crate::loader::is_hunk_file(&bytes) {
            return Ok(Done::Pair(0, 0));
        }
        let handle = bptr_from_addr(file.handle);
        ctx.dos
            .load_seg_from_bytes(ctx.heap, ctx.mem, &guest_name(name), bytes, handle)
            .map(|(seglist, overlaid)| Done::Pair(seglist, overlaid.into()))
            .map_err(Stop::Dos)
    }))?
    .map(Done::pair);
    if !matches!(loaded, Ok((_, 1))) {
        let end = [id, 0, 0, 0, 0, 0, 0];
        // Whatever it says to that: the program is loaded, or is not.
        let _ = caught(packet(ctx, what, port, ACTION_END, end, &[]))?;
        once(ctx, |ctx| {
            forget_handle(ctx, file.handle);
            (0, 0)
        })?;
    }
    let seglist = match loaded {
        Ok((0, _)) => Err(Bad::NotAProgram),
        Ok((seglist, _)) => Ok(seglist),
        Err(code) => Err(Bad::Error(code)),
    };
    Ok((seglist, file))
}

/// Reads a file into [`crate::doshandler::Handlers::loads`]: to its end, but no
/// further than its start if that is not a program's. With a `limit` it is a file of
/// any kind, which is `ERROR_OBJECT_WRONG_TYPE` if it is longer, and may come in
/// pieces of any size.
pub(crate) fn read_all<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    port: u32,
    file: u32,
    limit: Option<usize>,
) -> Flow<()> {
    let task = ctx.current_task;
    let buffer = crate::dossteps::alloc(ctx, CHUNK)?;
    let args = [file, buffer, CHUNK, 0, 0, 0, 0];
    let mut short = false;
    let mut is_program = false;
    let mut total = 0;
    let result = loop {
        let read = packet_with(ctx, what, port, ACTION_READ, args, &[], |ctx, reply| {
            // Never more than there is room for, whatever the handler says.
            let len = (reply.res1 as i32).clamp(0, CHUNK as i32) as u32;
            let bytes = ctx.dos.handlers.loads.entry(task).or_default();
            bytes.extend((0..len).map(|i| ctx.mem.read_u8(buffer + i)));
        });
        match caught(read)? {
            Err(code) => break Err(code),
            Ok((len, error)) if (len as i32) < 0 => break Err(error as i32),
            Ok((0, _)) => break Ok(()),
            Ok(_) if short => break Err(0),
            Ok((len, _)) => {
                short = len < CHUNK && limit.is_none();
                total += len as usize;
            }
        }
        if let Some(limit) = limit {
            if total > limit {
                break Err(ERROR_OBJECT_WRONG_TYPE);
            }
            continue;
        }
        if !is_program {
            let (enough, program) = once(ctx, |ctx| {
                let bytes = ctx.dos.handlers.loads.get(&task);
                let bytes = bytes.map_or(&[][..], |bytes| bytes);
                let program = crate::loader::is_hunk_file(bytes);
                ((bytes.len() >= 4).into(), program.into())
            })?;
            is_program = program != 0;
            if enough != 0 && !is_program {
                break Ok(());
            }
        }
    };
    crate::dossteps::free(ctx, buffer)?;
    result.map_err(Stop::Dos)
}

/// The part of a path that names the directory: all before the last `/`, or up
/// to the colon. A `/` that means a parent directory stays.
fn directory(path: &[u8]) -> &[u8] {
    let Some(at) = path.iter().rposition(|&c| c == b'/' || c == b':') else {
        return b"";
    };
    let parent = path[at] == b':' || at == 0 || matches!(path[at - 1], b'/' | b':');
    &path[..at + usize::from(parent)]
}

/// Whether an error means that a command is not there, and may be elsewhere.
pub(crate) fn is_missing(code: i32) -> bool {
    matches!(
        code,
        ERROR_OBJECT_NOT_FOUND | ERROR_OBJECT_WRONG_TYPE | crate::dosfile::ERROR_DEVICE_NOT_MOUNTED
    )
}

/// Loads a command from a handler's volume, and locks its directory. An error to
/// open it, but not one after that, is the inner one.
fn command_at<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    name: &[u8],
    target: Option<Target>,
) -> Flow<Result<Program, i32>> {
    let (seglist, file) = match caught(load(ctx, what, name, target))? {
        Ok(loaded) => loaded,
        Err(code) => return Ok(Err(code)),
    };
    let seglist = seglist.map_err(|bad| {
        Stop::Dos(match bad {
            Bad::NotAProgram => ERROR_FILE_NOT_OBJECT,
            Bad::Error(code) => code,
        })
    });
    let seglist = released_if_failed(ctx, what, file.target, seglist)?;
    let args = [
        file.target.lock,
        0,
        crate::doslock::SHARED_LOCK as u32,
        0,
        0,
        0,
        0,
    ];
    let names: &[(usize, &[u8])] = &[(1, directory(&file.path))];
    let port = file.target.port;
    let home = caught(packet(ctx, what, port, ACTION_LOCATE_OBJECT, args, names))?;
    release(ctx, what, file.target)?;
    Ok(Ok(Program {
        seglist,
        home: home.map_or(0, |(lock, _)| lock),
    }))
}

/// [`command_at`] for one of the runtime's own volumes.
fn host_command<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    program: &str,
    look: Look,
) -> Flow<Result<Program, i32>> {
    let loaded = caught(step(ctx, |ctx| {
        let source = ctx.dos.resolve_command(program, look).map_err(Stop::Dos)?;
        Ok(match ctx.dos.load_command(ctx.heap, ctx.mem, &source) {
            Ok((seglist, home)) => Done::Pair(seglist, home),
            // One that is there and can't be loaded: no seglist is 0.
            Err(code) => Done::Pair(0, code as u32),
        })
    }))?;
    match loaded.map(Done::pair) {
        Ok((0, code)) => Err(Stop::Dos(code as i32)),
        Ok((seglist, home)) => Ok(Ok(Program { seglist, home })),
        Err(code) => Ok(Err(code)),
    }
}

/// Finds and loads the command `program`, as the Shell does.
pub(crate) fn command<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    program: &str,
) -> Flow<Program> {
    let name = crate::dosdev::latin1_bytes(program);
    let anywhere = program.contains(':');
    let (guests, _) = once(ctx, |ctx| {
        let guests = crate::dosdevlist::has_guest_entries(ctx.mem, ctx.dos);
        (guests.into(), 0)
    })?;
    if anywhere || guests == 0 {
        let found = match command_at(ctx, what, &name, None) {
            Err(Stop::Host) => host_command(ctx, program, Look::Everywhere),
            Err(Stop::Elsewhere(name)) => host_command(ctx, &guest_name(&name), Look::Everywhere),
            found => found,
        };
        return found?.map_err(Stop::Dos);
    }
    // The current directory.
    let mut error = ERROR_OBJECT_NOT_FOUND;
    let here = match command_at(ctx, what, &name, None) {
        Err(Stop::Host) => host_command(ctx, program, Look::Here),
        Err(Stop::Elsewhere(name)) => host_command(ctx, &guest_name(&name), Look::Everywhere),
        found => found,
    };
    match here? {
        Ok(program) => return Ok(program),
        Err(code) if is_missing(code) => {}
        Err(code) => error = code,
    }
    // The command path, but not for a path from the current directory.
    if !program.contains('/') {
        for lock in command_path(ctx)? {
            let found = match port_of(ctx, lock)? {
                Some(port) => command_at(ctx, what, &name, Some(Target::at(port, lock))),
                None => host_command(ctx, program, Look::In(lock)),
            };
            // One that can't be used is passed over, as the Shell does.
            if let Ok(Ok(program)) = caught(found)? {
                return Ok(program);
            }
        }
    }
    let mut in_c = b"C:".to_vec();
    in_c.extend_from_slice(&name);
    let found = match command_at(ctx, what, &in_c, None) {
        Err(Stop::Host) => host_command(ctx, program, Look::InC),
        Err(Stop::Elsewhere(name)) => host_command(ctx, &guest_name(&name), Look::Everywhere),
        found => found,
    };
    found?.map_err(|code| Stop::Dos(if is_missing(code) { error } else { code }))
}

/// The locks of the caller's command path (`cli_CommandDir`).
fn command_path<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Flow<Vec<u32>> {
    let (mut node, _) = once(ctx, |ctx| {
        let task = ctx.current_task;
        let head = match crate::exectask::process_cli(ctx.mem, task) {
            0 => 0,
            cli => ctx
                .mem
                .read_u32(cli + crate::exectask::CLI_COMMAND_DIR_OFFSET),
        };
        (head, 0)
    })?;
    let mut locks = Vec::new();
    while node != 0 && locks.len() < MAX_PATH {
        let (next, lock) = once(ctx, |ctx| {
            let at = addr_from_bptr(node);
            (ctx.mem.read_u32(at), ctx.mem.read_u32(at + 4))
        })?;
        locks.push(lock);
        node = next;
    }
    locks.retain(|&lock| lock != 0);
    Ok(locks)
}

/// [`lock_port`] as a step: another task may unlock it while this one waits.
fn port_of<C: Cpu>(ctx: &mut HandlerContext<'_, C>, lock: u32) -> Flow<Option<u32>> {
    let (port, _) = once(ctx, |ctx| {
        (lock_port(ctx.dos, ctx.mem, lock).unwrap_or(0), 0)
    })?;
    Ok((port != 0).then_some(port))
}

/// New locks on the directories of the caller's command path, for the command's
/// own. One that can't be locked is left out.
pub(crate) fn copy_command_path<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
) -> Flow<Vec<u32>> {
    let mut copies = Vec::new();
    for lock in command_path(ctx)? {
        let copy = match port_of(ctx, lock)? {
            Some(port) => {
                let args = [lock, 0, 0, 0, 0, 0, 0];
                caught(packet(ctx, what, port, ACTION_COPY_DIR, args, &[]))?
            }
            None => caught(once(ctx, |ctx| {
                let dir = ctx.dos.name_from_lock(addr_from_bptr(lock));
                let copy = dir.and_then(|dir| {
                    let shared = crate::doslock::SHARED_LOCK;
                    ctx.dos.lock(ctx.heap, ctx.mem, &dir, shared)
                });
                (copy.unwrap_or(0), 0)
            }))?,
        };
        copies.extend(copy.ok().map(|(copy, _)| copy).filter(|&copy| copy != 0));
    }
    Ok(copies)
}

/// A lock of a new process's own on the caller's current directory, a BPTR, if
/// that is a handler's.
pub(crate) fn inherited_dir<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    stack_size: u32,
) -> Flow<Option<u32>> {
    use crate::dospipe::Outcome;
    let (lock, _) = step(ctx, |ctx| {
        match crate::dosfilepkt::inherited_dir(ctx, what, stack_size)? {
            Outcome::Switched => Err(Stop::Parked),
            Outcome::Done(lock) => Ok(Done::Pair(lock.ok().flatten().unwrap_or(0), 0)),
        }
    })?
    .pair();
    Ok((lock != 0).then_some(lock))
}

/// The same on its home directory (`PROGDIR:`), which `CreateNewProc()` copies
/// too if it is given none (NDK 3.2 `dostags.h`, `NP_HomeDir`).
pub(crate) fn inherited_home<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
) -> Flow<Option<u32>> {
    let (lock, _) = once(ctx, |ctx| (crate::dosfilepkt::home_dir_lock(ctx), 0))?;
    let Some(port) = port_of(ctx, lock)? else {
        return Ok(None);
    };
    let args = [lock, 0, 0, 0, 0, 0, 0];
    let copy = caught(packet(ctx, what, port, ACTION_COPY_DIR, args, &[]))?;
    Ok(copy.ok().map(|(copy, _)| copy).filter(|&copy| copy != 0))
}

/// A lock on the directory `name`, a BPTR, or `None` if it is none: for the name of a
/// directory as a command.
pub(crate) fn lock_directory<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    name: &str,
) -> Flow<Option<u32>> {
    let shared = crate::doslock::SHARED_LOCK;
    let path = crate::dosdev::latin1_bytes(name);
    let sent = crate::dossteps::following(
        ctx,
        what,
        &path,
        None,
        Search::Object,
        |ctx, target, path| {
            let args = [target.lock, 0, shared as u32, 0, 0, 0, 0];
            let names = [(1, path)];
            packet(ctx, what, target.port, ACTION_LOCATE_OBJECT, args, &names)
        },
    );
    let elsewhere = match sent {
        Ok(((lock, _), target)) => {
            release(ctx, what, target)?;
            return if lock == 0 {
                Ok(None)
            } else {
                only_directory(ctx, what, lock)
            };
        }
        Err(Stop::Host) => name.to_string(),
        Err(Stop::Elsewhere(name)) => guest_name(&name),
        Err(Stop::Dos(_)) => return Ok(None),
        Err(stop) => return Err(stop),
    };
    let (lock, _) = once(ctx, |ctx| {
        let lock = ctx.dos.lock(ctx.heap, ctx.mem, &elsewhere, shared);
        (lock.unwrap_or(0), 0)
    })?;
    if lock == 0 {
        return Ok(None);
    }
    only_directory(ctx, what, lock)
}

/// `lock` if it is on a directory; otherwise it is freed.
fn only_directory<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    lock: u32,
) -> Flow<Option<u32>> {
    let fib = crate::dossteps::alloc(ctx, crate::doslock::FIB_SIZE)?;
    let examined = crate::dosfilepkt::examine_into(ctx, what, lock, fib, false, |_, _| true);
    let examined = caught(examined)?;
    crate::dossteps::free(ctx, fib)?;
    if examined.is_ok_and(|(_, kind)| kind > 0) {
        return Ok(Some(lock));
    }
    unlock(ctx, what, lock)?;
    Ok(None)
}

/// Frees a lock of a handler or of the runtime's own volumes, as a step.
pub(crate) fn unlock<C: Cpu>(ctx: &mut HandlerContext<'_, C>, what: &str, lock: u32) -> Flow<()> {
    if port_of(ctx, lock)?.is_some() {
        return crate::dosfilepkt::free_lock(ctx, what, lock);
    }
    once(ctx, |ctx| {
        ctx.dos.unlock(ctx.heap, addr_from_bptr(lock));
        (0, 0)
    })
    .map(|_| ())
}

/// Opens a file for a redirection, at its end if it is to be `append`ed to: the
/// BPTR of its handle. If that fails nothing is left open.
pub(crate) fn open_stream<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    name: &str,
    mode: i32,
    append: bool,
) -> Flow<u32> {
    let path = crate::dosdev::latin1_bytes(name);
    let elsewhere = match place_of(ctx, what, &path, open_search(mode as u32)) {
        Err(Stop::Elsewhere(name)) => guest_name(&name),
        Err(stop) => return Err(stop),
        Ok(None) => name.to_string(),
        Ok(Some(target)) => match open_file(ctx, what, &path, Some(target), mode as u32) {
            Err(Stop::Elsewhere(name)) => guest_name(&name),
            Err(stop) => return Err(stop),
            Ok(file) => {
                release(ctx, what, file.target)?;
                if append {
                    let sought = seek(ctx, what, file.handle, 0, OFFSET_END);
                    if let Err(code) = caught(sought)? {
                        close(ctx, bptr_from_addr(file.handle))?;
                        return Err(Stop::Dos(code));
                    }
                }
                return Ok(bptr_from_addr(file.handle));
            }
        },
    };
    let (handle, _) = step(ctx, |ctx| {
        let handle = ctx
            .dos
            .open(ctx.heap, ctx.mem, &elsewhere, mode)
            .map_err(Stop::Dos)?;
        if append && let Err(code) = ctx.dos.seek(addr_from_bptr(handle), 0, OFFSET_END) {
            ctx.dos.close(ctx.heap, addr_from_bptr(handle));
            return Err(Stop::Dos(code));
        }
        Ok(Done::Pair(handle, 0))
    })?
    .pair();
    Ok(handle)
}

/// [`find`], with `None` for the runtime's own volumes and the console.
fn place_of<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    path: &[u8],
    search: Search,
) -> Flow<Option<Target>> {
    if path == b"*" {
        return Ok(None);
    }
    match find(ctx, what, path, search) {
        Ok(target) => Ok(Some(target)),
        Err(Stop::Host) => Ok(None),
        Err(stop) => Err(stop),
    }
}

/// `Seek()` in a file of a handler: where it was.
fn seek<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    handle: u32,
    offset: i32,
    mode: i32,
) -> Flow<u32> {
    let (port, id) = once(ctx, |ctx| {
        let port = crate::dosguest::handler_port(ctx, handle).unwrap_or(0);
        (port, ctx.mem.read_u32(handle + FH_ARG1))
    })?;
    if port == 0 {
        return Err(Stop::Host);
    }
    let args = [id, offset as u32, mode as u32, 0, 0, 0, 0];
    match packet(ctx, what, port, ACTION_SEEK, args, &[])? {
        (u32::MAX, error) => Err(Stop::Dos(error as i32)),
        (at, _) => Ok(at),
    }
}

/// Closes a file [`open_stream`] opened, as a step.
pub(crate) fn close<C: Cpu>(ctx: &mut HandlerContext<'_, C>, handle: u32) -> Flow<()> {
    let addr = addr_from_bptr(handle);
    once(ctx, |ctx| {
        if !crate::dosfilepkt::close_later(ctx, addr) {
            ctx.dos.close(ctx.heap, addr);
        }
        (0, 0)
    })
    .map(|_| ())
}

/// Where the overlay manager has gone in the program's file, for
/// `LoadSeg(NULL, table, file)`. [`Stop::Host`] if the file is not a handler's.
pub(crate) fn overlay_position<C: Cpu>(ctx: &mut HandlerContext<'_, C>, file: u32) -> Flow<u32> {
    seek(ctx, "LoadSeg", addr_from_bptr(file), 0, OFFSET_CURRENT)
}

#[cfg(test)]
mod tests {
    use super::directory;

    #[test]
    fn the_directory_of_a_path_keeps_a_slash_that_means_the_parent() {
        for (path, dir) in [
            ("prog", ""),
            ("bin/prog", "bin"),
            ("DEV:prog", "DEV:"),
            ("DEV:bin/prog", "DEV:bin"),
            (":prog", ":"),
            ("/prog", "/"),
            ("//prog", "//"),
            ("/bin/prog", "/bin"),
            ("a//prog", "a//"),
        ] {
            assert_eq!(directory(path.as_bytes()), dir.as_bytes(), "{path}");
        }
    }
}
