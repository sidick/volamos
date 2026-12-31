//! Calls that take a handler more than one packet (issue #115):
//! `NameFromLock`, `MatchFirst`, `ExAll`, and any call on a name with a soft
//! link in it.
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
use crate::dosfilepkt::{Placed, place, send_names};
use crate::dosguest::Reply;
use crate::guestmem::{read_c_string, write_c_string};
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
    /// A name, and the `fib_DirEntryType` of what has it.
    Object(Vec<u8>, i32),
}

impl Done {
    pub(crate) fn pair(self) -> (u32, u32) {
        match self {
            Done::Pair(a, b) => (a, b),
            Done::Object(..) => unreachable!("a step is of one kind"),
        }
    }

    pub(crate) fn object(self) -> (Vec<u8>, i32) {
        match self {
            Done::Object(name, kind) => (name, kind),
            Done::Pair(..) => unreachable!("a step is of one kind"),
        }
    }
}

/// The steps the call of one task has done.
#[derive(Debug, Default)]
pub(crate) struct Steps {
    done: Vec<Result<Done, i32>>,
    next: usize,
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
}

/// Finds the handler of `path`, starting it if need be; [`Stop::Host`] if it has
/// none.
pub(crate) fn find<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    path: &[u8],
) -> Flow<Target> {
    let (port, lock) = step(ctx, |ctx| match place(ctx, path, what)? {
        Placed::Host => Ok(Done::Pair(0, 0)),
        Placed::Parked => Err(Stop::Parked),
        Placed::Failed(code) => Err(Stop::Dos(code)),
        Placed::At(place) => Ok(Done::Pair(place.port, place.lock)),
    })?
    .pair();
    if port == 0 {
        return Err(Stop::Host);
    }
    Ok(Target { port, lock })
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

/// Has `send` send a packet about `path`, and again for where a soft link in it
/// leads each time the answer is that there is one. `target` is where `path` is,
/// or `None` to look for it.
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
    mut send: impl FnMut(&mut HandlerContext<'_, C>, Target, &[u8]) -> Flow<(u32, u32)>,
) -> Flow<(u32, u32)> {
    let mut path = path.to_vec();
    let mut target = match target {
        Some(target) => target,
        None => find(ctx, what, &path)?,
    };
    for links in 0.. {
        let (res1, res2) = send(ctx, target, &path)?;
        if res1 != 0 || res2 as i32 != ERROR_IS_SOFT_LINK || links == MAX_LINKS {
            return Ok((res1, res2));
        }
        path = read_link(ctx, what, target, &path)?;
        match path.iter().position(|&c| c == b':') {
            None => {}
            // The root of the volume the link is on.
            Some(0) => target.lock = 0,
            Some(_) => {
                target = match find(ctx, what, &path) {
                    Err(Stop::Host) => return Err(Stop::Elsewhere(path)),
                    found => found?,
                }
            }
        }
    }
    unreachable!("the loop ends at MAX_LINKS")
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
