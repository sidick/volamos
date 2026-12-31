//! Calls that take a handler more than one packet (issue #115):
//! `NameFromLock`, `MatchFirst`, `ExAll`, and any call on a name with a soft
//! link in it, or in an assign to several directories or to a path
//! ([`crate::dosassign`]).
//!
//! A task that waits for a packet is parked, and its call entered again from the
//! start when the answer is in ([`crate::dosguest`]). For a call of one packet
//! that is all there is to it. One of several would have to find out each time
//! how far it had got; instead it is written as if nothing ever waited, and what
//! it learned is kept: each [`step`] of it is done once, its result written
//! down, and read from there when the call comes by again. The rules for such a
//! call, which [`call`] runs:
//!
//! - Whatever changes something or may come out differently the next time is a
//!   step: packets, allocations, reads of memory that a later step writes.
//! - Everything else has to be the same each time, so the call's own state is
//!   worked on in a copy and put back at the end.
//! - After its last step a call runs on to its end, so what is there is done
//!   once and needs no step.

use crate::cpu::{Cpu, DataRegister};
use crate::dispatch::{DispatchError, HandlerContext};
use crate::dosfile::ERROR_OBJECT_NOT_FOUND;
use crate::dosfilepkt::{ACTION_LOCATE_OBJECT, free_lock, lock_port, send_names};
use crate::dosguest::Reply;
use crate::dospipe::Outcome;
use crate::guestmem::{addr_from_bptr, guest_name, read_c_string, write_c_string};
use crate::memory::AddressSpace;

/// `ERROR_IS_SOFT_LINK` (`<dos/dos.h>`).
pub(crate) const ERROR_IS_SOFT_LINK: i32 = 233;

const ACTION_READ_LINK: u32 = 1024;

/// How many soft links one after the other are followed, and the size of the
/// buffer for where one leads (measured on Kickstart 3.1 and 3.2).
const MAX_LINKS: usize = 15;
const LINK_SIZE: u32 = 256;

/// Why a call does not go on.
pub(crate) enum Stop {
    /// The task is parked: return, and the call is entered again.
    Parked,
    /// It is not about a handler, but the runtime's own volumes.
    Host,
    /// The same, after a soft link: this is the name it is about.
    Elsewhere(Vec<u8>),
    /// It failed with this `IoErr()`.
    Dos(i32),
    Fatal(DispatchError),
}

impl From<DispatchError> for Stop {
    fn from(error: DispatchError) -> Self {
        Stop::Fatal(error)
    }
}

pub(crate) type Flow<T> = Result<T, Stop>;

/// What a step came to.
#[derive(Debug, Clone)]
pub(crate) enum Done {
    Pair(u32, u32),
    /// A name, and the `fib_DirEntryType` of what has it or another number.
    Object(Vec<u8>, i32),
    /// Locks, as BPTRs, or other longwords.
    Locks(Vec<u32>),
}

impl Done {
    pub(crate) fn pair(self) -> (u32, u32) {
        match self {
            Done::Pair(a, b) => (a, b),
            _ => unreachable!("a step is of one kind"),
        }
    }

    pub(crate) fn object(self) -> (Vec<u8>, i32) {
        match self {
            Done::Object(name, kind) => (name, kind),
            _ => unreachable!("a step is of one kind"),
        }
    }

    pub(crate) fn locks(self) -> Vec<u32> {
        match self {
            Done::Locks(locks) => locks,
            _ => unreachable!("a step is of one kind"),
        }
    }
}

/// The steps the call of one task has done.
#[derive(Debug, Default)]
pub(crate) struct Steps {
    done: Vec<Result<Done, i32>>,
    next: usize,
    /// How many assigns to paths are being looked up, one for the other.
    paths: usize,
}

/// Does `work`, or takes what came of it before.
pub(crate) fn step<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    work: impl FnOnce(&mut HandlerContext<'_, C>) -> Flow<Done>,
) -> Flow<Done> {
    let task = ctx.current_task;
    let steps = ctx.dos.handlers.steps.entry(task).or_default();
    let known = steps.done.get(steps.next).cloned();
    steps.next += 1;
    if let Some(known) = known {
        return known.map_err(Stop::Dos);
    }
    let result = match work(ctx) {
        Ok(done) => Ok(done),
        Err(Stop::Dos(code)) => Err(code),
        Err(stop) => return Err(stop),
    };
    let steps = ctx.dos.handlers.steps.entry(task).or_default();
    steps.done.push(result.clone());
    result.map_err(Stop::Dos)
}

/// A step that cannot fail or wait.
pub(crate) fn once<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    work: impl FnOnce(&mut HandlerContext<'_, C>) -> (u32, u32),
) -> Flow<(u32, u32)> {
    step(ctx, |ctx| {
        let (a, b) = work(ctx);
        Ok(Done::Pair(a, b))
    })
    .map(Done::pair)
}

/// Runs what is made of steps, from the first one that isn't done yet.
pub(crate) fn run<C: Cpu, T>(
    ctx: &mut HandlerContext<'_, C>,
    body: impl FnOnce(&mut HandlerContext<'_, C>) -> Flow<T>,
) -> Flow<T> {
    let task = ctx.current_task;
    if let Some(steps) = ctx.dos.handlers.steps.get_mut(&task) {
        steps.next = 0;
        steps.paths = 0;
    }
    let result = body(ctx);
    if !matches!(result, Err(Stop::Parked)) {
        ctx.dos.handlers.steps.remove(&task);
    }
    result
}

/// Takes a DOS error out of a [`Flow`], for a call that has to clean up or can
/// go on after one.
pub(crate) fn caught<T>(flow: Flow<T>) -> Flow<Result<T, i32>> {
    match flow {
        Ok(value) => Ok(Ok(value)),
        Err(Stop::Dos(code)) => Ok(Err(code)),
        Err(stop) => Err(stop),
    }
}

/// Runs a call made of steps; whether it was a handler's. `body` gives `D0` and
/// `IoErr()`, `None` leaving that alone, and `failure` is `D0` for an error.
///
/// If a soft link led to one of the runtime's own volumes, the call is left to
/// those with the new name in `D1`.
pub(crate) fn call<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    failure: u32,
    body: impl FnOnce(&mut HandlerContext<'_, C>) -> Flow<(u32, Option<i32>)>,
) -> Result<bool, DispatchError> {
    let (d0, error) = match run(ctx, body) {
        Ok(done) => done,
        Err(Stop::Parked) => return Ok(true),
        Err(Stop::Host) => return Ok(false),
        Err(Stop::Fatal(error)) => return Err(error),
        Err(Stop::Dos(code)) => (failure, Some(code)),
        Err(Stop::Elsewhere(name)) => match new_name(ctx, &name) {
            Ok(addr) => {
                ctx.cpu.set_data_register(DataRegister(1), addr);
                // What the packet there would leave if it succeeds.
                ctx.dos.set_io_err(0);
                return Ok(false);
            }
            Err(code) => (failure, Some(code)),
        },
    };
    if let Some(error) = error {
        ctx.dos.set_io_err(error);
    }
    ctx.cpu.set_data_register(DataRegister(0), d0);
    Ok(true)
}

/// Puts a name in guest memory for the rest of the task's call. It is freed when
/// the task needs the next one.
fn new_name<C: Cpu>(ctx: &mut HandlerContext<'_, C>, name: &[u8]) -> Result<u32, i32> {
    if let Some(old) = ctx.dos.handlers.link_names.remove(&ctx.current_task) {
        let _ = ctx.heap.free(old);
    }
    let addr = ctx
        .heap
        .alloc(&mut *ctx.mem, name.len() as u32 + 1)
        .map_err(|_| crate::dosfile::ERROR_NO_FREE_STORE)?;
    write_c_string(ctx.mem, addr, name);
    ctx.dos.handlers.link_names.insert(ctx.current_task, addr);
    Ok(addr)
}

/// Allocates cleared guest memory, as a step.
pub(crate) fn alloc<C: Cpu>(ctx: &mut HandlerContext<'_, C>, size: u32) -> Flow<u32> {
    step(ctx, |ctx| {
        let addr = ctx
            .heap
            .alloc(&mut *ctx.mem, size)
            .map_err(|_| Stop::Dos(crate::dosfile::ERROR_NO_FREE_STORE))?;
        for i in 0..size {
            ctx.mem.write_u8(addr + i, 0);
        }
        Ok(Done::Pair(addr, 0))
    })
    .map(|done| done.pair().0)
}

/// Frees guest memory, as a step.
pub(crate) fn free<C: Cpu>(ctx: &mut HandlerContext<'_, C>, addr: u32) -> Flow<()> {
    once(ctx, |ctx| {
        let _ = ctx.heap.free(addr);
        (0, 0)
    })
    .map(|_| ())
}

/// Where a packet about a name goes.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Target {
    pub port: u32,
    /// The lock the name is relative to, a BPTR.
    pub lock: u32,
    /// The entry of the device list that led there, or 0.
    pub entry: u32,
    /// Which directory of an assign it is, and whether there is another.
    dir: usize,
    more: bool,
    /// Whether the lock was made for this use, and [`release`] frees it.
    pub temporary: bool,
}

impl Target {
    /// Relative to a lock the caller has.
    pub(crate) fn at(port: u32, lock: u32) -> Self {
        Target {
            port,
            lock,
            entry: 0,
            dir: 0,
            more: false,
            temporary: false,
        }
    }
}

/// In which directories of an assign with several a call looks for its name
/// (measured on Kickstart 3.1 and 3.2, `fixtures/dircalls assigns`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Search {
    /// Only in the first: `Rename()`, `MatchFirst()`, and `Open()` with
    /// `MODE_NEWFILE`.
    First,
    /// In each, for as long as the answer is that it is not there.
    Object,
    /// The same, by a call that makes what is not there: that finds a place in
    /// the first directory that has the one the name is to be in.
    Parent,
}

/// How deep paths of assigns that are to paths may be nested.
const MAX_PATHS: usize = 16;

/// The longest name a BSTR holds.
const MAX_NAME: usize = 255;

/// Finds the handler of `path`, starting it if need be; [`Stop::Host`] if it has
/// none, and [`Stop::Elsewhere`] if an assign leads to one of the runtime's own
/// volumes. The caller has to [`release`] what it gets.
pub(crate) fn find<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    path: &[u8],
    search: Search,
) -> Flow<Target> {
    let target = find_dir(ctx, what, path, search, 0)?.ok_or(Stop::Dos(ERROR_OBJECT_NOT_FOUND))?;
    if path.len() > MAX_NAME {
        release(ctx, what, target)?;
        return Err(Stop::Dos(crate::dospattern::ERROR_LINE_TOO_LONG));
    }
    Ok(target)
}

/// Frees the lock of a target that was made for it.
pub(crate) fn release<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    target: Target,
) -> Flow<()> {
    if target.temporary {
        free_lock(ctx, what, target.lock)?;
    }
    Ok(())
}

/// The assign on the device list that `path` begins with, and the rest of it.
fn assign_of<C: Cpu>(ctx: &HandlerContext<'_, C>, path: &[u8]) -> Option<u32> {
    let colon = path.iter().position(|&c| c == b':')?;
    let name = guest_name(&path[..colon]);
    // That is the home directory of the process, and no assign.
    if name.is_empty() || name.eq_ignore_ascii_case("PROGDIR") {
        return None;
    }
    crate::dosdevlist::entry_for_path(ctx.mem, ctx.dos, &name)
        .filter(|&entry| crate::dosdevlist::is_any_assign(ctx.mem, entry))
}

/// [`find`] from the directory number `dir` of an assign on; `None` if it has no
/// more.
pub(crate) fn find_dir<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    path: &[u8],
    search: Search,
    mut dir: usize,
) -> Flow<Option<Target>> {
    let (entry, to_path) = once(ctx, |ctx| match assign_of(ctx, path) {
        Some(entry) => {
            let to_path = crate::dosdevlist::assigned_path(ctx.mem, entry).is_some();
            (entry, to_path.into())
        }
        None => (0, 0),
    })?;
    if entry == 0 {
        return if dir == 0 {
            find_device(ctx, what, path).map(Some)
        } else {
            Ok(None)
        };
    }
    let rest = &path[path.iter().position(|&c| c == b':').map_or(0, |at| at + 1)..];
    if to_path != 0 {
        return if dir == 0 {
            find_path(ctx, what, entry, rest).map(Some)
        } else {
            Ok(None)
        };
    }
    loop {
        let (lock, more) = once(ctx, |ctx| {
            // It may have been taken off since.
            let locks = if crate::dosdevlist::is_listed(ctx.mem, ctx.dos, entry) {
                crate::dosdevlist::assigned_locks(ctx.mem, entry)
            } else {
                Vec::new()
            };
            let lock = locks.get(dir).copied().unwrap_or(0);
            (lock, (dir + 1 < locks.len()).into())
        })?;
        if lock == 0 {
            return Ok(None);
        }
        let more = more != 0;
        let (port, _) = once(ctx, |ctx| {
            (lock_port(ctx.dos, ctx.mem, lock).unwrap_or(0), 0)
        })?;
        if port != 0 {
            return Ok(Some(Target {
                port,
                lock,
                entry,
                dir,
                more,
                temporary: false,
            }));
        }
        // One of the runtime's own, which it is left to if the name is there.
        let (name, there) = step(ctx, |ctx| {
            let name = in_host_dir(ctx, lock, rest).map_err(Stop::Dos)?;
            let there = !more
                || match search {
                    Search::First => true,
                    Search::Object => exists(ctx, &name),
                    Search::Parent => exists(ctx, parent_of(&name)),
                };
            Ok(Done::Object(name.into_bytes(), there.into()))
        })?
        .object();
        if there != 0 {
            // The runtime knows the first by the assign's own name.
            return Err(if dir == 0 {
                Stop::Host
            } else {
                Stop::Elsewhere(name)
            });
        }
        dir += 1;
    }
}

/// `rest` in the directory of a lock on one of the runtime's own volumes, as a
/// path.
fn in_host_dir<C: Cpu>(ctx: &HandlerContext<'_, C>, lock: u32, rest: &[u8]) -> Result<String, i32> {
    let mut name = ctx.dos.name_from_lock(addr_from_bptr(lock))?;
    if !rest.is_empty() {
        if !name.ends_with(':') {
            name.push('/');
        }
        name += &guest_name(rest);
    }
    Ok(name)
}

/// The directory a path is in; that of a volume's root is itself.
fn parent_of(path: &str) -> &str {
    let path = path.strip_suffix('/').unwrap_or(path);
    match path.rfind([':', '/']) {
        Some(at) if path[at..].starts_with(':') => &path[..=at],
        Some(at) => &path[..at],
        None => "",
    }
}

/// Whether there is something of that name on the runtime's own volumes. One
/// that can't be locked for another reason than that it is not there is.
fn exists<C: Cpu>(ctx: &mut HandlerContext<'_, C>, name: &str) -> bool {
    let shared = crate::doslock::SHARED_LOCK;
    match ctx.dos.lock(ctx.heap, ctx.mem, name, shared) {
        Ok(lock) => {
            ctx.dos.unlock(ctx.heap, addr_from_bptr(lock));
            true
        }
        Err(code) => code != ERROR_OBJECT_NOT_FOUND,
    }
}

/// Where the assign `entry`, which is to a path, leads with `rest`. The path is
/// locked for that, and the lock kept in the entry if it is a `DLT_LATE` one.
fn find_path<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    entry: u32,
    rest: &[u8],
) -> Flow<Target> {
    let (path, late) = step(ctx, |ctx| {
        let (path, late) = crate::dosdevlist::assigned_path(ctx.mem, entry).unwrap_or_default();
        Ok(Done::Object(path, late.into()))
    })?
    .object();
    let task = ctx.current_task;
    let steps = ctx.dos.handlers.steps.entry(task).or_default();
    steps.paths += 1;
    if steps.paths > MAX_PATHS {
        // It leads to itself (a real 3.1 and 3.2 give 218 for it).
        return Err(Stop::Dos(crate::dosfile::ERROR_DEVICE_NOT_MOUNTED));
    }
    let args = [0, 0, crate::doslock::SHARED_LOCK as u32, 0, 0, 0, 0];
    let locked = following(
        ctx,
        what,
        &path,
        None,
        Search::Object,
        |ctx, target, path| {
            let mut args = args;
            args[0] = target.lock;
            packet(
                ctx,
                what,
                target.port,
                ACTION_LOCATE_OBJECT,
                args,
                &[(1, path)],
            )
        },
    );
    let host = match locked {
        Ok(((lock, error), target)) => {
            release(ctx, what, target)?;
            if lock == 0 {
                return Err(Stop::Dos(error as i32));
            }
            let (port, bound) = once(ctx, |ctx| {
                let port = lock_port(ctx.dos, ctx.mem, lock).unwrap_or(0);
                (port, bind(ctx, entry, late != 0, lock).into())
            })?;
            if port == 0 {
                return Err(Stop::Dos(ERROR_OBJECT_NOT_FOUND));
            }
            if let Some(steps) = ctx.dos.handlers.steps.get_mut(&task) {
                steps.paths -= 1;
            }
            return Ok(Target {
                entry,
                temporary: bound == 0,
                ..Target::at(port, lock)
            });
        }
        Err(Stop::Host) => path,
        Err(Stop::Elsewhere(path)) => path,
        Err(stop) => return Err(stop),
    };
    let (name, _) = step(ctx, |ctx| {
        let host = guest_name(&host);
        let shared = crate::doslock::SHARED_LOCK;
        let lock = ctx.dos.lock(ctx.heap, ctx.mem, &host, shared);
        let lock = lock.map_err(|code| {
            let volume = host.split_once(':').map(|(volume, _)| volume);
            Stop::Dos(match volume {
                Some(volume) if !ctx.dos.has_volume(volume) => {
                    crate::doshandler::ERROR_DEVICE_NOT_MOUNTED
                }
                _ => code,
            })
        })?;
        let name = in_host_dir(ctx, lock, rest);
        if !bind(ctx, entry, late != 0, lock) {
            ctx.dos.unlock(ctx.heap, addr_from_bptr(lock));
        }
        Ok(Done::Object(name.map_err(Stop::Dos)?.into_bytes(), 0))
    })?
    .object();
    Err(Stop::Elsewhere(name))
}

/// Makes a `DLT_LATE` assign one to the directory `lock` is on; whether it has
/// taken the lock.
fn bind<C: Cpu>(ctx: &mut HandlerContext<'_, C>, entry: u32, late: bool, lock: u32) -> bool {
    // Another task may have been first, or have changed the assign.
    let now = late
        && crate::dosdevlist::is_listed(ctx.mem, ctx.dos, entry)
        && crate::dosdevlist::assigned_path(ctx.mem, entry).is_some_and(|(_, late)| late);
    if now {
        crate::dosdevlist::bind_assign(ctx.heap, ctx.mem, ctx.dos, entry, lock);
    }
    now
}

/// [`find`] for a name that does not begin with an assign.
fn find_device<C: Cpu>(ctx: &mut HandlerContext<'_, C>, what: &str, path: &[u8]) -> Flow<Target> {
    let (port, lock) = step(ctx, |ctx| {
        match crate::doshandler::device_proc(ctx, path, what)? {
            None => Ok(Done::Pair(0, 0)),
            Some(Outcome::Switched) => Err(Stop::Parked),
            Some(Outcome::Done(Err(code))) => Err(Stop::Dos(code)),
            Some(Outcome::Done(Ok(found))) if crate::dospkt::is_host_port(ctx.dos, found.port) => {
                Ok(Done::Pair(0, 0))
            }
            Some(Outcome::Done(Ok(found))) => Ok(Done::Pair(found.port, found.lock)),
        }
    })?
    .pair();
    if port == 0 {
        return Err(Stop::Host);
    }
    Ok(Target::at(port, lock))
}

/// Sends a packet and waits for `dp_Res1` and `dp_Res2`. Each of `names` goes in
/// the argument of its number as a BSTR. `answered` sees to what the handler
/// wrote to memory, once.
pub(crate) fn packet_with<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    port: u32,
    action: u32,
    args: [u32; 7],
    names: &[(usize, &[u8])],
    answered: impl FnOnce(&mut HandlerContext<'_, C>, &Reply),
) -> Flow<(u32, u32)> {
    step(ctx, |ctx| {
        let reply = send_names(ctx, what, port, action, args, names)?;
        answered(ctx, &reply);
        Ok(Done::Pair(reply.res1, reply.res2))
    })
    .map(Done::pair)
}

pub(crate) fn packet<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    port: u32,
    action: u32,
    args: [u32; 7],
    names: &[(usize, &[u8])],
) -> Flow<(u32, u32)> {
    packet_with(ctx, what, port, action, args, names, |_, _| {})
}

/// Has `send` send a packet about `path`: again for the next directory of an
/// assign with several while the answer is that there is no such object, as far
/// as `search` goes, and again for where a soft link in the name leads each time
/// the answer is that there is one. `target` is where `path` is, or `None` to
/// look for it.
///
/// Gives `dp_Res1` and `dp_Res2` of the last packet and where it went, which the
/// caller has to [`release`].
///
/// Which calls do this, and that they give up after [`MAX_LINKS`] with the
/// handler's `ERROR_IS_SOFT_LINK`, was measured on Kickstart 3.1 and 3.2 with
/// `fixtures/dircalls`. If the handler can't read the link, its error is the
/// call's: a real system gives 264 then, or takes the link for an empty name if
/// `dp_Res1` is 0, which is what FFS answers for an error before version 47
/// (*AmigaDOS Manual*, `ReadLink()`).
pub(crate) fn following<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    path: &[u8],
    target: Option<Target>,
    search: Search,
    mut send: impl FnMut(&mut HandlerContext<'_, C>, Target, &[u8]) -> Flow<(u32, u32)>,
) -> Flow<((u32, u32), Target)> {
    let mut path = path.to_vec();
    let mut target = match target {
        Some(target) => target,
        None => find(ctx, what, &path, search)?,
    };
    for links in 0.. {
        let (res1, res2) = loop {
            let sent = send(ctx, target, &path);
            let (res1, res2) = released_if_failed(ctx, what, target, sent)?;
            let missing = res1 == 0 && res2 as i32 == ERROR_OBJECT_NOT_FOUND;
            if missing
                && target.more
                && search != Search::First
                && let Some(next) = find_dir(ctx, what, &path, search, target.dir + 1)?
            {
                target = next;
                continue;
            }
            break (res1, res2);
        };
        if res1 != 0 || res2 as i32 != ERROR_IS_SOFT_LINK || links == MAX_LINKS {
            return Ok(((res1, res2), target));
        }
        let link = read_link(ctx, what, target, &path);
        path = released_if_failed(ctx, what, target, link)?;
        match path.iter().position(|&c| c == b':') {
            None => {}
            // The root of the volume the link is on.
            Some(0) => {
                release(ctx, what, target)?;
                target = Target::at(target.port, 0);
            }
            Some(_) => {
                release(ctx, what, target)?;
                target = match find(ctx, what, &path, search) {
                    Err(Stop::Host) => return Err(Stop::Elsewhere(path)),
                    found => found?,
                }
            }
        }
    }
    unreachable!("the loop ends at MAX_LINKS")
}

/// Passes on what came of something done with `target`, which is [`release`]d if
/// that is the end of it.
pub(crate) fn released_if_failed<C: Cpu, T>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    target: Target,
    result: Flow<T>,
) -> Flow<T> {
    if !matches!(result, Ok(_) | Err(Stop::Parked)) {
        release(ctx, what, target)?;
    }
    result
}

/// Asks where the soft link in `path` leads.
fn read_link<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    target: Target,
    path: &[u8],
) -> Flow<Vec<u8>> {
    let buffer = alloc(ctx, LINK_SIZE + path.len() as u32 + 1)?;
    let name = buffer + LINK_SIZE;
    let args = [target.lock, name, buffer, LINK_SIZE, 0, 0, 0];
    let (link, _) = step(ctx, |ctx| {
        // Again each time this is entered, until the answer is in: no matter.
        write_c_string(ctx.mem, name, path);
        let reply = send_names(ctx, what, target.port, ACTION_READ_LINK, args, &[]);
        let result = match reply {
            Err(Stop::Parked) => return Err(Stop::Parked),
            Err(stop) => Err(stop),
            Ok(reply) if reply.res1 as i32 <= 0 => Err(Stop::Dos(match reply.res2 as i32 {
                0 => ERROR_IS_SOFT_LINK,
                code => code,
            })),
            Ok(_) => {
                // Not past the buffer, whatever the handler did.
                ctx.mem.write_u8(name - 1, 0);
                Ok(Done::Object(read_c_string(ctx.mem, buffer), 0))
            }
        };
        let _ = ctx.heap.free(buffer);
        result
    })?
    .object();
    Ok(link)
}
