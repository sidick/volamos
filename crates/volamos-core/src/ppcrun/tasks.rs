//! PowerPC tasks that no 68k process has asked for (issue #709):
//! `CreateTaskPPC` and what goes with it, and the callbacks of `SnoopTask`.
//!
//! # A task of its own is a process
//!
//! "If such a task performs 68K calls, a new mirror process on the 68K side is
//! created" (`CreateTaskPPC`'s autodoc). Here it has that process from the
//! start, and is to it what the PowerPC side of any process is, but that it is
//! in PowerPC code from the first ([`Frame::Task`]), not from a `RunPPC` on. So
//! [`crate::taskswitch`] and `Run68K` need to know nothing of it.
//!
//! The process has not run any 68k code of its own: its `pc` is where the
//! `rts` of a process's code goes back to, so that it ends like any other as
//! soon as there is no PowerPC code to run ([`end_task_code`]).
//!
//! # Ground truth
//!
//! `powerpc.doc` and `powerpc/tasksPPC.h`, as for [`super`]; WarpOS's
//! `History.txt` for `TASKATTR_NOTIFYMSG`. For the mirror process (its name,
//! priority and stack), the smallest PowerPC stack, limits of values, and the
//! order of the callbacks, PiStorm's library.
//!
//! # Limits
//!
//! - All PowerPC tasks take turns: priorities, NICE values, `SetScheduling` and
//!   `TASKATTR_ATOMIC` are only noted.
//! - `SNOOP_EXIT` callbacks are for tasks that `CreateTaskPPC` made. The
//!   PowerPC side of a process ends with that, with no code of its own running.

use super::functions::{answer, argument};
use super::{
    AsyncRun68k, CALL_FRAME, END_OF_TASK, FRAME_ALIGN, Frame, LINKAGE_AREA, PpcRuntime, PpcTask,
    REGISTER_ARGUMENTS, RETURN_FROM_SNOOP, RETURN_FROM_TASK, allocate_side, become_run_68k, failed,
    make_side, pp, task_ppc, unlock_task_list, wait_for_the_other_side,
};
use crate::cpu::{AddressRegister, Cpu, DataRegister};
use crate::dispatch::{DispatchError, HandlerContext, TASK_EXIT_STUB_ADDR};
use crate::execlist::LN_PRI;
use crate::execmem::{MEMF_CLEAR, MEMF_PUBLIC, alloc_aligned_block, free_aligned_block};
use crate::execsem::{Obtained, obtain_or_block};
use crate::exectask::{
    PRF_CLOSEINPUT, PRF_CLOSEOUTPUT, SpawnSpec, end_from_outside, spawn_process, tag_data,
};
use crate::guestmem::read_c_string;
use crate::memory::AddressSpace;
use crate::taskswitch::TaskScheduler;
use volamos_ppc::PpcState;

/// `CreateTaskPPC`'s tags (`powerpc/tasksPPC.h`).
mod taskattr {
    const TAGS: u32 = 0x8010_0000;
    pub const CODE: u32 = TAGS;
    pub const EXITCODE: u32 = TAGS + 1;
    pub const NAME: u32 = TAGS + 2;
    pub const PRI: u32 = TAGS + 3;
    pub const STACKSIZE: u32 = TAGS + 4;
    pub const R2: u32 = TAGS + 5;
    /// The first of eight, up to `r10`.
    pub const R3: u32 = TAGS + 6;
    pub const SYSTEM: u32 = TAGS + 14;
    pub const MOTHERPRI: u32 = TAGS + 15;
    pub const BAT: u32 = TAGS + 16;
    pub const NICE: u32 = TAGS + 18;
    pub const INHERITR2: u32 = TAGS + 19;
    pub const ATOMIC: u32 = TAGS + 20;
    pub const NOTIFYMSG: u32 = TAGS + 21;
}

/// `tp_Flags` for each of the tags that has one.
const FLAGS: [(u32, u32); 3] = [
    (taskattr::SYSTEM, 1 << 0),
    (taskattr::BAT, 1 << 1),
    (taskattr::ATOMIC, 1 << 4),
];

/// "If this tag is omitted the default stack size will be 16K", but PiStorm's
/// library never makes one of less than this, and calls of the C library take
/// more than on the 68k.
const MIN_STACK_SIZE: u32 = 0x1_0000;
/// The stack of the mirror process.
const MIRROR_STACK_SIZE: u32 = 0x2_0000;

/// `SnoopTask`'s tags.
const SNOOP_CODE: u32 = 0x8010_3000;
const SNOOP_DATA: u32 = SNOOP_CODE + 1;
const SNOOP_TYPE: u32 = SNOOP_CODE + 2;
const SNOOP_START: u32 = 1;
const SNOOP_EXIT: u32 = 2;

/// Who has made a task, for a [`SNOOP_START`] callback.
const CREATOR_PPC: u32 = 1;
const CREATOR_68K: u32 = 2;

/// A callback of `SnoopTask`'s.
pub(super) struct Snoop {
    id: u32,
    /// [`SNOOP_START`] or [`SNOOP_EXIT`].
    kind: u32,
    code: u32,
    /// Its `r2`.
    data: u32,
}

/// The [`Snoop`]s being called for one event.
pub(super) struct SnoopCalls {
    /// The numbers of those still to be called, the last first.
    rest: Vec<u32>,
    /// `r3` to `r6`.
    arguments: [u32; 4],
    /// `r1` for them.
    pub(super) frame: u32,
    /// The registers of the code that goes on after.
    pub(super) resume: Box<PpcState>,
    then: Then,
    /// As in the other kinds of [`Frame`].
    pub(super) number: u64,
}

/// What is to be done when callbacks are.
#[derive(Clone, Copy)]
enum Then {
    Nothing,
    /// The task with this number is new, and starts. Before, it could end while
    /// callbacks for its start are still to come.
    Start(u32),
    /// That one is removed. It has been held meanwhile: it can't end, and
    /// another task can't get its memory.
    Remove(u32),
}

impl PpcRuntime {
    /// The task with this number.
    fn by_id(&mut self, id: u32) -> Option<&mut PpcTask> {
        self.tasks.values_mut().find(|pair| pair.id == id)
    }

    /// Holds the task with this number, or no longer.
    fn hold(&mut self, scheduler: &mut TaskScheduler, id: u32, held: bool) {
        if let Some(pair) = self.by_id(id) {
            // Two tasks during an asynchronous call, one otherwise.
            scheduler.set_held(pair.task_68k, held);
            scheduler.set_held(pair.task_ppc, held);
        }
    }

    /// These calls are over, though they haven't returned: a task that waits
    /// for the end of callbacks goes on, also if it was to be removed.
    pub(super) fn left_without_returning(
        &mut self,
        scheduler: &mut TaskScheduler,
        frames: Vec<Frame>,
    ) {
        for frame in frames {
            let Frame::Snoop(calls) = frame else {
                continue;
            };
            if let Then::Start(id) | Then::Remove(id) = calls.then {
                self.hold(scheduler, id, false);
            }
            if let Then::Remove(id) = calls.then
                && let Some(pair) = self.by_id(id)
            {
                pair.ending = false;
            }
        }
    }

    /// Whether `task_ppc` is on the guest's list of tasks: one that has ended
    /// can be while that is locked.
    fn has_task(&self, task_ppc: u32) -> bool {
        self.ended.contains(&task_ppc) || self.tasks.values().any(|p| p.task_ppc == task_ppc)
    }
}

// --- Creation ---

/// `CreateTaskPPC` (LVO -336: `r4` = tags). `r3` = the `struct TaskPPC`, or 0
/// without `TASKATTR_CODE` or `TASKATTR_NAME`, which "MUST be specified", or
/// without memory.
///
/// The code returns to `TASKATTR_EXITCODE`'s with `r2` as it was given, and the
/// task ends when that returns, or has called `DeleteTaskPPC` as in WarpOS.
///
/// Its process has the directories, variables and console of the caller's, and
/// `NIL:` as its input and output. On a real machine they would be those of the
/// library's own process, which made it.
pub(super) fn create_task_ppc<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    // "No new tasks are created" while the list is locked by another.
    let lock = ctx.ppc.task_list_lock;
    let obtained = obtain_or_block(ctx, lock, false, None)
        .map_err(|error| super::renamed(error, "CreateTaskPPC", -336))?;
    if obtained == Obtained::Blocked {
        return Ok(());
    }
    let tags = argument(ctx, 0);
    let made = create_from_tags(ctx, tags);
    let caller = ctx.ppc.caller(ctx.current_task);
    let unlocked = unlock_task_list(ctx, caller);
    debug_assert_eq!(unlocked, Ok(()), "just locked");
    answer(ctx, made.unwrap_or(0));
    if let Some(made) = made {
        let side = ctx.current_task;
        let creator = ctx.ppc.pair(side).task_ppc;
        let code = tag_data(ctx.mem, tags, taskattr::CODE).unwrap_or(0);
        let id = ctx.mem.read_u32(made + task_ppc::ID);
        let arguments = [made, code, creator, CREATOR_PPC];
        call_snoops(ctx, SNOOP_START, arguments, Then::Start(id))?;
    }
    Ok(())
}

/// Makes the task and its process, which is ready to run.
fn create_from_tags<C: Cpu>(ctx: &mut HandlerContext<'_, C>, tags: u32) -> Option<u32> {
    let side = ctx.current_task;
    let tag = |mem: &C::Memory, id| tag_data(mem, tags, id).filter(|&value| value != 0);
    let code = tag(ctx.mem, taskattr::CODE)?;
    let name = read_c_string(ctx.mem, tag(ctx.mem, taskattr::NAME)?);
    let size = tag(ctx.mem, taskattr::STACKSIZE).unwrap_or(0);

    let (made, stack) = allocate_side(ctx, &name, size.max(MIN_STACK_SIZE))?;
    let stack_start = stack.block.start;
    let creator = ctx.ppc.pair(side);
    let (process, creator_ppc, creator_r2) =
        (creator.task_68k, creator.task_ppc, creator.cpu.state.gpr[2]);
    // During an asynchronous call the running task is no process to be the
    // new one's parent.
    ctx.dos.switch_process(side, false, process);
    ctx.current_task = process;
    let mirror = spawn_process(
        ctx,
        SpawnSpec {
            entry: TASK_EXIT_STUB_ADDR,
            stack_size: MIRROR_STACK_SIZE,
            name: format!("{}_68K", String::from_utf8_lossy(&name)),
            priority: 0,
            args: None,
            input: None,
            output: None,
            error: 0,
            flags: PRF_CLOSEINPUT | PRF_CLOSEOUTPUT,
            console: None,
            window: None,
            exit_code: 0,
            exit_data: 0,
            current_dir: None,
            home_dir: None,
            copy_vars: true,
            cli_command_name: None,
            seglist: 0,
        },
    );
    ctx.current_task = side;
    ctx.dos.switch_process(process, false, side);
    let Some(mirror) = mirror else {
        free_aligned_block(ctx, stack_start);
        free_aligned_block(ctx, made);
        return None;
    };

    let mut pair = make_side(ctx, mirror, made, stack);
    let mem = &mut *ctx.mem;
    let r2 = match tag(mem, taskattr::INHERITR2) {
        Some(_) => creator_r2,
        None => tag(mem, taskattr::R2).unwrap_or(0),
    };
    let (priority, nice) = match tag(mem, taskattr::MOTHERPRI) {
        Some(_) => (
            mem.read_u8(creator_ppc + LN_PRI),
            mem.read_u32(creator_ppc + task_ppc::NICE),
        ),
        None => (
            tag(mem, taskattr::PRI).unwrap_or(0) as u8,
            nice_value(tag(mem, taskattr::NICE).unwrap_or(0)),
        ),
    };
    mem.write_u8(made + LN_PRI, priority);
    mem.write_u32(made + task_ppc::NICE, nice);
    let flags = FLAGS.iter().filter(|(id, _)| tag(mem, *id).is_some());
    let flags = flags.fold(0, |flags, (_, flag)| flags | flag);
    mem.write_u32(made + task_ppc::FLAGS, flags);
    let message = tag(mem, taskattr::NOTIFYMSG).unwrap_or(0);
    mem.write_u32(made + task_ppc::MESSAGE_RIP, message);

    let state = &mut pair.cpu.state;
    state.pc = code;
    state.lr = ctx.ppc.return_stub(RETURN_FROM_TASK);
    state.gpr[2] = r2;
    for n in 0..8 {
        state.gpr[3 + n] = tag(mem, taskattr::R3 + n as u32).unwrap_or(0);
    }
    let outermost = pair.stacks[0].block.end - FRAME_ALIGN;
    let frame = (outermost - LINKAGE_AREA - REGISTER_ARGUMENTS) & !(FRAME_ALIGN - 1);
    mem.write_u32(frame, outermost);
    pair.cpu.state.gpr[1] = frame;
    pair.calls.starts();
    pair.created = true;
    pair.frames.push(Frame::Task {
        exit_code: tag(mem, taskattr::EXITCODE),
        r2,
    });
    ctx.ppc.tasks.insert(mirror, pair);
    ctx.tasks.start_in_powerpc(mirror);
    Some(made)
}

/// `CreatePPCTask` (LVO -102: `A0` = tags). `D0` = the `struct TaskPPC`, or 0.
/// "This function does nothing else then calling powerpc/CreateTaskPPC through
/// a context switch": with a `RunPPC` of it.
pub(crate) fn create_ppc_task_handler<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    let tags = ctx.cpu.address_register(AddressRegister(0));
    let base = ctx.ppc.base;
    let Some(args) = alloc_aligned_block(ctx, pp::SIZE, MEMF_PUBLIC | MEMF_CLEAR, 32) else {
        ctx.cpu.set_data_register(DataRegister(0), 0);
        return Ok(());
    };
    ctx.mem.write_u32(args + pp::CODE, base);
    ctx.mem.write_u32(args + pp::OFFSET, CREATE_TASK_PPC as u32);
    ctx.mem.write_u32(args + pp::REGS, base);
    ctx.mem.write_u32(args + pp::REGS + 4, tags);
    ctx.cpu.set_address_register(AddressRegister(0), args);
    ctx.cpu.set_address_register(AddressRegister(6), base);
    ctx.continuations.trampoline(
        ctx.cpu,
        ctx.mem,
        base.wrapping_add(RUN_PPC as u32),
        move |ctx: &mut HandlerContext<'_, C>| {
            let status = ctx.cpu.data_register(DataRegister(0));
            let made = match status {
                super::PPERR_SUCCESS => ctx.mem.read_u32(args + pp::REGS),
                _ => 0,
            };
            free_aligned_block(ctx, args);
            ctx.cpu.set_data_register(DataRegister(0), made);
            Ok(())
        },
    );
    Ok(())
}

const RUN_PPC: i32 = -30;
const CREATE_TASK_PPC: i32 = -336;

// --- The end ---

/// The code of a task has returned, or its exit code.
pub(super) fn end_task_code<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    let side = ctx.current_task;
    let end = ctx.ppc.return_stub(RETURN_FROM_TASK);
    ctx.ppc.drop_callbacks(ctx.tasks, side);
    let pair = ctx.ppc.pair(side);
    if let Some(Frame::Task { exit_code, r2 }) = pair.frames.last_mut()
        && let Some(exit_code) = exit_code.take()
    {
        let state = &mut pair.cpu.state;
        state.gpr[2] = *r2;
        state.pc = exit_code;
        state.lr = end;
        pair.calls.starts();
        return Ok(());
    }
    delete_self(ctx)
}

/// `DeleteTaskPPC` (LVO -342: `r4` = `struct TaskPPC`, or `NULL` for the
/// caller), for a task that `CreateTaskPPC` made: the PowerPC side of a process
/// is that's to end.
///
/// "It's not encouraged to delete other tasks": as with exec's `RemTask`, what
/// the other was in the middle of stays as it was, but its process ends as if
/// it had returned.
pub(super) fn delete_task_ppc<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    let side = ctx.current_task;
    let own = ctx.ppc.pair(side).task_ppc;
    let task_ppc = match argument(ctx, 0) {
        0 => own,
        other => other,
    };
    if ctx.ppc.ended.contains(&task_ppc) {
        return Ok(());
    }
    let mut tasks = ctx.ppc.tasks.values();
    let fail = |message: String| Err(failed("DeleteTaskPPC", -342, message));
    let Some(pair) = tasks.find(|pair| pair.task_ppc == task_ppc) else {
        return fail(format!("{task_ppc:#010x} is no PowerPC task"));
    };
    if !pair.created {
        return fail(format!(
            "{task_ppc:#010x} is the PowerPC side of a process, which CreateTaskPPC hasn't made: \
             it ends with that"
        ));
    }
    if pair.ending {
        // It is on its way: neither twice, nor the callbacks.
        return Ok(());
    }
    if task_ppc == own {
        return delete_self(ctx);
    }
    let id = pair.id;
    ctx.ppc.by_id(id).expect("just found").ending = true;
    call_snoops(ctx, SNOOP_EXIT, [task_ppc, 0, 0, 0], Then::Remove(id))
}

/// Has the calling task end once the callbacks are done.
fn delete_self<C: Cpu + 'static>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let side = ctx.current_task;
    let end = ctx.ppc.return_stub(END_OF_TASK);
    let pair = ctx.ppc.pair(side);
    pair.cpu.state.pc = end;
    pair.ending = true;
    let task_ppc = pair.task_ppc;
    call_snoops(ctx, SNOOP_EXIT, [task_ppc, 0, 0, 0], Then::Nothing)
}

/// The end of the calling task: only its process goes on, which then ends.
pub(super) fn finish_task<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    let side = ctx.current_task;
    let again = ctx.ppc.return_stub(END_OF_TASK);
    let pair = ctx.ppc.pair(side);
    if let Some(AsyncRun68k::Running { parked, number }) = pair.run_68k.take() {
        // First a `WaitFor68K`, as at the end of a `RunPPC`'s code.
        pair.cpu.state.pc = again;
        return become_run_68k(ctx, None, parked, number);
    }
    if pair.task_68k != side {
        // It was called asynchronously by 68k code of its own process.
        return wait_for_the_other_side(ctx, "DeleteTaskPPC", -342);
    }
    pair.run_ppc = None;
    let frames = std::mem::take(&mut pair.frames);
    ctx.ppc.left_without_returning(ctx.tasks, frames);
    ctx.cpu.set_data_register(DataRegister(0), 0);
    ctx.cpu.set_pc(TASK_EXIT_STUB_ADDR);
    Ok(())
}

/// The callbacks are done.
fn after_snoops<C: Cpu>(ctx: &mut HandlerContext<'_, C>, then: Then) {
    match then {
        Then::Nothing => {}
        Then::Start(id) => {
            // Unless another task is removing it, which holds it too.
            if ctx.ppc.by_id(id).is_some_and(|pair| !pair.ending) {
                ctx.ppc.hold(ctx.tasks, id, false);
            }
        }
        Then::Remove(id) => {
            // Unless its process has been removed meanwhile.
            if let Some(process) = ctx.ppc.by_id(id).map(|pair| pair.task_68k) {
                end_from_outside(ctx, process);
            }
        }
    }
}

// --- Callbacks ---

/// `SnoopTask` (LVO -714: `r4` = tags). `r3` = a number for `EndSnoopTask`, or
/// 0 without `SNOOP_CODE` or a known `SNOOP_TYPE`.
pub(super) fn snoop_task<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let tags = argument(ctx, 0);
    let tag = |id| tag_data(ctx.mem, tags, id).unwrap_or(0);
    let (code, data, kind) = (tag(SNOOP_CODE), tag(SNOOP_DATA), tag(SNOOP_TYPE));
    if code == 0 || !matches!(kind, SNOOP_START | SNOOP_EXIT) {
        answer(ctx, 0);
        return Ok(());
    }
    ctx.ppc.last_snoop += 1;
    let id = ctx.ppc.last_snoop;
    ctx.ppc.snoops.push(Snoop {
        id,
        kind,
        code,
        data,
    });
    answer(ctx, id);
    Ok(())
}

/// `EndSnoopTask` (LVO -720: `r4` = the number). "It's safe to pass NULL".
pub(super) fn end_snoop_task<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let id = argument(ctx, 0);
    let before = ctx.ppc.snoops.len();
    ctx.ppc.snoops.retain(|snoop| snoop.id != id);
    if id != 0 && ctx.ppc.snoops.len() == before {
        let message = format!("{id:#010x} is not from SnoopTask, or has ended");
        return Err(failed("EndSnoopTask", -720, message));
    }
    Ok(())
}

/// The calling process has got its PowerPC side, and is about to run `code`
/// there: the callbacks come first.
pub(super) fn snoop_run_ppc<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    code: u32,
) -> Result<(), DispatchError> {
    let task = ctx.current_task;
    let task_ppc = ctx.ppc.pair(task).task_ppc;
    let arguments = [task_ppc, code, task, CREATOR_68K];
    call_snoops(ctx, SNOOP_START, arguments, Then::Nothing)
}

/// Has the running task's PowerPC side call every callback of this kind, the
/// newest first, then do what `then` says, and go on where it is.
fn call_snoops<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    kind: u32,
    arguments: [u32; 4],
    then: Then,
) -> Result<(), DispatchError> {
    let of_kind = ctx.ppc.snoops.iter().filter(|snoop| snoop.kind == kind);
    let rest: Vec<_> = of_kind.map(|snoop| snoop.id).collect();
    if rest.is_empty() {
        after_snoops(ctx, then);
        return Ok(());
    }
    if let Then::Start(id) | Then::Remove(id) = then {
        ctx.ppc.hold(ctx.tasks, id, true);
    }
    let number = ctx.continuations.last_number() + 1;
    let pair = ctx.ppc.pair(ctx.current_task);
    let sp = pair.cpu.state.gpr[1];
    let frame = sp.wrapping_sub(CALL_FRAME) & !(FRAME_ALIGN - 1);
    // The program may have a stack of its own, of unknown size.
    let bottom = pair.stack_at(sp).map_or(0, |stack| stack.block.start);
    if frame < bottom || frame > sp || !ctx.mem.is_mapped(frame, CALL_FRAME) {
        let message = format!("no room on the stack ({sp:#010x}) to call a SnoopTask callback");
        return Err(failed("SnoopTask", -714, message));
    }
    pair.make_frame(ctx.mem, frame);
    ctx.mem.write_u32(frame, sp);
    pair.frames.push(Frame::Snoop(SnoopCalls {
        rest,
        arguments,
        frame,
        resume: Box::new(pair.cpu.state.clone()),
        then,
        number,
    }));
    next_snoop(ctx);
    Ok(())
}

/// Starts the next callback of the newest [`SnoopCalls`] that `EndSnoopTask`
/// has not been called for meanwhile, or ends them.
fn next_snoop<C: Cpu>(ctx: &mut HandlerContext<'_, C>) {
    let end = ctx.ppc.return_stub(RETURN_FROM_SNOOP);
    let Some(Frame::Snoop(mut calls)) = ctx.ppc.pair(ctx.current_task).frames.pop() else {
        unreachable!("its callers have seen one");
    };
    let snoops = &ctx.ppc.snoops;
    let next = std::iter::from_fn(|| calls.rest.pop())
        .find_map(|id| snoops.iter().find(|snoop| snoop.id == id))
        .map(|snoop| (snoop.code, snoop.data));
    let pair = ctx.ppc.pair(ctx.current_task);
    let Some((code, data)) = next else {
        pair.cpu.state = *calls.resume;
        after_snoops(ctx, calls.then);
        return;
    };
    let mut state = PpcState::clone(&calls.resume);
    state.pc = code;
    state.lr = end;
    state.gpr[1] = calls.frame;
    state.gpr[2] = data;
    state.gpr[3..7].copy_from_slice(&calls.arguments);
    pair.cpu.state = state;
    pair.calls.starts();
    pair.frames.push(Frame::Snoop(calls));
}

/// A callback has returned.
pub(super) fn end_snoop<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let pair = ctx.ppc.pair(ctx.current_task);
    // A `RawDoFmtPPC` started inside may have been left without returning.
    while let Some(Frame::PutCh(_)) = pair.frames.last() {
        pair.frames.pop();
    }
    if !matches!(pair.frames.last(), Some(Frame::Snoop(_))) {
        let message = "PowerPC code returned to a callback that is over".to_string();
        return Err(failed("SnoopTask", -714, message));
    }
    next_snoop(ctx);
    Ok(())
}

// --- What tasks have ---

/// `FindTaskByID` (LVO -738: `r4` = number). `r3` = the `struct TaskPPC` whose
/// `tp_Id` that is, or 0.
pub(super) fn find_task_by_id<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    let id = argument(ctx, 0);
    let live = ctx.ppc.tasks.values().map(|pair| pair.task_ppc);
    let found = live
        .chain(ctx.ppc.ended.iter().copied())
        .find(|&t| ctx.mem.read_u32(t + task_ppc::ID) == id);
    answer(ctx, found.unwrap_or(0));
    Ok(())
}

/// An error for a `struct TaskPPC` that there is not.
fn check_task<C: Cpu>(
    ctx: &HandlerContext<'_, C>,
    task_ppc: u32,
    name: &str,
    lvo: i32,
) -> Result<(), DispatchError> {
    if ctx.ppc.has_task(task_ppc) {
        return Ok(());
    }
    let message = format!("{task_ppc:#010x} is no PowerPC task");
    Err(failed(name, lvo, message))
}

/// `SetTaskPriPPC` (LVO -498: `r4` = `struct TaskPPC`, `r5` = priority). `r3` =
/// the one before. "These task priorities are completely useless from V14 on".
pub(super) fn set_task_pri_ppc<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    let (task_ppc, priority) = (argument(ctx, 0), argument(ctx, 1));
    check_task(ctx, task_ppc, "SetTaskPriPPC", -498)?;
    let old = ctx.mem.read_u8(task_ppc + LN_PRI) as i8;
    ctx.mem.write_u8(task_ppc + LN_PRI, priority as u8);
    answer(ctx, i32::from(old) as u32);
    Ok(())
}

/// `SetNiceValue` (LVO -744: `r4` = `struct TaskPPC`, `r5` = -20 to 20). `r3` =
/// the one before, and 0 for no task.
pub(super) fn set_nice_value<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let (task_ppc, nice) = (argument(ctx, 0), argument(ctx, 1));
    let mut old = 0;
    if task_ppc != 0 {
        check_task(ctx, task_ppc, "SetNiceValue", -744)?;
        old = ctx.mem.read_u32(task_ppc + task_ppc::NICE);
        ctx.mem
            .write_u32(task_ppc + task_ppc::NICE, nice_value(nice));
    }
    answer(ctx, old);
    Ok(())
}

/// The nearest NICE value there is.
fn nice_value(nice: u32) -> u32 {
    (nice as i32).clamp(-20, 20) as u32
}
