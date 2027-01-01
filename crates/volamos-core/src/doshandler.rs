//! Handler processes: starting the one behind a `DLT_DEVICE` entry of the
//! device list, and ending those still there when the program does (issue
//! #115).
//!
//! # Starting
//!
//! `GetDeviceProc()` of a path on a device ([`device_proc`]) gives the port in
//! `dol_Task`, or starts a handler if that is NULL: `dol_Handler` is loaded
//! into `dol_SegList` if there is none, a process with the entry's name, stack
//! and priority runs it from its first byte, and the startup packet
//! (`dp_Type` 0, `dp_Arg1` the whole path as a BSTR, `dp_Arg2` `dol_Startup`,
//! `dp_Arg3` the entry) goes to its `pr_MsgPort`. The caller waits for the
//! answer. `dp_Res1` 0 is a failure with `dp_Res2` as `IoErr()`; else the
//! handler's port is the one it put in `dp_Arg4`, or else in `dol_Task`, or
//! else its `pr_MsgPort`. Setting
//! `dol_Task`, so that the next caller gets the same process, is the handler's
//! own doing.
//!
//! All of it as `fixtures/handlerstart` measured on real Kickstart 3.1 (A1200)
//! and 3.2 in Copperline, which includes what the process starts with: no CLI,
//! no current or home directory, and no standard handles.
//!
//! Those of `-D ...,handler=` are started before the program is
//! ([`start_mounted`]), as a real system starts those of a disk's partitions
//! when it boots: until then the volume is not on the device list.
//!
//! # Two at once
//!
//! With `dol_GlobVec` -1, a second process that wants the device while its
//! handler starts waits, and gets the same port; with -2 it starts one of its
//! own. (Measured too. The AmigaDOS Manual says the device list is locked
//! exclusively or shared meanwhile. It is not: the handler can add its volume
//! to it. What is held is the lock `LDF_ENTRY` or `LDF_DELETE` stands for, and
//! `RemDosEntry()` waits for it.) Here both are per entry, where a real system
//! has one such lock for all.
//!
//! Any other `dol_GlobVec` is a BCPL handler, which wants a Global Vector this
//! runtime has not got: an error that ends the run.
//!
//! # Ending
//!
//! A real system goes on after a program ends, and a filesystem writes what it
//! has cached a moment later. Here the run ends with the program, so each
//! handler this module started that is still in its entry's `dol_Task` is sent
//! `ACTION_FLUSH` and `ACTION_DIE` first ([`end_handlers`]), with
//! [`END_LIMIT`] for all of them. What they answer does not matter; one that
//! does not answer is reported. A run that ends in an error, or by Ctrl-C or a
//! limit, does not do this, as a machine that crashes doesn't.

use crate::cpu::{Cpu, DataRegister};
use crate::dispatch::{DispatchError, HandlerContext};
use crate::dosdevlist::{
    DLT_DEVICE, DOL_GLOBVEC_OFFSET, DOL_HANDLER_OFFSET, DOL_PRIORITY_OFFSET, DOL_SEGLIST_OFFSET,
    DOL_STACKSIZE_OFFSET, DOL_STARTUP_OFFSET, DOL_TASK_OFFSET, DOL_TYPE_OFFSET, entry_name,
};
use crate::dosfile::{DosState, ERROR_NO_FREE_STORE};
use crate::dosguest::{Transfer, exchange};
use crate::dospipe::{Outcome, Parked, dos_lvo, park_on};
use crate::dossteps::{Done, Flow, Stop, call, once, step};
use crate::guestmem::{GuestHeap, addr_from_bptr, bptr_from_addr, read_bstr, write_bstr};
use crate::memory::AddressSpace;
use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

pub(crate) use crate::dosfile::ERROR_DEVICE_NOT_MOUNTED;

const ACTION_STARTUP: u32 = 0;
const ACTION_DIE: u32 = 5;
const ACTION_FLUSH: u32 = 27;

/// How long the handlers have, all together, to answer as the run ends.
const END_LIMIT: Duration = Duration::from_secs(10);

/// A handler being started, by the task that wants it.
#[derive(Debug, Clone, Copy)]
struct Start {
    entry: u32,
    /// The new process.
    process: u32,
    /// The heap block of the path in `dp_Arg1`.
    path: u32,
    /// What a task that waits for this start is parked on.
    wait_id: u32,
}

/// The handler processes of a run.
#[derive(Debug, Default)]
pub(crate) struct Handlers {
    starts: BTreeMap<u32, Start>,
    /// The entries whose handler was started here.
    started: Vec<u32>,
    /// The file handles `Open()` made for files of handlers
    /// ([`crate::dosfilepkt`]).
    pub(crate) files: std::collections::BTreeSet<u32>,
    /// Where `GetDeviceProc()` got to, by the `DevProc` it gave
    /// ([`crate::dosdevproc`]).
    pub(crate) dev_procs: BTreeMap<u32, crate::dosdevproc::Given>,
    /// What the calls of several packets have done, by task
    /// ([`crate::dossteps`]).
    pub(crate) steps: BTreeMap<u32, crate::dossteps::Steps>,
    /// The names soft links led to, by the task whose call goes on with one.
    pub(crate) link_names: BTreeMap<u32, u32>,
    /// The names `StartNotify()` made for `nr_FullName`, which `EndNotify()`
    /// frees; any other there is the caller's own.
    pub(crate) full_names: std::collections::BTreeSet<u32>,
    /// The scans of `MatchFirst()`, by `AnchorPath` ([`crate::dosanchorpkt`]).
    pub(crate) scans: BTreeMap<u32, crate::dosanchorpkt::Scan>,
    /// Those of `ExAll()`, by `ExAllControl` ([`crate::dosexallpkt`]).
    pub(crate) listings: BTreeMap<u32, crate::dosexallpkt::Listing>,
    /// What has been read of the program a task loads ([`crate::dosprogpkt`]).
    pub(crate) loads: BTreeMap<u32, Vec<u8>>,
    /// The files of overlaid programs that were unloaded, for
    /// [`crate::dosfilepkt::close_left`].
    pub(crate) to_close: Vec<u32>,
    /// The devices of `-D ...,handler=`.
    mounted: Vec<String>,
    /// Those not started yet ([`start_mounted`]).
    to_start: VecDeque<String>,
    /// What is still to be sent as the run ends: (entry, action).
    ending: Option<VecDeque<(u32, u32)>>,
    /// Whether the last handler sent `ACTION_FLUSH` said that it did it.
    flushed: bool,
    /// When the handlers have to be done with that.
    end_by: Option<std::time::Instant>,
    /// The locks `DeviceProc()` gave out, by the name before the colon.
    device_proc_locks: BTreeMap<String, u32>,
    /// What went wrong while starting the mounted ones, or while ending.
    pub(crate) problems: Vec<String>,
}

impl Handlers {
    /// Whether `-D ...,handler=` made a device `name`.
    pub(crate) fn has_mounted(&self, name: &str) -> bool {
        self.mounted.iter().any(|m| m.eq_ignore_ascii_case(name))
    }

    pub(crate) fn has_any_to_start(&self) -> bool {
        !self.to_start.is_empty()
    }

    /// Whether `task` is starting a handler, and waiting for that.
    pub(crate) fn is_starting(&self, task: u32) -> bool {
        self.starts.contains_key(&task)
    }

    /// Forgets the start `task` was in, which has ended.
    pub(crate) fn abandon(&mut self, tasks: &mut crate::taskswitch::TaskScheduler, task: u32) {
        self.steps.remove(&task);
        self.loads.remove(&task);
        self.listings.retain(|_, listing| !listing.at_work(task));
        if let Some(start) = self.starts.remove(&task) {
            tasks.wake_pipe(start.wait_id);
        }
    }

    /// What to wait on for the start of `entry`'s handler by a task other than
    /// `task`, if one is going on.
    fn starting(&self, entry: u32, task: u32) -> Option<u32> {
        self.starts
            .iter()
            .find(|&(&other, start)| other != task && start.entry == entry)
            .map(|(_, start)| start.wait_id)
    }
}

/// A handler for a path: `GetDeviceProc()`'s `dvp_Port`, `dvp_DevNode` and
/// `dvp_Lock`.
pub(crate) struct Found {
    pub port: u32,
    pub entry: u32,
    /// `dvp_Lock`, a BPTR that stays its owner's: the assign's, or the current
    /// directory's; 0 for a device or volume.
    pub lock: u32,
}

/// Waits while another task is starting the handler of `entry`; `false` if the
/// caller has to return and is entered again.
pub(crate) fn wait_for_start<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    entry: u32,
    what: &str,
) -> Result<bool, DispatchError> {
    while let Some(wait_id) = ctx.dos.handlers.starting(entry, ctx.current_task) {
        let reason = "on a device whose handler is being started would deadlock: the handler \
                      has not answered its startup packet, and no other task is runnable";
        if let Parked::Switched = park_on(ctx, wait_id, dos_lvo(what), what, reason)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The handler for `path`, if the part before its colon is the name of a
/// device or volume a program or `-D ...,handler=` put on the list; `None` if
/// it is not, and the path is for the runtime's own volumes.
///
/// Its handler is started if need be, for the call `what`, which is parked
/// and entered again ([`Outcome::Switched`]) until it has answered.
pub(crate) fn device_proc<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    path: &[u8],
    what: &str,
) -> Result<Option<Outcome<Found>>, DispatchError> {
    let start = ctx.dos.handlers.starts.get(&ctx.current_task).copied();
    let colon = path.iter().position(|&c| c == b':');
    let Some(colon) = colon.filter(|&colon| colon > 0) else {
        // Relative to the current directory, or to the root of its volume.
        let current = crate::dosfilepkt::current_dir_lock(ctx);
        let port = crate::dosfilepkt::lock_port(ctx.dos, ctx.mem, current);
        return Ok(port.map(|port| {
            Outcome::Done(Ok(Found {
                port,
                entry: crate::dosfilepkt::lock_volume(ctx.mem, current),
                lock: if colon.is_some() { 0 } else { current },
            }))
        }));
    };
    let name = crate::guestmem::guest_name(&path[..colon]);
    // `PROGDIR:` is no assign, but the home directory of the process; one of
    // the runtime's own volumes is left to those.
    if name.eq_ignore_ascii_case("PROGDIR") {
        let home = crate::dosfilepkt::home_dir_lock(ctx);
        let port = crate::dosfilepkt::lock_port(ctx.dos, ctx.mem, home);
        return Ok(port.map(|port| {
            Outcome::Done(Ok(Found {
                port,
                entry: crate::dosfilepkt::lock_volume(ctx.mem, home),
                lock: home,
            }))
        }));
    }
    let entry = crate::dosdevlist::entry_for_path(ctx.mem, ctx.dos, &name);
    // The start this task is waiting for. The name may be a volume's by now, that
    // the handler has added, so it is the path that tells.
    if let Some(start) = start.filter(|start| {
        entry.is_none_or(|entry| entry == start.entry)
            || read_bstr(ctx.mem, start.path) == path[..path.len().min(255)]
    }) {
        return finish_start(ctx, start, what).map(Some);
    }
    let Some(entry) = entry else {
        return Ok(None);
    };
    let global_vector = ctx.mem.read_u32(entry + DOL_GLOBVEC_OFFSET) as i32;
    let is_device = ctx.mem.read_u32(entry + DOL_TYPE_OFFSET) as i32 == DLT_DEVICE;
    if is_device && global_vector == -1 && !wait_for_start(ctx, entry, what)? {
        return Ok(Some(Outcome::Switched));
    }
    let port = ctx.mem.read_u32(entry + DOL_TASK_OFFSET);
    if port != 0 {
        let lock = if crate::dosdevlist::is_assign(ctx.mem, entry) {
            crate::dosdevlist::assigned_lock(ctx.mem, entry)
        } else {
            0
        };
        return Ok(Some(Outcome::Done(Ok(Found { port, entry, lock }))));
    }
    if !is_device {
        // A volume that is not in a drive. A real system asks for it with a
        // requester, and this is what is left when that is cancelled.
        return Ok(Some(Outcome::Done(Err(ERROR_DEVICE_NOT_MOUNTED))));
    }
    if global_vector != -1 && global_vector != -2 {
        return Err(DispatchError::HandlerFailed {
            library: "dos.library".to_string(),
            lvo: dos_lvo(what),
            handler_name: what.to_string(),
            message: format!(
                "{what}: the handler of {name}: is a BCPL one (dol_GlobVec is {global_vector}), \
                 which can't be run: only C and assembler handlers can (GlobVec = -1 or -2)"
            ),
        });
    }
    match begin_start(ctx, entry, &name, path) {
        Ok(start) => finish_start(ctx, start, what).map(Some),
        Err(code) => Ok(Some(Outcome::Done(Err(code)))),
    }
}

/// Loads the handler of `entry` if it is not yet, and creates its process.
fn begin_start<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    entry: u32,
    name: &str,
    path: &[u8],
) -> Result<Start, i32> {
    let mut seglist = ctx.mem.read_u32(entry + DOL_SEGLIST_OFFSET);
    if seglist == 0 {
        let file = addr_from_bptr(ctx.mem.read_u32(entry + DOL_HANDLER_OFFSET));
        if file == 0 {
            return Err(ERROR_DEVICE_NOT_MOUNTED);
        }
        let file = crate::guestmem::guest_name(&read_bstr(ctx.mem, file));
        seglist = ctx.dos.load_seg(ctx.heap, ctx.mem, &file)?;
        ctx.mem.write_u32(entry + DOL_SEGLIST_OFFSET, seglist);
    }
    let path = &path[..path.len().min(255)];
    let path_block = ctx
        .heap
        .alloc(&mut *ctx.mem, path.len() as u32 + 2)
        .map_err(|_| ERROR_NO_FREE_STORE)?;
    write_bstr(ctx.mem, path_block, path);
    let list_name = entry_name(ctx.mem, entry);
    let spec = crate::exectask::SpawnSpec {
        entry: addr_from_bptr(seglist) + 4,
        name: if list_name.is_empty() {
            name.to_string()
        } else {
            list_name
        },
        priority: ctx.mem.read_u32(entry + DOL_PRIORITY_OFFSET) as i8,
        stack_size: ctx.mem.read_u32(entry + DOL_STACKSIZE_OFFSET),
        args: None,
        input: Some(0),
        output: Some(0),
        error: 0,
        flags: 0,
        console: None,
        window: None,
        exit_code: 0,
        exit_data: 0,
        current_dir: Some(0),
        home_dir: Some(0),
        copy_vars: false,
        cli_command_name: None,
        // The entry's, for the next start: not unloaded with the process.
        seglist: 0,
    };
    let Some(process) = crate::exectask::spawn_process(ctx, spec) else {
        let _ = ctx.heap.free(path_block);
        return Err(ERROR_NO_FREE_STORE);
    };
    // Everybody's, not only of the command that was the first to want it.
    ctx.tasks.forget_starter(process);
    let wait_id = ctx.dos.next_pipe_id;
    ctx.dos.next_pipe_id += 1;
    let start = Start {
        entry,
        process,
        path: path_block,
        wait_id,
    };
    ctx.dos.handlers.starts.insert(ctx.current_task, start);
    // Already here: the handler runs on if the task that wanted it is removed
    // before it answers, and has to be ended all the same.
    if !ctx.dos.handlers.started.contains(&entry) {
        ctx.dos.handlers.started.push(entry);
    }
    Ok(start)
}

/// Sends the startup packet, or takes the answer to it.
fn finish_start<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    start: Start,
    what: &str,
) -> Result<Outcome<Found>, DispatchError> {
    let own_port = start.process + crate::exectask::PR_MSGPORT_OFFSET;
    let startup = ctx.mem.read_u32(start.entry + DOL_STARTUP_OFFSET);
    let args = [
        bptr_from_addr(start.path),
        startup,
        bptr_from_addr(start.entry),
        0,
        0,
        0,
        0,
    ];
    let reason = "would deadlock: the handler it started has not answered its startup packet, \
                  and no other task is runnable";
    let reply = match exchange(
        ctx,
        own_port,
        ACTION_STARTUP,
        args,
        Transfer::None,
        dos_lvo(what),
        what,
        reason,
    )? {
        Outcome::Switched => return Ok(Outcome::Switched),
        Outcome::Done(reply) => reply,
    };
    ctx.dos.handlers.starts.remove(&ctx.current_task);
    ctx.tasks.wake_pipe(start.wait_id);
    let _ = ctx.heap.free(start.path);
    let reply = match reply {
        Ok(reply) => reply,
        Err(code) => return Ok(Outcome::Done(Err(code))),
    };
    if reply.res1 == 0 {
        if ctx.mem.read_u32(start.entry + DOL_TASK_OFFSET) == own_port {
            // It set `dol_Task` and gave up: there is nobody to end.
            ctx.dos.handlers.started.retain(|&e| e != start.entry);
        }
        return Ok(Outcome::Done(Err(reply.res2 as i32)));
    }
    ctx.dos.set_io_err(reply.res2 as i32);
    let listed_port = ctx.mem.read_u32(start.entry + DOL_TASK_OFFSET);
    Ok(Outcome::Done(Ok(Found {
        port: [reply.arg4, listed_port, own_port]
            .into_iter()
            .find(|&port| port != 0)
            .expect("the last is never 0"),
        entry: start.entry,
        lock: 0,
    })))
}

/// Starts the handlers of `-D ...,handler=`, for the main task before the
/// program begins, from a stub that is entered again while one is starting;
/// `true` when done. One that won't start is reported, and is tried again when
/// the program uses the device.
pub(crate) fn start_mounted<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<bool, DispatchError> {
    while let Some(name) = ctx.dos.handlers.to_start.front().cloned() {
        let mut path = crate::dosdev::latin1_bytes(&name);
        path.push(b':');
        match device_proc(ctx, &path, "GetDeviceProc")? {
            Some(Outcome::Switched) => return Ok(false),
            Some(Outcome::Done(Err(code))) => ctx.dos.handlers.problems.push(format!(
                "the handler of {name}: did not start (DOS error {code})"
            )),
            Some(Outcome::Done(Ok(_))) | None => {}
        }
        ctx.dos.handlers.to_start.pop_front();
    }
    ctx.dos.set_io_err(0);
    Ok(true)
}

/// Ends the handlers that are still running, as the program has: see the
/// module docs. For the task whose program ended, from the exit stub, which is
/// entered again while there is something to wait for; `true` when done.
pub(crate) fn end_handlers<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<bool, DispatchError> {
    let task = ctx.current_task;
    if ctx.dos.handlers.ending.is_none() {
        let queue: VecDeque<_> = ctx
            .dos
            .handlers
            .started
            .iter()
            .flat_map(|&entry| [(entry, ACTION_FLUSH), (entry, ACTION_DIE)])
            .collect();
        if queue.is_empty() {
            return Ok(true);
        }
        ctx.dos.handlers.ending = Some(queue);
        ctx.dos.handlers.end_by = Some(ctx.timers.now() + END_LIMIT);
        ctx.timers.remove_delay(task);
        ctx.timers.limit = Some(task);
        // Above any handler, so that one that never waits doesn't keep the
        // run from ending when the time is up.
        ctx.mem.write_u8(task + crate::execlist::LN_PRI, 127);
    }
    let deadline = ctx.dos.handlers.end_by.expect("set with the queue");
    while let Some((entry, action)) = ctx
        .dos
        .handlers
        .ending
        .as_ref()
        .and_then(|queue| queue.front().copied())
    {
        let in_flight = ctx.dos.guest_io.waiting(task);
        if !in_flight {
            // A timer entry of this task's, so that waiting ends with the time.
            // A new one for each packet: the last may have been spent early,
            // on a handler that could not answer any more.
            ctx.timers.remove_delay(task);
            let left = deadline.saturating_duration_since(ctx.timers.now());
            ctx.timers.delay_deadline(task, left);
        }
        // One the program took off the list may be freed, and one with no
        // `dol_Task` has ended.
        let port = if crate::dosdevlist::is_listed(ctx.mem, ctx.dos, entry) {
            ctx.mem.read_u32(entry + DOL_TASK_OFFSET)
        } else {
            0
        };
        let mut answered = true;
        if in_flight || port != 0 {
            let out_of_time = ctx.timers.now() >= deadline;
            answered = !out_of_time
                && match exchange(
                    ctx,
                    port,
                    action,
                    [0; 7],
                    Transfer::None,
                    0,
                    "exit",
                    "would deadlock",
                ) {
                    Ok(Outcome::Switched) => return Ok(false),
                    Ok(Outcome::Done(reply)) => {
                        if action == ACTION_FLUSH {
                            ctx.dos.handlers.flushed = reply.is_ok_and(|reply| reply.res1 != 0);
                        }
                        true
                    }
                    // Nothing can run any more: it will not answer.
                    Err(_) => false,
                };
        }
        let queue = ctx.dos.handlers.ending.as_mut().expect("set above");
        queue.pop_front();
        if !answered {
            queue.retain(|&(other, _)| other != entry);
            ctx.dos.guest_io.abandon(ctx.tasks, task);
            let name = entry_name(ctx.mem, entry);
            let report = unanswered(&name, action, ctx.dos.handlers.flushed);
            ctx.dos.handlers.problems.push(report);
        }
    }
    ctx.timers.remove_delay(task);
    ctx.timers.limit = None;
    Ok(true)
}

/// The report on a handler that did not answer `action` as the program ended;
/// `flushed` is whether it did `ACTION_FLUSH` before.
fn unanswered(name: &str, action: u32, flushed: bool) -> String {
    let what = match (action, flushed) {
        (ACTION_FLUSH, _) => {
            "ACTION_FLUSH as the program ended; what it had not written yet is lost"
        }
        // PFS3 does not while there is a lock on its volume.
        (_, true) => {
            "ACTION_DIE as the program ended, though it did ACTION_FLUSH, so what it had cached \
             is written"
        }
        (_, false) => {
            "ACTION_DIE as the program ended, and ACTION_FLUSH failed; what it had not written \
             yet may be lost"
        }
    };
    format!("the handler of {name}: did not answer {what}")
}

/// `DeviceProc` (`D1` = name `CString*`), the one from before
/// `GetDeviceProc()`: `D0` = the port, `IoErr()` = the lock the name is
/// relative to, 0 for a device. NULL with an error code if there is none.
///
/// Nothing gives that lock back, so it is not the caller's: a name without a
/// colon gets the current directory's own, and the runtime keeps one for each
/// volume or assign ([`shared_lock`]). So there is none for an assign to a path,
/// error 218, but the first use of a `DLT_LATE` one is made here too (measured on
/// Kickstart 3.1 and 3.2 with `fixtures/assigncalls`).
pub(crate) fn device_proc_handler<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    let name = crate::guestmem::read_c_string(ctx.mem, ctx.cpu.data_register(DataRegister(1)));
    call(ctx, 0, |ctx| {
        let done = device_proc_steps(ctx, &name)?;
        Ok((done.0, Some(done.1 as i32)))
    })?;
    Ok(())
}

fn device_proc_steps<C: Cpu>(ctx: &mut HandlerContext<'_, C>, name: &[u8]) -> Flow<(u32, u32)> {
    let what = "DeviceProc";
    if let Some(colon) = name.iter().position(|&c| c == b':') {
        let (listed, late) = once(ctx, |ctx| path_assign(ctx, &name[..colon]))?;
        if listed != 0 {
            let first = crate::dossteps::Search::First;
            match crate::dossteps::find_dir(ctx, what, &name[..=colon], first, 0) {
                Ok(Some(target)) => crate::dossteps::release(ctx, what, target)?,
                Ok(None) | Err(Stop::Host | Stop::Elsewhere(_)) => {}
                Err(stop) => return Err(stop),
            }
        }
        if late == NONBINDING {
            return Err(Stop::Dos(ERROR_DEVICE_NOT_MOUNTED));
        }
    }
    step(ctx, |ctx| device_proc_now(ctx, what, name)).map(|done| done.pair())
}

const NONBINDING: u32 = 1;
const LATE: u32 = 2;

/// Whether the assign `name` is to a path and on the device list, and then or
/// otherwise which kind it is, or 0. One of the runtime's own that is late is
/// looked up for that.
fn path_assign<C: Cpu>(ctx: &mut HandlerContext<'_, C>, name: &[u8]) -> (u32, u32) {
    let name = crate::guestmem::guest_name(name);
    let entry = crate::dosdevlist::entry_for_path(ctx.mem, ctx.dos, &name);
    if let Some(entry) = entry {
        return match crate::dosdevlist::assigned_path(ctx.mem, entry) {
            Some((_, false)) => (1, NONBINDING),
            Some((_, true)) => (1, LATE),
            None => (0, 0),
        };
    }
    let vfs = ctx.dos.vfs.as_ref();
    match vfs.and_then(|vfs| vfs.path_assign_is_late(&name)) {
        Some(false) => (0, NONBINDING),
        Some(true) => (0, LATE),
        None => (0, 0),
    }
}

fn device_proc_now<C: Cpu>(ctx: &mut HandlerContext<'_, C>, what: &str, name: &[u8]) -> Flow<Done> {
    let found = match device_proc(ctx, name, what)? {
        Some(Outcome::Switched) => return Err(Stop::Parked),
        Some(Outcome::Done(found)) => found.map(|found| (found.port, found.lock)),
        None => {
            let name = crate::guestmem::guest_name(name);
            match name.find(':') {
                Some(colon) => {
                    let lock = shared_lock(ctx.heap, ctx.mem, ctx.dos, &name[..=colon]);
                    // Still late: there is no such directory.
                    let vfs = ctx.dos.vfs.as_ref();
                    let late = vfs.and_then(|vfs| vfs.path_assign_is_late(&name[..colon]));
                    match late {
                        Some(true) => Err(crate::dosfile::ERROR_OBJECT_NOT_FOUND),
                        _ => lock,
                    }
                }
                None => {
                    let current_dir = ctx
                        .mem
                        .read_u32(ctx.current_task + crate::exectask::PR_CURRENT_DIR_OFFSET);
                    ctx.dos
                        .fs_port_addr(ctx.heap, ctx.mem)
                        .map(|port| (port, current_dir))
                }
            }
        }
    };
    let (port, lock) = found.map_err(Stop::Dos)?;
    Ok(Done::Pair(port, lock))
}

/// The packet port and the one lock `DeviceProc()` gives for `prefix`, a volume
/// or assign with its colon. An assign that has been changed since gets a new
/// one, and the old goes, as an assign's own lock does.
fn shared_lock(
    heap: &mut GuestHeap,
    mem: &mut dyn AddressSpace,
    dos: &mut DosState,
    prefix: &str,
) -> Result<(u32, u32), i32> {
    let (port, lock) = crate::dosdevproc::port_and_lock(heap, mem, dos, prefix)?;
    let key = prefix.to_ascii_uppercase();
    if let Some(&kept) = dos.handlers.device_proc_locks.get(&key) {
        let (kept_addr, lock_addr) = (addr_from_bptr(kept), addr_from_bptr(lock));
        if dos.same_lock(kept_addr, lock_addr) == crate::doslock::LOCK_SAME {
            dos.unlock(heap, lock_addr);
            return Ok((port, kept));
        }
        dos.unlock(heap, kept_addr);
    }
    dos.handlers.device_proc_locks.insert(key, lock);
    Ok((port, lock))
}

/// Where a handler's partition is, as a `DosEnvec`.
pub(crate) struct Mount<'a> {
    pub unit: u32,
    /// The `DosEnvec`'s longwords, `de_TableSize` first.
    pub environment: &'a [u32],
    pub handler: Handler<'a>,
}

/// The filesystem to serve it.
pub(crate) enum Handler<'a> {
    File(&'a std::path::Path),
    /// Out of the disk's RDB.
    Driver(crate::rdbdisk::Driver),
}

/// The stack and priority a handler of `-D ...,handler` gets, if the RDB it is
/// from does not say: a mountlist's are not to be had, and these are what hard
/// disk partitions commonly have or more.
const MOUNT_STACK: u32 = 16 * 1024;
const MOUNT_PRIORITY: u32 = 10;

impl DosState {
    /// Puts the device `name` on the list, to be served by a handler in a host
    /// file (`-D ...,mount=NAME,handler=FILE`) or in the disk's RDB
    /// (`,handler`): what the `Mount` command makes of a mountlist entry with a
    /// `Device`, or a real system of a partition when it boots. The handler is
    /// loaded here, so that a bad one is an error before the program starts.
    pub(crate) fn mount_handler(
        &mut self,
        heap: &mut GuestHeap,
        mem: &mut dyn AddressSpace,
        name: &str,
        mount: Mount<'_>,
    ) -> Result<(), String> {
        let full = || "the guest heap is full".to_string();
        self.check_mount_name(name)?;
        if crate::dosdevlist::has_entry_named(mem, self, name) {
            return Err(format!("{name}: is already mounted"));
        }
        let mut stack = MOUNT_STACK;
        let mut priority = MOUNT_PRIORITY;
        let mut global_vec = -1i32 as u32;
        let (called, file, seglist) = match mount.handler {
            Handler::File(path) => (
                path.display().to_string(),
                path.file_name()
                    .map(|f| crate::dosdev::latin1_bytes(&f.to_string_lossy()))
                    .unwrap_or_default(),
                self.load_seg_from_host_path(heap, mem, path),
            ),
            Handler::Driver(driver) => {
                stack = driver.stack_size.unwrap_or(stack);
                priority = driver.priority.map_or(priority, |p| p as u32);
                global_vec = driver.global_vec.map_or(global_vec, |g| g as u32);
                let called = format!("in the disk's RDB for {:#010x}", driver.dos_type);
                // An overlaid one would read on in its file, and has none.
                let seglist = self
                    .load_seg_from_bytes(heap, mem, name, driver.segments, 0)
                    .and_then(|(seglist, overlaid)| {
                        if overlaid {
                            Err(crate::dosfile::ERROR_FILE_NOT_OBJECT)
                        } else {
                            Ok(seglist)
                        }
                    });
                (called, Vec::new(), seglist)
            }
        };
        let seglist = seglist.map_err(|code| {
            let why = match code {
                crate::dosfile::ERROR_FILE_NOT_OBJECT => "not an Amiga executable".to_string(),
                crate::dosfile::ERROR_OBJECT_NOT_FOUND => "no such file".to_string(),
                code => format!("DOS error {code}"),
            };
            format!("can't load the handler {called}: {why}")
        })?;
        let mut block = |size: u32| {
            let addr = heap.alloc(&mut *mem, size).map_err(|_| full())?;
            for i in 0..size {
                mem.write_u8(addr + i, 0);
            }
            Ok::<u32, String>(addr)
        };
        let device_name = b"scsi.device";
        let file = &file[..file.len().min(255)];
        // `struct FileSysStartupMsg`: fssm_Unit, fssm_Device, fssm_Environ,
        // fssm_Flags. The names have a NUL behind them, as `Mount` gives them:
        // handlers pass the text to OpenDevice() as it is.
        let fssm = block(16)?;
        let environment = block(mount.environment.len() as u32 * 4)?;
        let device = block(device_name.len() as u32 + 2)?;
        let handler = block(file.len() as u32 + 2)?;
        write_bstr(mem, device, device_name);
        write_bstr(mem, handler, file);
        for (i, &value) in mount.environment.iter().enumerate() {
            mem.write_u32(environment + i as u32 * 4, value);
        }
        mem.write_u32(fssm, mount.unit);
        mem.write_u32(fssm + 4, bptr_from_addr(device));
        mem.write_u32(fssm + 8, bptr_from_addr(environment));
        let entry = crate::dosdevlist::add_device(heap, mem, self, name).ok_or_else(full)?;
        for (offset, value) in [
            (DOL_HANDLER_OFFSET, bptr_from_addr(handler)),
            (DOL_STACKSIZE_OFFSET, stack),
            (DOL_PRIORITY_OFFSET, priority),
            (DOL_STARTUP_OFFSET, bptr_from_addr(fssm)),
            (DOL_SEGLIST_OFFSET, seglist),
            (DOL_GLOBVEC_OFFSET, global_vec),
        ] {
            mem.write_u32(entry + offset, value);
        }
        self.handlers.mounted.push(name.to_string());
        self.handlers.to_start.push_back(name.to_string());
        Ok(())
    }
}

/// The `DosEnvec` for a disk of `sectors` blocks with no partition table: one
/// partition from its first block to its last, in cylinders that come out
/// even. `dos_type` is the first longword of the disk.
pub(crate) fn whole_disk_environment(sectors: u64, dos_type: u32) -> Vec<u32> {
    let geometry = crate::diskimage::Geometry::for_sectors(sectors);
    let (surfaces, track) = if geometry.heads == 2 {
        (2, geometry.track_sectors)
    } else if sectors.is_multiple_of(32) {
        // What a hardfile in UAE has by default.
        (1, 32)
    } else {
        (1, 1)
    };
    let cylinders = u32::try_from(sectors / u64::from(surfaces * track)).unwrap_or(u32::MAX);
    // `DOS\0` for a disk that says nothing.
    let dos_type = if dos_type >> 8 == 0 {
        0x444F_5300
    } else {
        dos_type
    };
    vec![
        16,  // de_TableSize: up to de_DosType
        128, // de_SizeBlock
        0,   // de_SecOrg
        surfaces,
        1, // de_SectorPerBlock
        track,
        2, // de_Reserved
        0, // de_PreAlloc
        0, // de_Interleave
        0, // de_LowCyl
        cylinders.saturating_sub(1),
        30,          // de_NumBuffers
        0,           // de_BufMemType: MEMF_ANY
        0x7FFF_FFFF, // de_MaxTransfer
        0xFFFF_FFFE, // de_Mask
        0,           // de_BootPri
        dos_type,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// (surfaces, blocks per track, last cylinder, DOS type).
    fn shape(sectors: u64, dos_type: u32) -> (u32, u32, u32, u32) {
        let env = whole_disk_environment(sectors, dos_type);
        assert_eq!(env.len() as u32, env[0] + 1, "de_TableSize");
        assert_eq!(
            u64::from(env[3]) * u64::from(env[5]) * u64::from(env[10] + 1),
            sectors,
            "every block is in the partition, and no other"
        );
        (env[3], env[5], env[10], env[16])
    }

    #[test]
    fn only_a_flush_that_worked_is_said_to_have_written_the_cache() {
        assert!(unanswered("A", ACTION_DIE, true).ends_with("is written"));
        assert!(unanswered("A", ACTION_DIE, false).ends_with("may be lost"));
        assert!(unanswered("A", ACTION_FLUSH, false).ends_with("is lost"));
    }

    #[test]
    fn device_proc_keeps_one_lock_for_a_volume() {
        let dir = std::env::temp_dir().join(format!("volamos-deviceproc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x40000);
        let mut mem = crate::memory::FlatMemory::new(0x40000);
        let vfs = crate::vfs::Vfs::new(crate::vfs::VfsConfig {
            volumes: vec![("SYS".to_string(), dir.clone())],
            cwd: "SYS:".to_string(),
            ..Default::default()
        })
        .unwrap();
        let mut dos = DosState::new(Some(vfs));
        let first = shared_lock(&mut heap, &mut mem, &mut dos, "SYS:").unwrap();
        let locks = dos.locks.len();
        for _ in 0..3 {
            assert_eq!(
                shared_lock(&mut heap, &mut mem, &mut dos, "sys:").unwrap(),
                first
            );
        }
        assert_eq!(dos.locks.len(), locks);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_disk_without_a_partition_table_is_one_partition_of_exactly_its_size() {
        assert_eq!(shape(1760, 0x444F_5301), (2, 11, 79, 0x444F_5301));
        assert_eq!(shape(2048, 0x5046_5303), (1, 32, 63, 0x5046_5303));
        assert_eq!(shape(2049, 0), (1, 1, 2048, 0x444F_5300));
    }
}
