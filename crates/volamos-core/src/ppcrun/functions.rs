//! The functions of `powerpc.library` that PowerPC code calls, but for
//! `Run68K` (issue #709): signals, semaphores, messages ([`messages`]), memory, lists, tags, time,
//! information about the processor and the task's own state.
//!
//! # Mirrors
//!
//! The autodoc says of many that they are "the mirror function of" one in a
//! 68k library. Those are that library's own handler
//! ([`Function::Mirror`]), which finds its arguments in the 68k registers and
//! leaves them as they were: the 68k side waits in a `RunPPC` meanwhile.
//!
//! # Memory
//!
//! What a task allocates here is its own: `FreeAllMem` frees it, and so does
//! the task's end. So these blocks are not exec's, whose pools don't know what
//! is in them; [`PpcRuntime`] has a list of its own.
//!
//! Which mode the caches use for a block, which other tasks may use it and
//! where the MMU has it (`MEMF_CACHEOFF` and the others in
//! `powerpc/memoryPPC.h`) make no difference here, nor does the MMU setup.
//!
//! # Ground truth
//!
//! `powerpc.doc`, `powerpc/*.h` and `powerpc/*.i`, as for [`super`].
//! `ChangeStack` is not in the autodoc: its results are in
//! `powerpc/tasksPPC.h`, and what it moves is as PiStorm's library has it.

pub(crate) mod messages;

use std::io::Write as _;
use std::time::Duration;

use super::{
    CALL_FRAME, FRAME_ALIGN, Frame, PpcHandler, PpcRuntime, RETURN_FROM_PUT_CH, create_stack,
    failed, pass_to_ppc, renamed, tasks,
};
use crate::cpu::{AddressRegister, Cpu, DataRegister};
use crate::dispatch::{DispatchError, HandlerContext};
use crate::execfmt::render_format;
use crate::execlist::{self, LN_NAME, init_list_header};
use crate::execmem::{alloc_aligned_block, copy_mem_handler, copy_unread, free_aligned_block};
use crate::execsem::{self, Obtained};
use crate::exectask::{self, TC_SIGALLOC, TC_SIGRECVD};
use crate::guestmem::read_c_string;
use crate::lvos::ArgReg;
use crate::memory::AddressSpace;
use crate::powerpc::serial_text;
use crate::sanitize::PoisonReason;
use crate::utility::{self, next_tag_item_impl};

/// How a function is done.
pub(super) enum Function<C: Cpu> {
    /// By a handler that knows it is called from PowerPC code.
    Own(PpcHandler<C>),
    /// By a 68k handler, with `r4` and up in these registers and `D0` for the
    /// result.
    Mirror(PpcHandler<C>, &'static [ArgReg]),
}

impl<C: Cpu> Clone for Function<C> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<C: Cpu> Copy for Function<C> {}

impl<C: Cpu> Function<C> {
    pub(super) fn call(
        self,
        ctx: &mut HandlerContext<'_, C>,
        name: &str,
        lvo: i32,
    ) -> Result<(), DispatchError> {
        let (handler, registers) = match self {
            Self::Own(handler) => return handler(ctx),
            Self::Mirror(handler, registers) => (handler, registers),
        };
        let d: [u32; 8] = std::array::from_fn(|n| ctx.cpu.data_register(DataRegister(n as u8)));
        let a: [u32; 7] =
            std::array::from_fn(|n| ctx.cpu.address_register(AddressRegister(n as u8)));
        for (n, register) in registers.iter().enumerate() {
            let value = argument(ctx, n);
            match *register {
                ArgReg::D(d) => ctx.cpu.set_data_register(d, value),
                ArgReg::A(a) => ctx.cpu.set_address_register(a, value),
            }
        }
        let done = handler(ctx);
        let result = ctx.cpu.data_register(DataRegister(0));
        for (n, value) in (0..).zip(d) {
            ctx.cpu.set_data_register(DataRegister(n), value);
        }
        for (n, value) in (0..).zip(a) {
            ctx.cpu.set_address_register(AddressRegister(n), value);
        }
        if ctx.tasks.has_pending_switch() {
            // It blocked, and is called again with the same arguments. The
            // 68k registers were saved with those in them.
            if let Some(saved) = ctx.tasks.blocked_registers() {
                saved.d = d;
                saved.a[..7].copy_from_slice(&a);
            }
        } else {
            answer(ctx, result);
        }
        done.map_err(|error| renamed(error, name, lvo))
    }
}

/// Argument `n` of the function called: the library is before the first.
pub(super) fn argument<C: Cpu>(ctx: &mut HandlerContext<'_, C>, n: usize) -> u32 {
    let task = ctx.current_task;
    ctx.ppc.state(task).gpr[4 + n]
}

/// Sets the result of the function called.
pub(super) fn answer<C: Cpu>(ctx: &mut HandlerContext<'_, C>, value: u32) {
    let task = ctx.current_task;
    ctx.ppc.state(task).gpr[3] = value;
}

/// What does the function called `name`, if this library has it.
pub(super) fn function<C: Cpu + 'static>(name: &str) -> Option<Function<C>> {
    const D0: ArgReg = ArgReg::D(DataRegister(0));
    const D1: ArgReg = ArgReg::D(DataRegister(1));
    const A0: ArgReg = ArgReg::A(AddressRegister(0));
    const A1: ArgReg = ArgReg::A(AddressRegister(1));
    const A2: ArgReg = ArgReg::A(AddressRegister(2));
    use Function::{Mirror, Own};
    Some(match name {
        "Run68K" => Own(super::run_68k_handler),
        "WaitFor68K" => Own(super::wait_for_68k_handler),
        "FindTaskPPC" => Own(find_task_ppc),
        "AllocSignalPPC" => Own(alloc_signal_ppc),
        "FreeSignalPPC" => Own(free_signal_ppc),
        "SetSignalPPC" => Own(set_signal_ppc),
        // A `struct TaskPPC` or a 68k task, "since V11", for either.
        "SignalPPC" | "Signal68K" => Mirror(exectask::signal_handler, &[A1, D0]),
        "WaitPPC" => Own(wait_ppc),
        "WaitTime" => Own(wait_time),
        "ChangeStack" => Own(change_stack),
        "CreateTaskPPC" => Own(tasks::create_task_ppc),
        "DeleteTaskPPC" => Own(tasks::delete_task_ppc),
        "FindTaskByID" => Own(tasks::find_task_by_id),
        "SetTaskPriPPC" => Own(tasks::set_task_pri_ppc),
        "SetNiceValue" => Own(tasks::set_nice_value),
        "SnoopTask" => Own(tasks::snoop_task),
        "EndSnoopTask" => Own(tasks::end_snoop_task),
        "LockTaskList" => Own(lock_task_list),
        "UnLockTaskList" => Own(unlock_task_list),

        "InitSemaphorePPC" => Own(init_semaphore_ppc),
        "AddSemaphorePPC" => Own(add_semaphore_ppc),
        "AddUniqueSemaphorePPC" => Own(add_unique_semaphore_ppc),
        "RemSemaphorePPC" => Own(rem_semaphore_ppc),
        "FindSemaphorePPC" => Own(find_semaphore_ppc),
        "ObtainSemaphorePPC" => Own(|ctx| obtain(ctx, "ObtainSemaphorePPC", -378, false)),
        "ObtainSemaphoreSharedPPC" => {
            Own(|ctx| obtain(ctx, "ObtainSemaphoreSharedPPC", -786, true))
        }
        "AttemptSemaphorePPC" => Own(|ctx| attempt(ctx, false)),
        "AttemptSemaphoreSharedPPC" => Own(|ctx| attempt(ctx, true)),
        "TrySemaphorePPC" => Own(try_semaphore_ppc),
        "ReleaseSemaphorePPC" => Own(release_semaphore_ppc),

        "CreateMsgPortPPC" => Own(messages::create_msg_port_ppc),
        "DeleteMsgPortPPC" => Own(messages::delete_msg_port_ppc),
        "AddPortPPC" => Own(messages::add_port_ppc),
        "AddUniquePortPPC" => Own(messages::add_unique_port_ppc),
        "RemPortPPC" => Own(messages::rem_port_ppc),
        "FindPortPPC" => Own(messages::find_port_ppc),
        "WaitPortPPC" => Own(messages::wait_port_ppc),
        "PutMsgPPC" => Own(messages::put_msg_ppc),
        "PutPublicMsgPPC" => Own(messages::put_public_msg_ppc),
        "GetMsgPPC" => Own(messages::get_msg_ppc),
        "ReplyMsgPPC" => Own(messages::reply_msg_ppc),
        "SetReplyPortPPC" => Own(messages::set_reply_port_ppc),
        "AllocXMsgPPC" => Own(messages::alloc_xmsg_ppc),
        "FreeXMsgPPC" => Own(messages::free_xmsg_ppc),
        "PutXMsgPPC" => Own(messages::put_xmsg_ppc),

        "AllocVecPPC" => Own(alloc_vec_ppc),
        "FreeVecPPC" => Own(free_vec_ppc),
        "FreeAllMem" => Own(free_all_mem),
        "CreatePoolPPC" => Own(create_pool_ppc),
        "DeletePoolPPC" => Own(delete_pool_ppc),
        "AllocPooledPPC" => Own(alloc_pooled_ppc),
        "FreePooledPPC" => Own(free_pooled_ppc),
        "CopyMemPPC" => Mirror(copy_mem_handler, &[A0, A1, D0]),

        "InsertPPC" => Mirror(execlist::insert_handler, &[A0, A1, A2]),
        "AddHeadPPC" => Mirror(execlist::add_head_handler, &[A0, A1]),
        "AddTailPPC" => Mirror(execlist::add_tail_handler, &[A0, A1]),
        "RemovePPC" => Mirror(execlist::remove_handler, &[A1]),
        "RemHeadPPC" => Mirror(execlist::rem_head_handler, &[A0]),
        "RemTailPPC" => Mirror(execlist::rem_tail_handler, &[A0]),
        "EnqueuePPC" => Mirror(execlist::enqueue_handler, &[A0, A1]),
        "FindNamePPC" => Mirror(execlist::find_name_handler, &[A0, A1]),
        "NewListPPC" => Own(new_list_ppc),

        "FindTagItemPPC" => Mirror(utility::find_tag_item_handler, &[D0, A0]),
        "GetTagDataPPC" => Mirror(utility::get_tag_data_handler, &[D0, D1, A0]),
        "NextTagItemPPC" => Mirror(utility::next_tag_item_handler, &[A0]),

        // "This time is NOT absolute": here it is timer.device's, all the same.
        "GetSysTimePPC" => Mirror(exectask::get_sys_time_handler, &[A0]),
        "AddTimePPC" => Mirror(exectask::add_time_handler, &[A0, A1]),
        "SubTimePPC" => Mirror(exectask::sub_time_handler, &[A0, A1]),
        "CmpTimePPC" => Mirror(exectask::cmp_time_handler, &[A0, A1]),

        "GetInfo" => Own(get_info),
        "GetHALInfo" => Own(get_hal_info),
        "SPrintF" => Own(sprintf),
        "RawDoFmtPPC" => Own(raw_do_fmt_ppc),

        // How fast tasks react, which here is as fast for all.
        "SetScheduling" => Own(|_| Ok(())),
        // PowerPC code sees memory as it is, without caches or an MMU.
        "SetCache" | "ChangeMMU" | "SetExcMMU" | "ClearExcMMU" => Own(|_| Ok(())),
        "Super" => Own(super_mode),
        "User" => Own(user_mode),
        // There are no exception handlers yet for it to be called from.
        "IsExceptionMode" => Own(|ctx| {
            answer(ctx, 0);
            Ok(())
        }),
        // `InitSemaphorePPC` has allocated nothing here.
        "FreeSemaphorePPC" => Own(|_| Ok(())),
        _ => return None,
    })
}

/// `Super` (LVO -528). `r3` = the key for [`user_mode`]: 0, or -1 if the
/// caller was in supervisor mode already, as with PiStorm's library; the
/// autodoc doesn't say. What works there is in [`volamos_ppc::PpcState`].
///
/// Each `RunPPC` starts in user mode, and one that ends has its caller's again.
fn super_mode<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let task = ctx.current_task;
    let was = std::mem::replace(&mut ctx.ppc.state(task).supervisor, true);
    answer(ctx, if was { u32::MAX } else { 0 });
    Ok(())
}

/// `User` (LVO -534: `r4` = the key of the matching `Super`).
fn user_mode<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let task = ctx.current_task;
    if argument(ctx, 0) == 0 {
        ctx.ppc.state(task).supervisor = false;
    }
    Ok(())
}

// --- The task ---

/// `FindTaskPPC` (LVO -348: `r4` = name). `r3` = the `struct TaskPPC` with
/// that name, or 0; for `NULL` the caller's own. Case matters, as in exec's
/// `FindTask`, which it "is the mirror function of".
///
/// `tp_Msgport` and the times in the structure are 0: nothing sets them yet.
fn find_task_ppc<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let task = ctx.current_task;
    let name = argument(ctx, 0);
    let found = if name == 0 {
        ctx.ppc.pair(task).task_ppc
    } else {
        let name = read_c_string(ctx.mem, name);
        ctx.ppc
            .tasks
            .values()
            .map(|pair| pair.task_ppc)
            .find(|&t| read_c_string(ctx.mem, ctx.mem.read_u32(t + LN_NAME)) == name)
            .unwrap_or(0)
    };
    answer(ctx, found);
    Ok(())
}

/// `SetSignalPPC` (LVO -480: `r4` = new signals, `r5` = mask). `r3` = the
/// signals before. "It's possible to check for the system signals (i.e.
/// CTRL_C)": one that came for the 68k side since it waits is passed on first.
fn set_signal_ppc<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let task = ctx.current_task;
    let (signals, mask) = (argument(ctx, 0), argument(ctx, 1));
    let task_ppc = ctx.ppc.pair(task).task_ppc;
    pass_to_ppc(ctx.mem, task, task_ppc);
    let old = ctx.mem.read_u32(task_ppc + TC_SIGRECVD);
    ctx.mem
        .write_u32(task_ppc + TC_SIGRECVD, old & !mask | signals & mask);
    answer(ctx, old);
    Ok(())
}

/// Does `call`, which changes the allocated signals of the running task, for
/// both sides: that task is the process, but during an asynchronous call the
/// PowerPC side alone.
fn with_the_68k_signals<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    call: impl FnOnce(&mut HandlerContext<'_, C>) -> Result<(), DispatchError>,
) -> Result<(), DispatchError> {
    let side = ctx.current_task;
    let task = ctx.ppc.pair(side).task_68k;
    let allocated = ctx.mem.read_u32(task + TC_SIGALLOC);
    ctx.mem.write_u32(side + TC_SIGALLOC, allocated);
    call(ctx)?;
    let allocated = ctx.mem.read_u32(side + TC_SIGALLOC);
    ctx.mem.write_u32(task + TC_SIGALLOC, allocated);
    Ok(())
}

/// `AllocSignalPPC` (LVO -468: `r4` = number, or -1 for any). `r3` = the
/// number, or -1. For both sides: "a signal allocated on the 68K side is not
/// free anymore for the mirror PPC task and vice versa".
fn alloc_signal_ppc<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let mirror = Function::Mirror(
        exectask::alloc_signal_handler,
        &[ArgReg::D(DataRegister(0))],
    );
    with_the_68k_signals(ctx, |ctx| mirror.call(ctx, "AllocSignalPPC", -468))?;
    let task = ctx.current_task;
    let task_ppc = ctx.ppc.pair(task).task_ppc;
    pass_to_ppc(ctx.mem, task, task_ppc);
    let number = ctx.ppc.state(task).gpr[3];
    if number < 32 {
        // As exec's: it must not have come already.
        let received = ctx.mem.read_u32(task_ppc + TC_SIGRECVD);
        ctx.mem
            .write_u32(task_ppc + TC_SIGRECVD, received & !(1 << number));
    }
    Ok(())
}

/// `FreeSignalPPC` (LVO -474: `r4` = number, or -1 for none).
fn free_signal_ppc<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let mirror = Function::Mirror(exectask::free_signal_handler, &[ArgReg::D(DataRegister(0))]);
    with_the_68k_signals(ctx, |ctx| mirror.call(ctx, "FreeSignalPPC", -474))?;
    let task = ctx.current_task;
    let task_ppc = ctx.ppc.pair(task).task_ppc;
    pass_to_ppc(ctx.mem, task, task_ppc);
    Ok(())
}

/// `WaitPPC` (LVO -492: `r4` = signals). `r3` = those that came. It "is the
/// mirror function of exec/Wait", and gets the signals sent to either side of
/// the task.
fn wait_ppc<C: Cpu + 'static>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    wait(ctx, None).map_err(|error| renamed(error, "WaitPPC", -492))
}

/// `WaitTime` (LVO -552: `r4` = signals, or 0, `r5` = microseconds). As
/// [`wait_ppc`], but `r3` = 0 when the time is over.
fn wait_time<C: Cpu + 'static>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let time = Duration::from_micros(argument(ctx, 1).into());
    wait(ctx, Some(time)).map_err(|error| renamed(error, "WaitTime", -552))
}

fn wait<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
    timeout: Option<Duration>,
) -> Result<(), DispatchError> {
    let task = ctx.current_task;
    let mask = argument(ctx, 0);
    let task_ppc = ctx.ppc.pair(task).task_ppc;
    if let Some(signals) = exectask::wait_for_signals(ctx, task_ppc, mask, timeout)? {
        answer(ctx, signals);
    }
    Ok(())
}

/// `CHSTACK_SUCCESS` (`powerpc/tasksPPC.h`).
const CHSTACK_SUCCESS: u32 = -1i32 as u32;
/// `CHSTACK_NOMEM`.
const CHSTACK_NOMEM: u32 = 0;

/// `ChangeStack` (LVO -558: `r4` = size). `r3` = [`CHSTACK_SUCCESS`], with the
/// task on a stack of at least that size, or [`CHSTACK_NOMEM`].
///
/// The part in use is copied and its frames' links are set to the copy. A
/// pointer to something on the stack still points to the old one, which stays
/// until the task ends, or the `RunPPC` if it is a nested one. Code that has made a stack of its own can't be moved.
fn change_stack<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let task = ctx.current_task;
    let size = argument(ctx, 0);
    let pair = ctx.ppc.pair(task);
    let sp = pair.cpu.state.gpr[1];
    let Some(stack) = pair.stack_at(sp) else {
        answer(ctx, CHSTACK_NOMEM);
        return Ok(());
    };
    if size <= stack.size {
        answer(ctx, CHSTACK_SUCCESS);
        return Ok(());
    }
    let old_end = stack.block.end;
    let task_ppc = pair.task_ppc;
    let Some(new) = create_stack(ctx, task_ppc, size) else {
        answer(ctx, CHSTACK_NOMEM);
        return Ok(());
    };
    let new_end = new.block.end;
    let in_use = old_end - sp;
    let new_sp = new_end - in_use;
    copy_unread(ctx.mem, sp, new_sp, in_use);
    // Each frame's first long is where the one before it starts, further up.
    let mut frame = sp;
    loop {
        let at = new_end - (old_end - frame);
        let caller = u32::from_be_bytes(std::array::from_fn(|i| ctx.mem.peek_u8(at + i as u32)));
        if caller <= frame || caller > old_end - 4 {
            break;
        }
        ctx.mem.write_u32(at, new_end - (old_end - caller));
        frame = caller;
    }
    let pair = ctx.ppc.pair(task);
    let (id, new_start) = (pair.id, new.block.start);
    pair.stacks.push(new);
    // The procedures it is called in go back to where their frames are now, and
    // so do callbacks.
    let moved = |at: u32| match (sp..=old_end).contains(&at) {
        true => new_end - (old_end - at),
        false => at,
    };
    for frame in pair.frames.iter_mut().rev() {
        match frame {
            Frame::PutCh(call) => {
                call.frame = moved(call.frame);
                call.sp = moved(call.sp);
            }
            Frame::Snoop(calls) => {
                calls.frame = moved(calls.frame);
                calls.resume.gpr[1] = moved(calls.resume.gpr[1]);
            }
            _ => break,
        }
    }
    // But for those that wait for a nested `RunPPC`.
    let nested_in = pair.frames.iter().rev().find_map(|frame| match frame {
        Frame::RunPpc { outer, .. } => Some(outer.gpr[1]),
        _ => None,
    });
    let nested_in = nested_in.filter(|at| (sp..=old_end).contains(at));
    let waits = |at: u32| nested_in.is_some_and(|waiting| at >= waiting);
    let call_moved = |at: u32| if waits(at) { at } else { moved(at) };
    pair.calls.moved(call_moved);
    pair.cpu.state.gpr[1] = new_sp;
    if let Some(profile) = &mut ctx.ppc.profile {
        profile.moved(id, new_start, call_moved);
    }
    answer(ctx, CHSTACK_SUCCESS);
    Ok(())
}

/// `LockTaskList` (LVO -564). `r3` = the first `struct TaskPtr` of the list of
/// PowerPC tasks, whose last has a node after it with no successor, as in any
/// exec list.
///
/// Until `UnLockTaskList` a `RunPPC` or `CreateTaskPPC` of another task's that
/// would make one waits, and one that ends stays on the list with its `struct
/// TaskPPC`.
fn lock_task_list<C: Cpu + 'static>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let lock = ctx.ppc.task_list_lock;
    let obtained = execsem::obtain_or_block(ctx, lock, false, None)
        .map_err(|error| renamed(error, "LockTaskList", -564))?;
    if obtained != Obtained::Blocked {
        let first = ctx.mem.read_u32(ctx.ppc.task_list);
        answer(ctx, first);
    }
    Ok(())
}

/// `UnLockTaskList` (LVO -570).
fn unlock_task_list<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let task = ctx.ppc.caller(ctx.current_task);
    super::unlock_task_list(ctx, task).map_err(|_| {
        let message = "the caller doesn't have the list locked".to_string();
        failed("UnLockTaskList", -570, message)
    })
}

// --- Semaphores ---
//
// `struct SignalSemaphorePPC` starts with exec's `struct SignalSemaphore`, and
// these are "the mirror function" of exec's, "with some changes": what follows
// is `crate::execsem`'s, but for the results and the list of public ones,
// which is the PowerPC's own. They leave `r3` alone where the
// autodoc has "guaranteed to preserve all GPR (except r0)".

/// `SSPPC_SUCCESS` and `UNISEM_SUCCESS` (`powerpc/semaphoresPPC.h`).
const SSPPC_SUCCESS: u32 = -1i32 as u32;
/// `UNISEM_NOTUNIQUE`.
const UNISEM_NOTUNIQUE: u32 = 0;
/// `ATTEMPT_SUCCESS`.
const ATTEMPT_SUCCESS: u32 = -1i32 as u32;
/// `ATTEMPT_FAILURE`.
const ATTEMPT_FAILURE: u32 = 0;

/// `InitSemaphorePPC` (LVO -354: `r4` = semaphore). `r3` = [`SSPPC_SUCCESS`]:
/// there is no memory to run out of, so `ssppc_reserved` stays as it is.
fn init_semaphore_ppc<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let sem = argument(ctx, 0);
    execsem::init_semaphore_impl(ctx.mem, sem);
    answer(ctx, SSPPC_SUCCESS);
    Ok(())
}

/// `AddSemaphorePPC` (LVO -366: `r4` = semaphore). `r3` = [`SSPPC_SUCCESS`].
fn add_semaphore_ppc<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let sem = argument(ctx, 0);
    init_semaphore_ppc(ctx)?;
    execlist::enqueue_impl(ctx.mem, ctx.ppc.semaphore_list, sem);
    Ok(())
}

/// The first on `list` with the name at `name`, or 0.
fn public_node<C: Cpu>(ctx: &HandlerContext<'_, C>, list: u32, name: u32) -> u32 {
    let name = read_c_string(ctx.mem, name);
    execlist::find_name_impl(ctx.mem, list, &name)
}

/// `AddUniqueSemaphorePPC` (LVO -858: `r4` = semaphore). `r3` =
/// [`UNISEM_NOTUNIQUE`] if there is one with that name already. It is not in
/// the autodoc: the results are in `powerpc/semaphoresPPC.h`.
fn add_unique_semaphore_ppc<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let sem = argument(ctx, 0);
    let name = ctx.mem.read_u32(sem.wrapping_add(LN_NAME));
    if public_node(ctx, ctx.ppc.semaphore_list, name) != 0 {
        answer(ctx, UNISEM_NOTUNIQUE);
        return Ok(());
    }
    add_semaphore_ppc(ctx)
}

/// `RemSemaphorePPC` (LVO -372: `r4` = semaphore).
fn rem_semaphore_ppc<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let sem = argument(ctx, 0);
    if sem != 0 {
        execlist::remove_impl(ctx.mem, sem);
    }
    Ok(())
}

/// `FindSemaphorePPC` (LVO -396: `r4` = name). `r3` = the semaphore, or 0.
fn find_semaphore_ppc<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let name = argument(ctx, 0);
    let found = public_node(ctx, ctx.ppc.semaphore_list, name);
    answer(ctx, found);
    Ok(())
}

/// `ObtainSemaphorePPC` and `ObtainSemaphoreSharedPPC` (`r4` = semaphore).
fn obtain<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
    name: &str,
    lvo: i32,
    shared: bool,
) -> Result<(), DispatchError> {
    let sem = argument(ctx, 0);
    execsem::obtain_or_block(ctx, sem, shared, None)
        .map(drop)
        .map_err(|error| renamed(error, name, lvo))
}

/// `AttemptSemaphorePPC` (LVO -384) and `AttemptSemaphoreSharedPPC` (LVO
/// -792): `r4` = semaphore. `r3` = whether the caller has it now.
fn attempt<C: Cpu>(ctx: &mut HandlerContext<'_, C>, shared: bool) -> Result<(), DispatchError> {
    let sem = argument(ctx, 0);
    let task = ctx.current_task;
    let task = ctx.ppc.caller(task);
    let owner = if shared { 0 } else { task };
    let status = match execsem::obtain_semaphore_impl(ctx.mem, sem, task, owner) {
        Ok(()) => ATTEMPT_SUCCESS,
        Err(_) => ATTEMPT_FAILURE,
    };
    answer(ctx, status);
    Ok(())
}

/// `TrySemaphorePPC` (LVO -750: `r4` = semaphore, `r5` = microseconds). `r3` =
/// whether the caller has got it in that time.
fn try_semaphore_ppc<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    let sem = argument(ctx, 0);
    let timeout = Duration::from_micros(argument(ctx, 1).into());
    let obtained = execsem::obtain_or_block(ctx, sem, false, Some(timeout))
        .map_err(|error| renamed(error, "TrySemaphorePPC", -750))?;
    match obtained {
        Obtained::Yes => answer(ctx, ATTEMPT_SUCCESS),
        Obtained::TimedOut => answer(ctx, ATTEMPT_FAILURE),
        Obtained::Blocked => {}
    }
    Ok(())
}

/// `ReleaseSemaphorePPC` (LVO -390: `r4` = semaphore). For one the caller
/// doesn't have, "a system message will appear and the task is put into
/// waiting state": here the program stops.
fn release_semaphore_ppc<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let sem = argument(ctx, 0);
    let task = ctx.ppc.caller(ctx.current_task);
    execsem::release_and_hand_over(ctx.mem, ctx.heap, ctx.tasks, sem, task).map_err(|owner| {
        let message = format!(
            "the caller doesn't have the semaphore {sem:#010x}: its ss_Owner is {owner:#010x}"
        );
        failed("ReleaseSemaphorePPC", -390, message)
    })
}

// --- Memory ---

/// A block that PowerPC code has allocated.
pub(super) struct Block {
    /// The `struct TaskPPC` of its owner: for one from a pool, the pool's.
    task: u32,
    kind: Kind,
}

enum Kind {
    /// From `AllocVecPPC`.
    Vec,
    /// The header of a pool, for blocks with these `MEMF_` attributes.
    Pool(u32),
    /// From `AllocPooledPPC`, in this pool and of this size, after a
    /// [`POOLED_HEADER`].
    Pooled(u32, u32),
}

impl PpcRuntime {
    /// `block` is about to be freed by other means.
    pub(crate) fn forget_block(&mut self, block: u32) {
        self.blocks.remove(&block);
    }
}

/// Alignment of a block: a cache line. Of `AllocVecPPC`'s, "The system may
/// round this value up to a minimal alignment", as PiStorm's does.
const BLOCK_ALIGN: u32 = 32;
/// Bytes before a block of a pool, the last long of which is its size.
///
/// That is the real library's own business, but vbcc's `realloc` reads it
/// there to know how much to copy, and with nothing there copies from what it
/// finds instead. PiStorm's library also has 32 bytes, and in that long 32 more
/// than the size.
const POOLED_HEADER: u32 = 32;
/// The `MEMF_` flags that are exec's. Those from bit 20 on are WarpOS's.
const EXEC_MEMF: u32 = (1 << 20) - 1;

fn allocate<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    size: u32,
    attributes: u32,
    align: u32,
    kind: Kind,
) -> u32 {
    let Some(block) = alloc_aligned_block(ctx, size, attributes & EXEC_MEMF, align) else {
        return 0;
    };
    let task = ctx.ppc.pair(ctx.current_task).task_ppc;
    ctx.ppc.blocks.insert(block, Block { task, kind });
    block
}

/// Frees the blocks that `which` chooses.
fn free_blocks<C: Cpu>(ctx: &mut HandlerContext<'_, C>, which: impl Fn(u32, &Block) -> bool) {
    let blocks: Vec<u32> = ctx
        .ppc
        .blocks
        .iter()
        .filter(|&(&at, block)| which(at, block))
        .map(|(&at, _)| at)
        .collect();
    for block in blocks {
        free_block(ctx, block);
    }
}

/// Frees `block`, if it is one.
fn free_block<C: Cpu>(ctx: &mut HandlerContext<'_, C>, block: u32) {
    match ctx.ppc.blocks.remove(&block).map(|block| block.kind) {
        Some(Kind::Pooled(..)) => free_aligned_block(ctx, block - POOLED_HEADER),
        Some(Kind::Vec | Kind::Pool(_)) => free_aligned_block(ctx, block),
        None => false,
    };
}

/// Frees all that `task` has allocated.
pub(super) fn free_all<C: Cpu>(ctx: &mut HandlerContext<'_, C>, task: u32) {
    free_blocks(ctx, |_, block| block.task == task);
}

/// `AllocVecPPC` (LVO -324: `r4` = size, `r5` = `MEMF_` attributes, `r6` =
/// alignment, or 0). `r3` = the block, or 0.
fn alloc_vec_ppc<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let (size, attributes, align) = (argument(ctx, 0), argument(ctx, 1), argument(ctx, 2));
    let block = match align.max(BLOCK_ALIGN).checked_next_power_of_two() {
        Some(align) => allocate(ctx, size, attributes, align, Kind::Vec),
        None => 0,
    };
    answer(ctx, block);
    Ok(())
}

/// `FreeVecPPC` (LVO -330: `r4` = a block from `AllocVecPPC`, or `NULL`).
/// `r3` = `MEMERR_SUCCESS`, the only result there is: what is no such block
/// stops the program.
fn free_vec_ppc<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    const MEMERR_SUCCESS: u32 = 0;
    let block = argument(ctx, 0);
    if block != 0 {
        match ctx.ppc.blocks.get(&block) {
            Some(Block {
                kind: Kind::Vec, ..
            }) => free_block(ctx, block),
            _ => {
                let message = format!(
                    "{block:#010x} is not a live AllocVecPPC block (never allocated, or already \
                     freed)"
                );
                return Err(failed("FreeVecPPC", -330, message));
            }
        }
    }
    answer(ctx, MEMERR_SUCCESS);
    Ok(())
}

/// `FreeAllMem` (LVO -654). "Frees all memory which was allocated by the
/// calling task", pools too, with all that is in them.
fn free_all_mem<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let task = ctx.ppc.pair(ctx.current_task).task_ppc;
    free_all(ctx, task);
    Ok(())
}

/// `CreatePoolPPC` (LVO -816: `r4` = `MEMF_` attributes, `r5` = puddle size,
/// `r6` = threshold). `r3` = the pool, or 0. The sizes only say how the real
/// one gets its memory: here each block comes from the heap by itself, as in
/// exec's pools.
fn create_pool_ppc<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let attributes = argument(ctx, 0);
    let pool = allocate(ctx, BLOCK_ALIGN, 0, BLOCK_ALIGN, Kind::Pool(attributes));
    answer(ctx, pool);
    Ok(())
}

/// `DeletePoolPPC` (LVO -822: `r4` = pool). Frees it and all that is in it.
/// What is no pool is ignored, as by this runtime's `DeletePool`: it may have
/// gone with `FreeAllMem`.
fn delete_pool_ppc<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let pool = argument(ctx, 0);
    free_blocks(ctx, |at, block| match block.kind {
        Kind::Vec => false,
        Kind::Pool(_) => at == pool,
        Kind::Pooled(owner, _) => owner == pool,
    });
    Ok(())
}

/// `AllocPooledPPC` (LVO -828: `r4` = pool, `r5` = size). `r3` = the block, or
/// 0. Nothing for a size of 0, as in exec's `AllocPooled`, which "work exactly
/// like" it (the WarpOS guide), and nothing from pool 0, as PiStorm's has it.
fn alloc_pooled_ppc<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let (pool, size) = (argument(ctx, 0), argument(ctx, 1));
    if pool == 0 || size == 0 {
        answer(ctx, 0);
        return Ok(());
    }
    let Some(&Block {
        task,
        kind: Kind::Pool(attributes),
    }) = ctx.ppc.blocks.get(&pool)
    else {
        let message = format!("{pool:#010x} is not a pool (never made, or already deleted)");
        return Err(failed("AllocPooledPPC", -828, message));
    };
    let kind = Kind::Pooled(pool, size);
    let start = match size.checked_add(POOLED_HEADER) {
        Some(all) => alloc_aligned_block(ctx, all, attributes & EXEC_MEMF, BLOCK_ALIGN),
        None => None,
    };
    let Some(start) = start else {
        answer(ctx, 0);
        return Ok(());
    };
    let block = start + POOLED_HEADER;
    ctx.mem.write_u32(block - 4, size);
    if let Some(shadow) = ctx.mem.shadow_mut() {
        shadow.mark_unaddressable(start, POOLED_HEADER - 4, PoisonReason::Redzone);
    }
    ctx.ppc.blocks.insert(block, Block { task, kind });
    answer(ctx, block);
    Ok(())
}

/// `FreePooledPPC` (LVO -834: `r4` = pool, `r5` = block, `r6` = its size, which
/// "*MUST* match the size given to AllocPooledPPC").
///
/// A size of 0 stands for the block's own, which the autodoc doesn't say:
/// vbcc's `free` passes 0, and PiStorm's library takes it so. `NULL` for either
/// address is ignored, as there.
fn free_pooled_ppc<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let (pool, block, size) = (argument(ctx, 0), argument(ctx, 1), argument(ctx, 2));
    if block == 0 || pool == 0 {
        return Ok(());
    }
    let fail = |message| Err(failed("FreePooledPPC", -834, message));
    let actual = match ctx.ppc.blocks.get(&block) {
        Some(&Block {
            kind: Kind::Pooled(owner, size),
            ..
        }) if owner == pool => size,
        _ => {
            return fail(format!(
                "{block:#010x} is not a live block of the pool {pool:#010x} (never allocated, or \
                 already freed)"
            ));
        }
    };
    if size != 0 && size != actual {
        return fail(format!(
            "{block:#010x} has {actual} bytes, not the {size} it is freed with"
        ));
    }
    free_block(ctx, block);
    Ok(())
}

/// `NewListPPC` (LVO -774: `r4` = list), "the mirror function of
/// amiga.lib/NewList".
fn new_list_ppc<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let list = argument(ctx, 0);
    init_list_header(ctx.mem, list);
    Ok(())
}

// --- Information ---

/// `PPCINFO_TAGS` (`powerpc/powerpc.i`), `TAG_USER + 0x102000`.
const PPCINFO_TAGS: u32 = 0x8010_2000;
/// `HINFO_TAGS`, `TAG_USER + 0x103000`.
const HINFO_TAGS: u32 = 0x8010_3000;

/// The bus clock that the time base goes with: see [`super::NANOS_PER_TICK`].
const BUS_CLOCK: u32 = (4_000_000_000 / super::NANOS_PER_TICK) as u32;

/// Sets `ti_Data` of each item in the list at `r4` for whose tag `value` has
/// one.
fn answer_tags<C: Cpu>(ctx: &mut HandlerContext<'_, C>, value: impl Fn(u32) -> Option<u32>) {
    let mut next = argument(ctx, 0);
    loop {
        let (item, after) = next_tag_item_impl(ctx.mem, next);
        if item == 0 {
            return;
        }
        if let Some(value) = value(ctx.mem.read_u32(item)) {
            ctx.mem.write_u32(item + 4, value);
        }
        next = after;
    }
}

/// `GetInfo` (LVO -594: `r4` = tag list, whose items get the answers).
fn get_info<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    /// `CACHEF_ON_UNLOCKED`.
    const ON_UNLOCKED: u32 = 1 << 0;
    let personality = ctx.ppc.personality;
    let cpu_clock = ctx.timers.clock().powerpc_hz().unwrap_or(0.0) as u32;
    answer_tags(ctx, |tag| {
        Some(match tag.wrapping_sub(PPCINFO_TAGS) {
            // PPCINFO_CPU, PPCINFO_PVR
            0 => personality.cpu,
            1 => personality.pvr,
            // PPCINFO_ICACHE, PPCINFO_DCACHE: `SetCache` changes nothing.
            2 | 3 => ON_UNLOCKED,
            // PPCINFO_PAGETABLE, PPCINFO_TABLESIZE: none, as PiStorm's says it.
            4 => u32::MAX,
            5 => 0,
            // PPCINFO_BUSCLOCK
            6 => BUS_CLOCK,
            // PPCINFO_CPUCLOCK: "0 is returned" when it "cannot be evaluated",
            // which is without `--clock-mhz`.
            7 => cpu_clock,
            // PPCINFO_CPULOAD, PPCINFO_SYSTEMLOAD, in hundredths of a percent:
            // the caller runs.
            8 | 9 => 10_000,
            _ => return None,
        })
    });
    Ok(())
}

/// `GetHALInfo` (LVO -726: `r4` = tag list). The
/// number of alignment exceptions emulated: none, the interpreter has no need
/// to.
fn get_hal_info<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    // HINFO_ALEXC_HIGH, HINFO_ALEXC_LOW
    answer_tags(ctx, |tag| {
        matches!(tag.wrapping_sub(HINFO_TAGS), 0 | 1).then_some(0)
    });
    Ok(())
}

// --- Text ---

/// `SPrintF` (LVO -312: `r4` = format, `r5` = its values): `SPrintF68K` for
/// PowerPC code, so to stderr.
fn sprintf<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let (format, values) = (argument(ctx, 0), argument(ctx, 1));
    let _ = std::io::stderr().write_all(&serial_text(ctx.mem, format, values));
    Ok(())
}

/// A `RawDoFmtPPC` that is calling its procedure.
pub(super) struct PutCh {
    text: Vec<u8>,
    /// How many of its characters are done.
    done: usize,
    procedure: u32,
    /// Its result: where the values end.
    end: u32,
    /// The caller's `r1`, and where it goes on.
    sp: u32,
    return_to: u32,
    /// `r1` for the procedure.
    frame: u32,
    /// As in the other kinds of [`Frame`].
    pub(super) number: u64,
}

/// `RawDoFmtPPC` (LVO -840: `r4` = format, `r5` = its values, `r6` =
/// procedure, `r7` = its data). `r3` = where the values end. Formats as exec's
/// `RawDoFmt`, and calls the PowerPC procedure for each character, the final
/// NUL too: `r3` = data, `r4` = character, and the data for the next in `r3`.
///
/// "if PutChProc is set to 0, then all characters are printed to the buffer
/// pointed to by the 'PutChData' parameter", "if PutChProc is set to 1, then
/// this function does nothing".
fn raw_do_fmt_ppc<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let [format, values, procedure, data] = std::array::from_fn(|n| argument(ctx, n));
    if procedure == 1 {
        return Ok(());
    }
    if procedure == 0 && data == 0 {
        // As exec's `RawDoFmt` here: the text would go over the vectors.
        let message = "PutChProc and PutChData are both 0: nowhere to put the text";
        return Err(failed("RawDoFmtPPC", -840, message.to_string()));
    }
    let format = read_c_string(ctx.mem, format);
    let (mut text, end) = render_format(ctx.mem, &format, values);
    text.push(0);
    if procedure == 0 {
        for (at, byte) in (0..).map(|i| data.wrapping_add(i)).zip(text) {
            ctx.mem.write_u8(at, byte);
        }
        answer(ctx, end);
        return Ok(());
    }
    let task = ctx.current_task;
    let number = ctx.continuations.last_number() + 1;
    let pair = ctx.ppc.pair(task);
    let sp = pair.cpu.state.gpr[1];
    let frame = sp.wrapping_sub(CALL_FRAME) & !(FRAME_ALIGN - 1);
    // The program may have a stack of its own, of unknown size.
    let bottom = pair.stack_at(sp).map_or(0, |stack| stack.block.start);
    if frame < bottom || frame > sp || !ctx.mem.is_mapped(frame, CALL_FRAME) {
        let message = format!("no room on the stack ({sp:#010x}) to call PutChProc");
        return Err(failed("RawDoFmtPPC", -840, message));
    }
    pair.make_frame(ctx.mem, frame);
    ctx.mem.write_u32(frame, sp);
    pair.frames.push(Frame::PutCh(PutCh {
        text,
        done: 0,
        procedure,
        end,
        sp,
        return_to: pair.cpu.state.pc,
        frame,
        number,
    }));
    pair.cpu.state.gpr[3] = data;
    next_character(ctx);
    Ok(())
}

/// Calls the newest [`PutCh`]'s procedure for the next character, with the
/// data in `r3`, or ends the `RawDoFmtPPC`.
fn next_character<C: Cpu>(ctx: &mut HandlerContext<'_, C>) {
    let task = ctx.current_task;
    let end_put_ch = ctx.ppc.return_stub(RETURN_FROM_PUT_CH);
    let pair = ctx.ppc.pair(task);
    let Some(Frame::PutCh(call)) = pair.frames.last_mut() else {
        unreachable!("its callers have seen one");
    };
    let state = &mut pair.cpu.state;
    if let Some(&character) = call.text.get(call.done) {
        call.done += 1;
        state.gpr[4] = character.into();
        state.gpr[1] = call.frame;
        state.pc = call.procedure;
        state.lr = end_put_ch;
        pair.calls.starts();
    } else {
        state.gpr[3] = call.end;
        state.gpr[1] = call.sp;
        state.pc = call.return_to;
        state.lr = call.return_to;
        pair.frames.pop();
    }
}

/// The procedure of a `RawDoFmtPPC` has returned.
pub(super) fn end_put_ch<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let task = ctx.current_task;
    let pair = ctx.ppc.pair(task);
    let sp = pair.cpu.state.gpr[1];
    // One started inside it may have been left without returning.
    while let Some(Frame::PutCh(call)) = pair.frames.last() {
        if call.frame == sp {
            next_character(ctx);
            return Ok(());
        }
        pair.frames.pop();
    }
    let message = format!("PutChProc returned with r1 changed, to {sp:#010x}");
    Err(failed("RawDoFmtPPC", -840, message))
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::tests::*;
    use super::*;
    use crate::backend::M68kCpu;
    use crate::dispatch::{EXEC_BASE_THISTASK_OFFSET, EXEC_LIBRARY_BASE, Runtime};
    use crate::execlist::{LN_PRED, LN_SUCC};
    use crate::guestmem::write_c_string;
    use crate::lvos::powerpc::POWERPC_LVOS;
    use crate::memory::FlatMemory;

    const MEMF_CLEAR: u32 = 1 << 16;
    /// Where [`calls`] leaves the results.
    pub(in crate::ppcrun) const RESULTS: u32 = DATA;
    /// Free for a test's data.
    pub(in crate::ppcrun) const SCRATCH: u32 = DATA + 0x100;

    /// An argument: a value, or the result of the call with this index.
    #[derive(Clone, Copy)]
    pub(in crate::ppcrun) enum Arg {
        Is(u32),
        Of(u32),
        /// As `Of`, and this many bytes on.
        Past(u32, u32),
    }
    use Arg::{Is, Of, Past};
    /// A function's name and arguments.
    pub(in crate::ppcrun) type Call<'a> = (&'a str, &'a [Arg]);

    fn lvo(name: &str) -> i32 {
        let entry = POWERPC_LVOS.iter().find(|entry| entry.name == name);
        entry.unwrap_or_else(|| panic!("no {name}")).lvo
    }

    /// In place of a function: spins until the long at the argument is not 0.
    pub(in crate::ppcrun) const UNTIL: &str = "(until)";

    /// PowerPC code for these calls, that leaves each `r3` in [`RESULTS`].
    pub(in crate::ppcrun) fn calls(list: &[Call<'_>]) -> Vec<u32> {
        let mut code = Vec::new();
        for (index, (name, args)) in list.iter().enumerate() {
            for (register, arg) in (4..).zip(*args) {
                match *arg {
                    Is(value) => code.extend(load(register, value)),
                    Of(result) => {
                        code.extend(load(register, RESULTS + 4 * result));
                        code.push(lwz(register, 0, register));
                    }
                    Past(result, offset) => {
                        code.extend(load(register, RESULTS + 4 * result));
                        code.push(lwz(register, 0, register));
                        code.push(d_form(14, register, register, offset as i32));
                    }
                }
            }
            if *name == UNTIL {
                // lwz r3,0(r4); cmplwi r3,0; beq to the first
                code.extend([lwz(3, 0, 4), 0x2803_0000, 0x4182_FFF8]);
            } else {
                code.extend(call_ppc(lvo(name)));
            }
            code.extend(load(4, RESULTS + 4 * index as u32));
            code.push(stw(3, 0, 4));
        }
        code
    }

    /// A program whose PowerPC function is `body`.
    pub(in crate::ppcrun) fn program(
        body: &[u32],
        setup: impl FnOnce(&mut FlatMemory),
    ) -> Runtime<M68kCpu> {
        let words = [run_ppc(ARGS), vec![RTS]].concat();
        runtime(&words, |mem| {
            let code = [&PROLOGUE()[..], body, &EPILOGUE()].concat();
            assert!(code.len() < 256);
            longs(mem, CODE_PPC, &code);
            longs(mem, ARGS, &[CODE_PPC]);
            setup(mem);
        })
    }

    pub(in crate::ppcrun) fn results<const N: usize>(rt: &Runtime<M68kCpu>) -> [u32; N] {
        std::array::from_fn(|i| rt.memory().read_u32(RESULTS + 4 * i as u32))
    }

    /// As many as `function` names: none is misspelt, which would leave the
    /// real one missing.
    #[test]
    fn no_function_in_the_table_is_misspelt() {
        let there = POWERPC_LVOS
            .iter()
            .filter(|entry| function::<M68kCpu>(entry.name).is_some());
        assert_eq!(there.count(), 83);
    }

    #[test]
    fn memory_is_aligned_cleared_and_freed_with_the_rest() {
        let body = calls(&[
            ("AllocVecPPC", &[Is(100), Is(MEMF_CLEAR), Is(0)]),
            ("AllocVecPPC", &[Is(10), Is(1 << 23), Is(3000)]), // MEMF_CACHEOFF
            ("AllocVecPPC", &[Is(10), Is(0), Is(0x9000_0000)]),
            ("AllocVecPPC", &[Is(u32::MAX - 8), Is(0), Is(0)]),
            ("FreeVecPPC", &[Of(1)]),
            ("FreeVecPPC", &[Is(0)]),
        ]);
        let mut rt = program(&body, |_| {});
        rt.enable_dirty_heap();
        run(&mut rt);
        let [cleared, aligned, too_aligned, too_large, freed, null] = results(&rt);
        assert!(cleared != 0 && cleared % 32 == 0);
        assert!((0..100).all(|i| rt.memory().read_u8(cleared + i) == 0));
        assert!(aligned != 0 && aligned % 4096 == 0);
        assert_eq!([too_aligned, too_large, freed, null], [0; 4]);
        let left: Vec<u32> = rt.powerpc().blocks.keys().copied().collect();
        assert_eq!(left, [cleared]);
    }

    #[test]
    fn free_all_mem_frees_pools_too() {
        let mut empty = program(&[], |_| {});
        run(&mut empty);
        let mut rt = program(
            &calls(&[
                ("CreatePoolPPC", &[Is(0), Is(4096), Is(4096)]),
                ("AllocPooledPPC", &[Of(0), Is(50)]),
                ("AllocVecPPC", &[Is(50), Is(0), Is(0)]),
                ("FreeAllMem", &[]),
                ("DeletePoolPPC", &[Of(0)]),
            ]),
            |_| {},
        );
        run(&mut rt);
        assert!(results::<3>(&rt).iter().all(|&block| block != 0));
        assert!(rt.powerpc().blocks.is_empty());
        assert_eq!(
            rt.heap_mut().live_alloc_count(),
            empty.heap_mut().live_alloc_count()
        );
    }

    #[test]
    fn a_pool_goes_with_its_blocks_whose_size_is_before_them() {
        let body = calls(&[
            ("CreatePoolPPC", &[Is(MEMF_CLEAR), Is(4096), Is(4096)]),
            ("AllocPooledPPC", &[Of(0), Is(100)]),
            ("AllocPooledPPC", &[Of(0), Is(5)]),
            ("AllocPooledPPC", &[Of(0), Is(0)]),
            ("AllocPooledPPC", &[Is(0), Is(5)]),
            ("AllocPooledPPC", &[Of(0), Is(u32::MAX - 8)]),
            // vbcc's `free` gives no size.
            ("FreePooledPPC", &[Of(0), Of(1), Is(0)]),
            ("FreePooledPPC", &[Of(0), Is(0), Is(4)]),
        ]);
        let mut rt = program(&body, |_| {});
        rt.enable_dirty_heap();
        run(&mut rt);
        let [pool, first, second, empty, no_pool, too_large] = results(&rt);
        assert_ne!(first, 0);
        assert_eq!([empty, no_pool, too_large], [0; 3]);
        // vbcc's `realloc` reads the size there.
        assert_eq!(rt.memory().read_u32(second - 4), 5);
        assert!((0..5).all(|i| rt.memory().read_u8(second + i) == 0));
        let left: Vec<u32> = rt.powerpc().blocks.keys().copied().collect();
        assert_eq!(left.len(), 2);
        assert!(left.contains(&pool) && left.contains(&second));

        let body = [
            body,
            calls(&[
                ("CreatePoolPPC", &[Is(0), Is(4096), Is(4096)]),
                ("AllocPooledPPC", &[Of(0), Is(9)]),
                ("AllocVecPPC", &[Is(9), Is(0), Is(0)]),
                ("FreePooledPPC", &[Of(0), Of(1), Is(9)]),
                ("AllocPooledPPC", &[Of(0), Is(9)]),
                ("DeletePoolPPC", &[Of(0)]),
            ]),
        ]
        .concat();
        let mut rt = program(&body, |_| {});
        run(&mut rt);
        let [second_pool, _, vec] = results(&rt);
        let blocks = &rt.powerpc().blocks;
        assert!(!blocks.contains_key(&second_pool));
        assert!(blocks.contains_key(&vec));
        assert_eq!(blocks.len(), 3, "the first pool, its block and that one");
    }

    #[test]
    fn freeing_what_is_no_such_block_stops_the_program() {
        const POOL: Call<'_> = ("CreatePoolPPC", &[Is(0), Is(4096), Is(4096)]);
        const BLOCK: Call<'_> = ("AllocPooledPPC", &[Of(0), Is(9)]);
        let cases: [(&[Call<'_>], &str); 5] = [
            (
                &[
                    ("AllocVecPPC", &[Is(9), Is(0), Is(0)]),
                    ("FreeVecPPC", &[Of(0)]),
                    ("FreeVecPPC", &[Of(0)]),
                ],
                "is not a live AllocVecPPC block",
            ),
            (&[POOL, BLOCK, ("FreeVecPPC", &[Of(1)])], "FreeVecPPC"),
            (
                &[POOL, BLOCK, ("FreePooledPPC", &[Of(0), Of(1), Is(10)])],
                "has 9 bytes, not the 10",
            ),
            (
                &[POOL, BLOCK, POOL, ("FreePooledPPC", &[Of(2), Of(1), Is(9)])],
                "is not a live block of the pool",
            ),
            (&[POOL, ("DeletePoolPPC", &[Of(0)]), BLOCK], "is not a pool"),
        ];
        for (list, expected) in cases {
            let error = error(&mut program(&calls(list), |_| {}));
            assert!(error.contains(expected), "{expected}: {error}");
            assert!(
                error.contains("failed: called from PowerPC code at 0x"),
                "{error}"
            );
        }
    }

    /// Lists and tags, by the 68k's handlers, whose registers they borrow.
    #[test]
    fn mirrors_of_68k_functions_leave_the_68k_alone() {
        const LIST: u32 = SCRATCH;
        const NODES: [u32; 4] = [SCRATCH + 32, SCRATCH + 64, SCRATCH + 96, SCRATCH + 128];
        const NAME: u32 = SCRATCH + 160;
        const TAGS: u32 = SCRATCH + 176;
        const POSITION: u32 = SCRATCH + 256;
        const COPY: u32 = SCRATCH + 260;
        let [a, b, c, d] = NODES;
        let body = calls(&[
            ("NewListPPC", &[Is(LIST)]),
            ("AddHeadPPC", &[Is(LIST), Is(a)]),
            ("AddTailPPC", &[Is(LIST), Is(b)]),
            ("InsertPPC", &[Is(LIST), Is(c), Is(a)]),
            ("EnqueuePPC", &[Is(LIST), Is(d)]),
            ("FindNamePPC", &[Is(LIST), Is(NAME)]),
            ("RemovePPC", &[Is(c)]),
            ("RemHeadPPC", &[Is(LIST)]),
            ("RemTailPPC", &[Is(LIST)]),
            ("FindTagItemPPC", &[Is(0x8000_0002), Is(TAGS)]),
            ("GetTagDataPPC", &[Is(0x8000_0002), Is(5), Is(TAGS)]),
            ("GetTagDataPPC", &[Is(0x8000_0009), Is(5), Is(TAGS)]),
            ("NextTagItemPPC", &[Is(POSITION)]),
            ("CopyMemPPC", &[Is(NAME), Is(COPY), Is(6)]),
        ]);
        let words = [
            &set_saved()[..],
            &run_ppc(ARGS),
            &store_saved(SCRATCH + 0x200),
            &[RTS],
        ]
        .concat();
        let mut rt = runtime(&words, |mem| {
            let code = [&PROLOGUE()[..], &body, &EPILOGUE()].concat();
            assert!(code.len() < 256);
            longs(mem, CODE_PPC, &code);
            longs(mem, ARGS, &[CODE_PPC]);
            write_c_string(mem, NAME, b"third");
            mem.write_u32(c + LN_NAME, NAME);
            mem.write_u8(d + 9, 1); // ln_Pri: before the others
            longs(mem, TAGS, &[1, 0, 0x8000_0002, 77, 0]); // TAG_IGNORE first
            mem.write_u32(POSITION, TAGS);
        });
        run(&mut rt);
        let r: [u32; 14] = results(&rt);
        assert_eq!(r[5], c, "by name");
        assert_eq!((r[7], r[8]), (d, b), "head and tail");
        assert_eq!(r[9..13], [TAGS + 8, 77, 5, TAGS + 8]);
        let mem = rt.memory();
        assert_eq!(mem.read_u32(LIST), a, "the one left");
        assert_eq!(mem.read_u32(a + LN_SUCC), LIST + 4);
        assert_eq!(mem.read_u32(a + LN_PRED), LIST);
        assert_eq!(mem.read_u32(POSITION), TAGS + 16);
        assert_eq!(read_c_string(mem, COPY), b"third");
        assert_eq!(saved(&rt, SCRATCH + 0x200), SAVED);
    }

    /// PiStorm's library had this wrong at first too.
    #[test]
    fn insert_ppc_after_the_tail_marker_makes_the_last_node() {
        const LIST: u32 = SCRATCH;
        const NODES: [u32; 2] = [SCRATCH + 32, SCRATCH + 64];
        let [a, b] = NODES;
        let body = calls(&[
            ("NewListPPC", &[Is(LIST)]),
            ("AddHeadPPC", &[Is(LIST), Is(a)]),
            ("InsertPPC", &[Is(LIST), Is(b), Is(LIST + 4)]),
        ]);
        let mut rt = program(&body, |_| {});
        let exec_base = rt.memory().read_u32(4);
        run(&mut rt);
        let long = |at| rt.memory().read_u32(at);
        assert_eq!([long(LIST), long(LIST + 4), long(LIST + 8)], [a, 0, b]);
        assert_eq!([long(a), long(a + 4)], [b, LIST]);
        assert_eq!([long(b), long(b + 4)], [LIST + 4, a]);
        assert_eq!(long(4), exec_base);
    }

    #[test]
    fn times_are_added_subtracted_and_compared() {
        const A: u32 = SCRATCH;
        const B: u32 = SCRATCH + 8;
        const NOW: u32 = SCRATCH + 16;
        let body = calls(&[
            ("CmpTimePPC", &[Is(A), Is(B)]),
            ("CmpTimePPC", &[Is(B), Is(A)]),
            ("CmpTimePPC", &[Is(A), Is(A)]),
            ("AddTimePPC", &[Is(A), Is(B)]),
            ("SubTimePPC", &[Is(B), Is(A)]),
            ("GetSysTimePPC", &[Is(NOW)]),
        ]);
        let mut rt = program(&body, |mem| {
            longs(mem, A, &[1, 600_000, 9, 500_000]);
        });
        run(&mut rt);
        let less = u32::MAX; // "-1 - if Dest is greater than Source"
        assert_eq!(results(&rt), [1, less, 0]);
        let long = |at| rt.memory().read_u32(at);
        assert_eq!([long(A), long(A + 4)], [11, 100_000]);
        assert_eq!([long(B), long(B + 4)], [u32::MAX - 1, 400_000]);
        assert_ne!(long(NOW), 0);
        assert!(long(NOW + 4) < 1_000_000);
    }

    /// Only the key of the `Super` that changed the mode changes it back.
    #[test]
    fn super_and_user_switch_the_mode() {
        let mut body = calls(&[
            ("Super", &[]),
            ("Super", &[]),
            ("User", &[Is(u32::MAX)]),
            ("Super", &[]),
            ("User", &[Is(0)]),
            ("Super", &[]),
            ("IsExceptionMode", &[]),
        ]);
        body.push(0x7C60_00A6); // mfmsr r3

        let mut rt = program(&body, |_| {});
        run(&mut rt);
        let [first, second, _, third, _, fourth, exception] = results(&rt);
        assert_eq!([first, second, third], [0, u32::MAX, u32::MAX]);
        assert_eq!([fourth, exception], [0, 0]);
        assert_eq!(rt.failed_powerpc_registers(|_| None), None);

        let mut rt = program(&[0x7C60_00A6], |_| {});
        let error = error(&mut rt);
        assert!(error.contains("for supervisor mode, Mfmsr"), "{error}");
        let place = |_| Some("here".to_string());
        let registers = rt.failed_powerpc_registers(place).unwrap();
        let first = registers.lines().next().unwrap();
        let pc = first.strip_prefix("  pc    ").unwrap();
        let pc = u32::from_str_radix(pc.strip_suffix(" (here)").unwrap(), 16);
        assert_eq!(rt.memory().read_u32(pc.unwrap()), 0x7C60_00A6);
        assert_eq!(registers.lines().count(), 7, "{registers}");
    }

    #[test]
    fn the_task_list_has_the_callers_task() {
        let body = calls(&[
            ("LockTaskList", &[]),
            ("FindTaskPPC", &[Is(0)]),
            ("UnLockTaskList", &[]),
        ]);
        let mut rt = program(&body, |_| {});
        run(&mut rt);
        let [node, task] = results(&rt);
        let mem = rt.memory();
        assert_eq!(mem.read_u32(node + super::super::TPTR_TASK), task);
        assert_eq!(
            read_c_string(mem, mem.read_u32(node + LN_NAME)),
            b"prog_PPC"
        );
        assert_eq!(mem.read_u32(task + super::super::task_ppc::TASKPTR), node);
        let last = mem.read_u32(node + LN_SUCC);
        assert_eq!(mem.read_u32(last + LN_SUCC), 0);
    }

    /// A signal that comes for the 68k side while PowerPC code runs.
    #[test]
    fn set_signal_sees_what_came_for_the_68k_side() {
        const CTRL_C: u32 = 1 << 12;
        let mut body = load(5, EXEC_LIBRARY_BASE + EXEC_BASE_THISTASK_OFFSET).to_vec();
        body.extend([
            lwz(5, 0, 5),
            addi(6, 0, CTRL_C as i32),
            stw(6, TC_SIGRECVD as i32, 5),
        ]);
        body.extend(calls(&[
            ("SetSignalPPC", &[Is(0), Is(0)]),
            ("SetSignalPPC", &[Is(0xFFF0_0000), Is(CTRL_C | 1 << 20)]),
            ("SetSignalPPC", &[Is(0), Is(u32::MAX)]),
        ]));
        let mut rt = program(&body, |_| {});
        run(&mut rt);
        assert_eq!(results(&rt), [CTRL_C, CTRL_C, 1 << 20]);
    }

    /// The function goes on, and returns, on a stack twice the size; the next
    /// one starts there.
    #[test]
    fn change_stack_moves_the_frames_in_use() {
        let old = 0x8_0000;
        let body = [
            &[mr(29, 1), lwz(28, 0, 1)][..],
            &calls(&[
                ("ChangeStack", &[Is(1000)]),
                ("ChangeStack", &[Is(2 * old)]),
                ("ChangeStack", &[Is(2 * old)]),
                ("ChangeStack", &[Is(0x7000_0000)]),
            ]),
            // The frame, the one before it, and where they were.
            &[mr(5, 1), lwz(6, 0, 1), mr(22, 29), mr(23, 28)],
        ]
        .concat();
        let words = [run_ppc(ARGS), run_ppc(ARGS), vec![RTS]].concat();
        let mut rt = runtime(&words, |mem| {
            let code = [&PROLOGUE()[..], &body, &EPILOGUE()].concat();
            longs(mem, CODE_PPC, &code);
            longs(mem, ARGS, &[CODE_PPC]);
        });
        run(&mut rt);
        assert_eq!(results(&rt), [u32::MAX, u32::MAX, u32::MAX, 0]);
        let pair = rt.powerpc().tasks.values().next().unwrap();
        assert_eq!(pair.stacks.len(), 2, "the second time it is large enough");
        let new = &pair.stacks[1];
        assert_eq!(new.size, 2 * old);
        let mem = rt.memory();
        assert_eq!(
            mem.read_u32(pair.task_ppc + super::super::task_ppc::STACKSIZE),
            2 * old
        );
        // Of the second run, on the new stack from the start: r5, r6, r22, r23.
        let [sp, caller, sp_before, caller_before] =
            [8, 9, 2, 3].map(|index| reg(&rt, ARGS, index));
        assert!(new.block.contains(&sp));
        assert_eq!((sp, caller), (sp_before, caller_before));
        assert_eq!(caller, sp + 64);
    }

    #[test]
    fn change_stack_relinks_the_frames_and_refuses_a_stack_of_the_programs_own() {
        let mut body = vec![mr(29, 1), lwz(28, 0, 1), lwz(27, 0, 28)];
        body.extend(calls(&[("ChangeStack", &[Is(0x10_0000)])]));
        body.extend([mr(22, 1), lwz(23, 0, 1), lwz(24, 0, 23)]);
        body.extend([mr(30, 1)]);
        body.extend(load(1, DATA + 0x800));
        body.extend(call_ppc(lvo("ChangeStack")));
        body.extend([mr(25, 3), mr(1, 30)]);
        // How far each has moved.
        for (new, old) in [(22, 29), (23, 28), (24, 27)] {
            body.push(31 << 26 | new << 21 | old << 16 | new << 11 | 40 << 1); // subf
        }
        let mut rt = program(&body, |_| {});
        run(&mut rt);
        let [first, second, third, refused] = [2, 3, 4, 5].map(|index| reg(&rt, ARGS, index));
        let pair = rt.powerpc().tasks.values().next().unwrap();
        let moved = pair.stacks[1]
            .block
            .end
            .wrapping_sub(pair.stacks[0].block.end);
        assert_eq!([first, second, third], [moved; 3]);
        assert_eq!(refused, CHSTACK_NOMEM);
    }

    #[test]
    fn information_is_filled_into_the_tag_list() {
        const INFO: u32 = SCRATCH;
        const HAL: u32 = SCRATCH + 0x80;
        let body = calls(&[("GetInfo", &[Is(INFO)]), ("GetHALInfo", &[Is(HAL)])]);
        let mut rt = program(&body, |mem| {
            let mut tags: Vec<u32> = (0..10).flat_map(|n| [0x8010_2000 + n, 42]).collect();
            tags.extend([0x8012_3456, 42, 0]);
            longs(mem, INFO, &tags);
            longs(
                mem,
                HAL,
                &[0x8010_3000, 42, 0x8010_3001, 42, 0x8010_3002, 42, 0],
            );
        });
        run(&mut rt);
        let data = |at: u32, n: u32| rt.memory().read_u32(at + 8 * n + 4);
        let info: Vec<u32> = (0..11).map(|n| data(INFO, n)).collect();
        let personality = crate::powerpc::Personality::EMU68;
        assert_eq!(info[..2], [personality.cpu, personality.pvr]);
        assert_eq!(info[2..6], [1, 1, u32::MAX, 0]);
        assert_eq!(info[6..], [100_000_000, 0, 10_000, 10_000, 42]);
        assert_eq!([0, 1, 2].map(|n| data(HAL, n)), [0, 0, 42]);
    }

    /// `stb rs,offset(ra)`.
    fn stb(rs: u32, offset: i32, ra: u32) -> u32 {
        38 << 26 | rs << 21 | ra << 16 | (offset as u32 & 0xFFFF)
    }

    #[test]
    fn raw_do_fmt_calls_a_ppc_procedure_or_fills_a_buffer() {
        const FORMAT: u32 = SCRATCH;
        const VALUES: u32 = SCRATCH + 32;
        const FIRST: u32 = SCRATCH + 64;
        const SECOND: u32 = SCRATCH + 96;
        let args = |procedure, data| [Is(FORMAT), Is(VALUES), Is(procedure), Is(data)];
        let body = [
            &[mr(29, 1)][..],
            &calls(&[
                ("RawDoFmtPPC", &args(SECOND_PPC, FIRST)),
                ("RawDoFmtPPC", &args(0, SECOND)),
                ("RawDoFmtPPC", &args(1, SECOND)),
            ]),
            &[mr(22, 29), mr(23, 1)],
        ]
        .concat();
        let mut rt = program(&body, |mem| {
            write_c_string(mem, FORMAT, b"%s: %ld");
            write_c_string(mem, VALUES + 8, b"abc");
            longs(mem, VALUES, &[VALUES + 8, 42]);
            for at in [FIRST, SECOND] {
                longs(mem, at, &[0x5555_5555; 4]);
            }
            // With a frame of its own, and the volatile registers changed.
            let code = [
                &PROLOGUE()[..],
                &[stb(4, 0, 3), addi(3, 3, 1)],
                &[addi(5, 0, 1), addi(6, 0, 1), addi(7, 0, 1)],
                &EPILOGUE(),
            ]
            .concat();
            longs(mem, SECOND_PPC, &code);
        });
        run(&mut rt);
        for at in [FIRST, SECOND] {
            let text: Vec<u8> = (0..9).map(|i| rt.memory().read_u8(at + i)).collect();
            assert_eq!(text, b"abc: 42\0U");
        }
        assert_eq!(results(&rt), [VALUES + 8, VALUES + 8]);
        assert_eq!(reg(&rt, ARGS, 2), reg(&rt, ARGS, 3), "r1");
    }

    /// A procedure that goes back past the `RawDoFmtPPC`, as with `longjmp`,
    /// once in the procedure of another.
    #[test]
    fn a_procedure_may_leave_raw_do_fmt_without_returning() {
        const FORMAT: u32 = SCRATCH;
        const OUT: u32 = SCRATCH + 32;
        const LEAVE: u32 = SECOND_PPC + 0x100;
        let args = |procedure| [Is(FORMAT), Is(0), Is(procedure), Is(OUT)];
        let body = calls(&[("RawDoFmtPPC", &args(SECOND_PPC))]);
        let mut rt = program(&body, |mem| {
            write_c_string(mem, FORMAT, b"xy");
            // Keeps r3 and r4 in r28 and r27 over a RawDoFmtPPC that ends in
            // a jump to the lines after it.
            let before = [
                &PROLOGUE()[..],
                &[mr(28, 3), mr(27, 4), mr(26, 1)],
                &load(4, FORMAT),
                &load(5, 0),
                &load(6, LEAVE),
                &call_ppc(lvo("RawDoFmtPPC")),
            ]
            .concat();
            let after = SECOND_PPC + 4 * before.len() as u32;
            let code = [&before[..], &[stb(27, 0, 28), addi(3, 28, 1)], &EPILOGUE()].concat();
            longs(mem, SECOND_PPC, &code);
            // r1 = r26; mtctr after; bctr
            let code = [
                &[mr(1, 26)][..],
                &load(5, after),
                &[0x7CA9_03A6, 0x4E80_0420],
            ]
            .concat();
            longs(mem, LEAVE, &code);
        });
        run(&mut rt);
        assert_eq!(read_c_string(rt.memory(), OUT), b"xy");
        let pair = rt.powerpc().tasks.values().next().unwrap();
        assert!(pair.frames.is_empty());

        // And out of the RawDoFmtPPC of the function itself.
        let body = [&[mr(26, 1)][..], &calls(&[("RawDoFmtPPC", &args(LEAVE))])].concat();
        let after = CODE_PPC + 4 * (PROLOGUE().len() + body.len()) as u32;
        let mut rt = program(&body, |mem| {
            write_c_string(mem, FORMAT, b"xy");
            let code = [
                &[mr(1, 26)][..],
                &load(5, after),
                &[0x7CA9_03A6, 0x4E80_0420],
            ]
            .concat();
            longs(mem, LEAVE, &code);
        });
        run(&mut rt);
        let pair = rt.powerpc().tasks.values().next().unwrap();
        assert!(pair.frames.is_empty());
    }

    /// `ChangeStack` in the procedure of a `RawDoFmtPPC`: that and its caller
    /// go on on the new stack.
    #[test]
    fn change_stack_in_a_procedure_of_raw_do_fmt() {
        const FORMAT: u32 = SCRATCH;
        const OUT: u32 = SCRATCH + 32;
        let list = [(
            "RawDoFmtPPC",
            &[Is(FORMAT), Is(0), Is(SECOND_PPC), Is(OUT)][..],
        )];
        let body = [&calls(&list)[..], &[mr(22, 1)]].concat();
        let mut rt = program(&body, |mem| {
            write_c_string(mem, FORMAT, b"xy");
            let code = [
                &PROLOGUE()[..],
                &[stb(4, 0, 3), addi(28, 3, 1)],
                &load(4, 0x10_0000),
                &call_ppc(lvo("ChangeStack")),
                &[mr(3, 28)],
                &EPILOGUE(),
            ]
            .concat();
            longs(mem, SECOND_PPC, &code);
        });
        run(&mut rt);
        assert_eq!(read_c_string(rt.memory(), OUT), b"xy");
        let pair = rt.powerpc().tasks.values().next().unwrap();
        assert_eq!(pair.stacks.len(), 2);
        assert!(pair.stacks[1].block.contains(&reg(&rt, ARGS, 2)));
    }

    /// The stack a nested call has made for itself is freed when it returns.
    #[test]
    fn a_nested_run_ppc_takes_its_stacks_along() {
        let body = [
            &load(4, SECOND_ARGS)[..],
            &call_ppc(-300),
            &load(4, SECOND_ARGS),
            &call_ppc(-300),
            &calls(&[("FindTaskPPC", &[Is(0)])]),
        ]
        .concat();
        let mut rt = program(&body, |mem| {
            words_68k(mem, SECOND_68K, &[run_ppc(THIRD_ARGS), vec![RTS]].concat());
            longs(mem, SECOND_ARGS, &[SECOND_68K]);
            let code = [
                &PROLOGUE()[..],
                &load(4, 0x10_0000),
                &call_ppc(lvo("ChangeStack")),
                &[mr(22, 3)],
                &EPILOGUE(),
            ]
            .concat();
            longs(mem, SECOND_PPC, &code);
            longs(mem, THIRD_ARGS, &[SECOND_PPC]);
        });
        run(&mut rt);
        assert_eq!(reg(&rt, THIRD_ARGS, 2), CHSTACK_SUCCESS);
        let pair = rt.powerpc().tasks.values().next().unwrap();
        assert_eq!((pair.stacks.len(), pair.unused.len()), (1, 0));
        let [task] = results(&rt);
        assert_eq!(
            rt.memory()
                .read_u32(task + super::super::task_ppc::STACKMEM),
            pair.stacks[0].block.start
        );
    }

    #[test]
    fn raw_do_fmt_needs_somewhere_to_write_and_room_on_the_stack() {
        let args = |procedure| [Is(SCRATCH), Is(0), Is(procedure), Is(0)];
        let body = calls(&[("RawDoFmtPPC", &args(0))]);
        assert!(error(&mut program(&body, |_| {})).contains("nowhere to put the text"));
        // r1 = tc_SPLower + 32
        let body = [
            &calls(&[("FindTaskPPC", &[Is(0)])])[..],
            &[
                lwz(1, crate::exectask::TC_SPLOWER as i32, 3),
                addi(1, 1, 32),
            ],
            &calls(&[("RawDoFmtPPC", &args(SECOND_PPC))]),
        ]
        .concat();
        assert!(error(&mut program(&body, |_| {})).contains("no room on the stack"));
    }

    /// A process that has allocated from another's pool ends: the block stays,
    /// for the owner to free.
    #[test]
    fn a_block_of_another_tasks_pool_goes_with_the_pool() {
        const POOL: Arg = Of(64);
        const BLOCK: Arg = Of(65);
        const FREE: u32 = SECOND_PPC + 0x200;
        let tags = SCRATCH + 0x80;
        let words = [
            &run_ppc(ARGS)[..],
            &[0x2F0E], // move.l a6,-(sp)
            &set_a(6, crate::dispatch::DOS_LIBRARY_BASE),
            &set_d(1, tags),
            &call(-498), // CreateNewProc
            &set_d(1, 2),
            &call(-198), // Delay, for the other to end
            &[0x2C5F],
            &run_ppc(THIRD_ARGS),
            &[RTS],
        ]
        .concat();
        let mut rt = runtime(&words, |mem| {
            // Each leaves its result in SCRATCH or after it, for the next.
            let mut function = |at, args, list, result: u32| {
                let code = [
                    &PROLOGUE()[..],
                    &calls(&[list]),
                    &load(5, result),
                    &[stw(3, 0, 5)],
                    &EPILOGUE(),
                ]
                .concat();
                longs(mem, at, &code);
                longs(mem, args, &[at]);
            };
            let create = ("CreatePoolPPC", &[Is(0), Is(4096), Is(4096)][..]);
            function(CODE_PPC, ARGS, create, SCRATCH);
            let alloc = ("AllocPooledPPC", &[POOL, Is(9)][..]);
            function(SECOND_PPC, SECOND_ARGS, alloc, SCRATCH + 4);
            let free = ("FreePooledPPC", &[POOL, BLOCK, Is(9)][..]);
            function(FREE, THIRD_ARGS, free, SCRATCH + 8);
            // movea.l the base,a6
            let base = SECOND_ARGS + 20 + 4 * 14;
            let mut second = vec![0x2C79, (base >> 16) as u16, base as u16];
            second.extend(run_ppc(SECOND_ARGS));
            second.push(RTS);
            words_68k(mem, SECOND_68K, &second);
            longs(mem, tags, &[0x8000_03EB, SECOND_68K, 0, 0]); // NP_Entry
        });
        run(&mut rt);
        assert_ne!(rt.memory().read_u32(SCRATCH + 4), 0);
        assert_eq!(rt.powerpc().tasks.len(), 1);
        assert_eq!(rt.powerpc().blocks.len(), 1, "the pool");
    }

    /// What vbcc's `realloc` reads is no error; before it, and after the
    /// block, is.
    #[test]
    fn the_sanitizer_knows_the_edges_of_pooled_blocks() {
        for (offset, wrong) in [(-4, false), (0, false), (-8, true), (16, true)] {
            let mut body = calls(&[
                ("CreatePoolPPC", &[Is(MEMF_CLEAR), Is(4096), Is(4096)]),
                ("AllocPooledPPC", &[Of(0), Is(12)]),
            ]);
            body.push(lwz(3, offset, 3));
            let mut rt = program(&body, |_| {});
            rt.memory_mut().enable_sanitizer();
            rt.enable_heap_sanitizer();
            run(&mut rt);
            let violations = rt.memory().shadow().unwrap().violations();
            assert_eq!(!violations.is_empty(), wrong, "{offset}: {violations:?}");
        }
    }

    // --- Beside another process ---

    const MASK: u32 = 1 << 20;
    /// The first process's 68k task and its `struct TaskPPC`.
    pub(in crate::ppcrun) const FIRST: u32 = SCRATCH + 0x100;
    const FIRST_PPC: u32 = SCRATCH + 0x104;
    /// For the second process's results.
    pub(in crate::ppcrun) const OTHERS: u32 = SCRATCH + 0x110;
    const SEM: u32 = SCRATCH + 0x140;

    pub(in crate::ppcrun) fn high(value: u32) -> [u16; 2] {
        [(value >> 16) as u16, value as u16]
    }

    /// 68k code for the second process: `RunPPC(SECOND_ARGS)`.
    pub(in crate::ppcrun) fn second_runs_ppc() -> Vec<u16> {
        // movea.l the base,a6
        let base = high(SECOND_ARGS + super::super::pp::REGS + 4 * 14);
        [&[0x2C79][..], &base, &run_ppc(SECOND_ARGS), &[RTS]].concat()
    }

    /// The same when the first process has the semaphore: its second call.
    fn second_when_owned() -> Vec<u16> {
        [until(RESULTS + 4), second_runs_ppc()].concat()
    }

    /// A function that leaves its results from `at` on.
    fn function_at(list: &[Call<'_>], at: u32) -> Vec<u32> {
        // `calls` puts each address into r4 with two instructions.
        let mut code = Vec::new();
        for (index, call) in list.iter().enumerate() {
            let one = calls(std::slice::from_ref(call));
            code.extend(&one[..one.len() - 3]);
            code.extend(load(4, at + 4 * index as u32));
            code.push(stw(3, 0, 4));
        }
        [&PROLOGUE()[..], &code, &EPILOGUE()].concat()
    }

    /// 68k code that spins until the long at `address` is not 0: tst.l
    /// address; beq.s to it.
    pub(in crate::ppcrun) fn until(address: u32) -> Vec<u16> {
        [&[0x4AB9][..], &high(address), &[0x67F8]].concat()
    }

    /// Starts `second` as a process and runs `first` as PowerPC code. The
    /// second one gets the CPU when the first waits, or when its time is up,
    /// which on a slow host can be anywhere: it does nothing before
    /// [`FIRST_PPC`] is set, and must itself wait for more than that.
    pub(in crate::ppcrun) fn beside(
        first: &[Call<'_>],
        second: &[u16],
        second_ppc: &[Call<'_>],
        setup: impl FnOnce(&mut FlatMemory),
    ) -> Runtime<M68kCpu> {
        let first = [&PROLOGUE()[..], &calls(first), &EPILOGUE()].concat();
        beside_with(&first, second, &function_at(second_ppc, OTHERS), setup)
    }

    /// [`beside`] with PowerPC functions instead of lists of calls.
    pub(in crate::ppcrun) fn beside_with(
        first: &[u32],
        second: &[u16],
        second_ppc: &[u32],
        setup: impl FnOnce(&mut FlatMemory),
    ) -> Runtime<M68kCpu> {
        const TAGS: u32 = SCRATCH + 0x1C0;
        let words = [
            &[0x23F9][..], // move.l ThisTask,FIRST
            &high(EXEC_LIBRARY_BASE + EXEC_BASE_THISTASK_OFFSET),
            &high(FIRST),
            &[0x2F0E], // move.l a6,-(sp)
            &set_a(6, crate::dispatch::DOS_LIBRARY_BASE),
            &set_d(1, TAGS),
            &call(-498), // CreateNewProc
            &[0x2C5F],   // movea.l (sp)+,a6
            &set_saved(),
            &run_ppc(ARGS),
            &store_saved(OTHERS + 0x80),
            &set_a(6, crate::dispatch::DOS_LIBRARY_BASE),
            &set_d(1, 3),
            &call(-198), // Delay, for the other to end
            &[RTS],
        ]
        .concat();
        runtime(&words, |mem| {
            let mut find = calls(&[("FindTaskPPC", &[Is(0)])]);
            find.truncate(find.len() - 3);
            find.extend(load(4, FIRST_PPC));
            find.push(stw(3, 0, 4));
            let (prologue, rest) = first.split_at(PROLOGUE().len());
            let code = [prologue, &find, rest].concat();
            assert!(code.len() < 256);
            longs(mem, CODE_PPC, &code);
            longs(mem, ARGS, &[CODE_PPC]);
            let second = [&until(FIRST_PPC)[..], second].concat();
            words_68k(mem, SECOND_68K, &second);
            longs(mem, SECOND_PPC, second_ppc);
            longs(mem, SECOND_ARGS, &[SECOND_PPC]);
            longs(mem, TAGS, &[0x8000_03EB, SECOND_68K, 0, 0]); // NP_Entry
            setup(mem);
        })
    }

    pub(in crate::ppcrun) fn others<const N: usize>(rt: &Runtime<M68kCpu>) -> [u32; N] {
        std::array::from_fn(|i| rt.memory().read_u32(OTHERS + 4 * i as u32))
    }

    /// The runtime afterwards: the 68k's registers as they were, and only the
    /// first process left.
    pub(in crate::ppcrun) fn finish(mut rt: Runtime<M68kCpu>) -> Runtime<M68kCpu> {
        run(&mut rt);
        assert_eq!(saved(&rt, OTHERS + 0x80), SAVED);
        assert_eq!(rt.powerpc().tasks.len(), 1);
        rt
    }

    /// `task` points to where the address of the task is. `Of` is an offset
    /// from the results in longs.
    pub(in crate::ppcrun) fn at(address: u32) -> Arg {
        Of((address - RESULTS) / 4)
    }

    /// One that comes up as the call blocks isn't lost: it is sent later, when
    /// the task can be woken.
    #[test]
    fn a_change_wakes_ppc_code_that_has_just_blocked() {
        // A `struct NotifyRequest` for a signal.
        const REQUEST: u32 = SCRATCH + 0x90;
        const NRF_SEND_SIGNAL: u32 = 2;
        let wait: &[Call<'_>] = &[
            ("CopyMemPPC", &[Is(FIRST), Is(REQUEST + 16), Is(4)]),
            ("WaitPPC", &[Is(MASK)]),
        ];
        // The other process makes a library call once there is a change:
        // SetSignal(0, 0).
        let second = [
            &until(REQUEST + 16)[..],
            &set_d(0, 0),
            &set_d(1, 0),
            &[0x2C78, 4], // movea.l 4.w,a6
            &call(-306),
            &[RTS],
        ]
        .concat();
        let mut rt = beside(wait, &second, &[], |mem| {
            mem.write_u32(REQUEST + 12, NRF_SEND_SIGNAL);
            mem.write_u8(REQUEST + 20, MASK.trailing_zeros() as u8);
        });
        let watches = rt.dos_mut().notify.shared();
        // The last thing before the call that blocks.
        let mut change = |call: &crate::dispatch::CallInfo| {
            if call.handler_name == "CopyMemPPC" {
                watches.borrow_mut().tell_first(REQUEST);
            }
        };
        rt.run(&mut Vec::new(), Some(&mut change)).unwrap();
        assert_eq!(results::<2>(&rt)[1], MASK);
    }

    #[test]
    fn a_signal_to_either_side_of_a_task_wakes_its_ppc_code() {
        let wait: &[Call<'_>] = &[
            ("WaitPPC", &[Is(MASK | 1 << 21)]),
            ("SetSignalPPC", &[Is(0), Is(0)]),
        ];
        // exec's Signal, for the 68k task and for the `struct TaskPPC`.
        for task in [FIRST, FIRST_PPC] {
            let second = [
                &[0x2279][..], // movea.l task,a1
                &high(task),
                &set_d(0, MASK | 1 << 22),
                &[0x2C78, 4], // movea.l 4.w,a6
                &call(-324),
                &[RTS],
            ]
            .concat();
            let rt = finish(beside(wait, &second, &[], |_| {}));
            assert_eq!(results(&rt), [MASK, 1 << 22]);
        }
        // From PowerPC code.
        for (name, task) in [
            ("SignalPPC", FIRST_PPC),
            ("SignalPPC", FIRST),
            ("Signal68K", FIRST),
        ] {
            let signal: &[Call<'_>] = &[(name, &[at(task), Is(MASK | 1 << 22)])];
            let rt = finish(beside(wait, &second_runs_ppc(), signal, |_| {}));
            assert_eq!(results(&rt), [MASK, 1 << 22], "{name} {task:#x}");
        }
    }

    /// The side that runs gets it: here the 68k's, in a `Run68K`.
    #[test]
    fn a_signal_to_the_struct_task_ppc_wakes_68k_code_the_ppc_waits_for() {
        const RUN: u32 = THIRD_ARGS;
        const WAITS: u32 = SECOND_68K + 0x200;
        let first: &[Call<'_>] = &[("Run68K", &[Is(RUN)]), ("SetSignalPPC", &[Is(0), Is(0)])];
        let signal: &[Call<'_>] = &[("SignalPPC", &[at(FIRST_PPC), Is(MASK | 1 << 22)])];
        let rt = finish(beside(first, &second_runs_ppc(), signal, |mem| {
            longs(mem, RUN, &[WAITS]);
            let code = [&set_d(0, MASK)[..], &[0x2C78, 4], &call(-318), &[RTS]].concat();
            words_68k(mem, WAITS, &code);
        }));
        assert_eq!(reg(&rt, RUN, 0), MASK, "d0 of exec's Wait");
        let [_, left] = results(&rt);
        assert_eq!(left, 1 << 22);
    }

    /// One of the first twelve belongs to one side alone.
    #[test]
    fn a_reserved_signal_stays_on_the_side_it_was_sent_to() {
        let list: &[Call<'_>] = &[
            ("SignalPPC", &[at(FIRST), Is(1 << 5)]),
            ("SignalPPC", &[at(FIRST_PPC), Is(1 << 6)]),
            ("SetSignalPPC", &[Is(0), Is(0)]),
            ("WaitPPC", &[Is(1 << 6)]),
        ];
        let rt = finish(beside(list, &[RTS], &[], |_| {}));
        let [_, _, pending, waited] = results(&rt);
        assert_eq!([pending, waited], [1 << 6; 2]);
    }

    #[test]
    fn a_wait_that_nobody_can_end_is_a_deadlock() {
        for name in ["WaitPPC", "ObtainSemaphorePPC"] {
            let list: &[Call<'_>] = &[
                ("InitSemaphorePPC", &[Is(SEM)]),
                ("ObtainSemaphoreSharedPPC", &[Is(SEM)]),
                (name, &[Is(SEM)]),
            ];
            let error = error(&mut program(&calls(list), |_| {}));
            assert!(error.contains("would deadlock"), "{error}");
            assert!(error.contains(name), "{error}");
        }
    }

    /// Issue #739: `--verbose` shows a call's arguments and result, but not
    /// `--snoop`, whose lines are the `detail`s.
    #[test]
    fn the_trace_has_the_arguments_and_the_result() {
        let list: &[Call<'_>] = &[
            ("AllocVecPPC", &[Is(100), Is(0), Is(32)]),
            ("NewListPPC", &[Is(SCRATCH)]),
            ("IsExceptionMode", &[]),
            // Its procedure is yet to run.
            (
                "RawDoFmtPPC",
                &[Is(SCRATCH + 32), Is(0), Is(SECOND_PPC), Is(7)],
            ),
        ];
        let mut rt = program(&calls(list), |mem| {
            mem.write_u8(SCRATCH + 32, 0);
            longs(mem, SECOND_PPC, &[BLR]);
        });
        let mut events = Vec::new();
        let mut trace = |event: &crate::dispatch::TraceEvent| events.push(event.clone());
        rt.run(&mut Vec::new(), Some(&mut trace)).unwrap();
        events.retain(|event| event.ppc.is_some());
        assert!(events.iter().all(|event| event.detail.is_none()));
        let [block, ..]: [u32; 4] = results(&rt);
        let lines: Vec<String> = events.iter().map(ToString::to_string).collect();
        let expected = [
            format!("(-324) -> AllocVecPPC(0x64, 0x0, 0x20) = {block:#x}, from 0x"),
            format!("(-774) -> NewListPPC({SCRATCH:#x}), from 0x"),
            "(-864) -> IsExceptionMode() = 0x0, from 0x".to_string(),
            format!(
                "(-840) -> RawDoFmtPPC({:#x}, 0x0, {SECOND_PPC:#x}, 0x7), from 0x",
                SCRATCH + 32
            ),
        ];
        assert_eq!(lines.len(), expected.len(), "{lines:?}");
        for (line, expected) in lines.iter().zip(expected) {
            let expected = format!("powerpc.library(ppc){expected}");
            assert!(line.starts_with(&expected), "{line}: {expected}");
        }
    }

    #[test]
    fn wait_time_ends_with_the_time_or_a_signal() {
        let started = std::time::Instant::now();
        // Alone, and with another process there.
        let list: &[Call<'_>] = &[
            ("WaitTime", &[Is(0), Is(20_000)]),
            ("WaitTime", &[Is(MASK), Is(60_000)]),
            ("WaitTime", &[Is(MASK), Is(0)]),
        ];
        let mut rt = program(&calls(list), |_| {});
        run(&mut rt);
        assert_eq!(results(&rt), [0; 3]);
        assert!(started.elapsed() >= Duration::from_millis(80));

        // The other one waits too, and signals when it is told to: a slow host
        // must not make both times pass at once.
        let list: &[Call<'_>] = &[
            ("WaitTime", &[Is(MASK), Is(20_000)]),
            (UNTIL, &[Is(OTHERS)]),
            ("SignalPPC", &[at(OTHERS), Is(MASK)]),
            ("WaitTime", &[Is(MASK), Is(20_000_000)]),
            // Not what is left of that.
            ("WaitTime", &[Is(MASK), Is(1000)]),
        ];
        let other: &[Call<'_>] = &[
            ("FindTaskPPC", &[Is(0)]),
            ("WaitPPC", &[Is(MASK)]),
            ("WaitTime", &[Is(0), Is(20_000)]),
            ("SignalPPC", &[at(FIRST_PPC), Is(MASK)]),
        ];
        let rt = finish(beside(list, &second_runs_ppc(), other, |_| {}));
        let [timed_out, _, _, signalled, again] = results(&rt);
        assert_eq!([timed_out, signalled, again], [0, MASK, 0]);
    }

    #[test]
    fn signals_are_allocated_for_both_sides() {
        let list: &[Call<'_>] = &[
            ("AllocSignalPPC", &[Is(u32::MAX)]),
            ("AllocSignalPPC", &[Is(20)]),
            ("AllocSignalPPC", &[Is(20)]),
            ("SignalPPC", &[at(FIRST_PPC), Is(MASK)]),
            ("FreeSignalPPC", &[Is(20)]),
            ("FreeSignalPPC", &[Is(u32::MAX)]),
            ("AllocSignalPPC", &[Is(20)]),
            ("SetSignalPPC", &[Is(0), Is(0)]),
        ];
        let rt = finish(beside(list, &[RTS], &[], |_| {}));
        let [any, chosen, again, _, _, _, freed, pending] = results(&rt);
        assert!((16..32).contains(&any));
        assert_eq!([chosen, again, freed], [20, u32::MAX, 20]);
        assert_eq!(pending, 0, "what came before it was allocated");
        let mem = rt.memory();
        let tasks = [FIRST, FIRST_PPC].map(|at| mem.read_u32(at));
        for task in tasks {
            let allocated = mem.read_u32(task + exectask::TC_SIGALLOC);
            assert_eq!(allocated & (1 << any | MASK), 1 << any | MASK);
        }
    }

    #[test]
    fn semaphores_nest_and_say_whether_they_were_obtained() {
        const NAME: u32 = SEM + 0x40;
        const SECOND: u32 = SEM + 0x60;
        let list: &[Call<'_>] = &[
            ("AddSemaphorePPC", &[Is(SEM)]),
            ("AddUniqueSemaphorePPC", &[Is(SECOND)]),
            ("FindSemaphorePPC", &[Is(NAME)]),
            ("ObtainSemaphorePPC", &[Is(SEM)]),
            ("AttemptSemaphorePPC", &[Is(SEM)]),
            ("TrySemaphorePPC", &[Is(SEM), Is(1000)]),
            ("ReleaseSemaphorePPC", &[Is(SEM)]),
            ("ReleaseSemaphorePPC", &[Is(SEM)]),
            ("ReleaseSemaphorePPC", &[Is(SEM)]),
        ];
        let rest: &[Call<'_>] = &[
            ("AttemptSemaphoreSharedPPC", &[Is(SEM)]),
            // Nobody will release it.
            ("AttemptSemaphorePPC", &[Is(SEM)]),
            ("TrySemaphorePPC", &[Is(SEM), Is(1000)]),
            ("ReleaseSemaphorePPC", &[Is(SEM)]),
            ("RemSemaphorePPC", &[Is(SEM)]),
            ("FreeSemaphorePPC", &[Is(SEM)]),
            ("FindSemaphorePPC", &[Is(NAME)]),
            ("AddUniqueSemaphorePPC", &[Is(SECOND)]),
        ];
        const YES: u32 = u32::MAX;
        for (list, expected) in [
            (list, vec![YES, 0, SEM, 0, YES, YES, 0, 0, 0]),
            (rest, vec![YES, 0, 0, 0, 0, 0, 0, YES]),
        ] {
            let mut rt = program(&calls(list), |mem| {
                write_c_string(mem, NAME, b"public");
                mem.write_u32(SEM + LN_NAME, NAME);
                mem.write_u32(SECOND + LN_NAME, NAME);
                execsem::init_semaphore_impl(mem, SEM);
                // On no list: `RemSemaphorePPC` needs neighbours.
                longs(mem, SEM, &[SEM + 0x80, SEM + 0x80]);
            });
            run(&mut rt);
            let base = rt.memory().read_u32(ARGS + super::super::pp::REGS + 4 * 14);
            for (index, (call, expected)) in list.iter().zip(expected).enumerate() {
                let result = rt.memory().read_u32(RESULTS + 4 * index as u32);
                // Without a result, and with every register preserved.
                let kept = ["ObtainSemaphorePPC", "ReleaseSemaphorePPC"].contains(&call.0);
                let void = ["RemSemaphorePPC", "FreeSemaphorePPC"].contains(&call.0);
                if kept {
                    assert_eq!(result, base, "{}", call.0);
                } else if !void {
                    assert_eq!(result, expected, "{index} {}", call.0);
                }
            }
            assert!(execsem::is_free(rt.memory(), SEM));
        }

        let list: &[Call<'_>] = &[
            ("InitSemaphorePPC", &[Is(SEM)]),
            ("ReleaseSemaphorePPC", &[Is(SEM)]),
        ];
        let error = error(&mut program(&calls(list), |_| {}));
        assert!(error.contains("doesn't have the semaphore"), "{error}");
    }

    /// Gate D: two tasks and one semaphore, which is handed from one to the
    /// other, or not in time.
    #[test]
    fn a_contended_semaphore_passes_from_task_to_task() {
        let first: &[Call<'_>] = &[
            ("InitSemaphorePPC", &[Is(SEM)]),
            ("ObtainSemaphorePPC", &[Is(SEM)]),
            // The other has got that far, and then waits for it.
            (UNTIL, &[Is(OTHERS + 8)]),
            ("WaitTime", &[Is(0), Is(20_000)]),
            ("CopyMemPPC", &[Is(OTHERS), Is(SCRATCH), Is(20)]),
            ("ReleaseSemaphorePPC", &[Is(SEM)]),
            ("ObtainSemaphorePPC", &[Is(SEM)]),
            ("CopyMemPPC", &[Is(OTHERS), Is(SCRATCH + 0x20), Is(20)]),
            ("ReleaseSemaphorePPC", &[Is(SEM)]),
        ];
        const NONE: u32 = 0x5555_5555;
        for (last, status) in [
            (("ObtainSemaphorePPC", &[Is(SEM)][..]), None),
            (("ObtainSemaphoreSharedPPC", &[Is(SEM)]), None),
            (
                ("TrySemaphorePPC", &[Is(SEM), Is(20_000_000)]),
                Some(ATTEMPT_SUCCESS),
            ),
        ] {
            let second: &[Call<'_>] = &[
                ("AttemptSemaphorePPC", &[Is(SEM)]),
                ("TrySemaphorePPC", &[Is(SEM), Is(5000)]),
                ("FindTaskPPC", &[Is(0)]),
                last,
                ("ReleaseSemaphorePPC", &[Is(SEM)]),
            ];
            let rt = finish(beside(first, &second_when_owned(), second, |mem| {
                longs(mem, OTHERS, &[NONE, NONE, 0, NONE, NONE]);
            }));
            let mem = rt.memory();
            let seen = |at: u32| [0, 4, 12, 16].map(|i| mem.read_u32(at + i));
            assert_eq!(seen(SCRATCH), [0, 0, NONE, NONE], "{}", last.0);
            // The second had it before the first got it back.
            let after = seen(SCRATCH + 0x20);
            assert!(after[2] != NONE && after[3] != NONE, "{}", last.0);
            if let Some(status) = status {
                assert_eq!(after[2], status);
            }
            assert!(execsem::is_free(mem, SEM));
            let queue = mem.read_u32(SEM + 16);
            assert_eq!(queue, SEM + 20, "nobody left in the queue");
        }
    }

    /// The software interrupt that has the owner release it comes while the
    /// other task asks for it: that one has to run it.
    #[test]
    fn software_interrupts_run_while_ppc_code_waits_for_a_semaphore() {
        const NODE: u32 = SCRATCH + 0x20;
        fn queue(ctx: &mut HandlerContext<'_, M68kCpu>) {
            if ctx.mem.read_u32(SCRATCH) == 0 {
                ctx.mem.write_u32(SCRATCH, 1);
                ctx.tasks.softints.queue(ctx.mem, NODE).unwrap();
            }
        }
        fn try_it(ctx: &mut HandlerContext<'_, M68kCpu>) -> Result<(), DispatchError> {
            queue(ctx);
            try_semaphore_ppc(ctx)
        }
        fn obtain_it(ctx: &mut HandlerContext<'_, M68kCpu>) -> Result<(), DispatchError> {
            queue(ctx);
            obtain(ctx, "ObtainSemaphorePPC", -378, false)
        }
        let first: &[Call<'_>] = &[
            ("InitSemaphorePPC", &[Is(SEM)]),
            ("AttemptSemaphorePPC", &[Is(SEM)]),
            ("WaitPPC", &[Is(MASK)]),
            ("ReleaseSemaphorePPC", &[Is(SEM)]),
        ];
        for (name, handler) in [
            ("TrySemaphorePPC", try_it as PpcHandler<M68kCpu>),
            ("ObtainSemaphorePPC", obtain_it),
        ] {
            let second: &[Call<'_>] = &[
                (name, &[Is(SEM), Is(20_000_000)]),
                ("ReleaseSemaphorePPC", &[Is(SEM)]),
            ];
            let started = std::time::Instant::now();
            let mut rt = beside(first, &second_when_owned(), second, |mem| {
                let signal = [
                    &[0x2279][..], // movea.l FIRST,a1
                    &high(FIRST),
                    &set_d(0, MASK),
                    &call(-324),
                    &[RTS],
                ]
                .concat();
                words_68k(mem, SECOND_68K + 0x200, &signal);
                mem.write_u8(NODE + 8, 2); // NT_INTERRUPT
                longs(mem, NODE + 14, &[0, SECOND_68K + 0x200]);
            });
            let calls = rt.ppc_calls_mut();
            let call = calls.iter_mut().find(|call| call.name == name).unwrap();
            call.handler = Some(Function::Own(handler));
            let rt = finish(rt);
            assert!(started.elapsed() < Duration::from_secs(60), "{name}");
            if name == "TrySemaphorePPC" {
                assert_eq!(others(&rt), [ATTEMPT_SUCCESS]);
            }
            assert!(execsem::is_free(rt.memory(), SEM));
        }
    }

    /// The main task, which has the semaphore, waits for Ctrl-C alone.
    #[test]
    fn a_ctrl_c_wakes_the_owner_while_another_task_tries_a_semaphore() {
        fn try_it(ctx: &mut HandlerContext<'_, M68kCpu>) -> Result<(), DispatchError> {
            if ctx.mem.read_u32(SCRATCH) == 0 {
                ctx.mem.write_u32(SCRATCH, 1);
                exectask::put_back_host_break();
            }
            try_semaphore_ppc(ctx)
        }
        let first: &[Call<'_>] = &[
            ("InitSemaphorePPC", &[Is(SEM)]),
            ("AttemptSemaphorePPC", &[Is(SEM)]),
            ("WaitPPC", &[Is(1 << 12)]),
            ("ReleaseSemaphorePPC", &[Is(SEM)]),
        ];
        let second: &[Call<'_>] = &[
            ("TrySemaphorePPC", &[Is(SEM), Is(5_000_000)]),
            ("ReleaseSemaphorePPC", &[Is(SEM)]),
        ];
        // Without the Ctrl-C both would wait: the first for good.
        let mut rt = beside(first, &second_when_owned(), second, |_| {});
        let calls = rt.ppc_calls_mut();
        let call = calls.iter_mut().find(|call| call.name == "TrySemaphorePPC");
        call.unwrap().handler = Some(Function::Own(try_it));
        let rt = finish(rt);
        assert_eq!(others(&rt), [ATTEMPT_SUCCESS]);
        assert_eq!(results::<3>(&rt)[2], 1 << 12);
    }

    /// The same while the other task waits for the time alone.
    #[test]
    fn a_ctrl_c_wakes_the_main_task_while_another_waits_for_the_time() {
        fn wait_it(ctx: &mut HandlerContext<'_, M68kCpu>) -> Result<(), DispatchError> {
            if ctx.mem.read_u32(SCRATCH) == 0 {
                ctx.mem.write_u32(SCRATCH, 1);
                exectask::put_back_host_break();
            }
            wait_time(ctx)
        }
        let first: &[Call<'_>] = &[("WaitPPC", &[Is(1 << 12)])];
        let second: &[Call<'_>] = &[("WaitTime", &[Is(0), Is(20_000_000)])];
        let started = std::time::Instant::now();
        let mut rt = beside(first, &second_runs_ppc(), second, |_| {});
        let calls = rt.ppc_calls_mut();
        let call = calls.iter_mut().find(|call| call.name == "WaitTime");
        call.unwrap().handler = Some(Function::Own(wait_it));
        run(&mut rt);
        // The program ends with the main task, long before that time.
        assert_eq!(results(&rt), [1 << 12]);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    /// The time runs out while the owner is busy, not asleep.
    #[test]
    fn try_semaphore_gives_up_while_another_task_runs() {
        let first: &[Call<'_>] = &[
            ("InitSemaphorePPC", &[Is(SEM)]),
            ("ObtainSemaphorePPC", &[Is(SEM)]),
            (UNTIL, &[Is(OTHERS + 4)]),
            ("ReleaseSemaphorePPC", &[Is(SEM)]),
        ];
        let second: &[Call<'_>] = &[
            ("TrySemaphorePPC", &[Is(SEM), Is(5000)]),
            ("FindTaskPPC", &[Is(0)]),
            ("TrySemaphorePPC", &[Is(SEM), Is(20_000_000)]),
            ("ReleaseSemaphorePPC", &[Is(SEM)]),
        ];
        let rt = finish(beside(first, &second_when_owned(), second, |_| {}));
        let [late, _, in_time] = others(&rt);
        assert_eq!([late, in_time], [ATTEMPT_FAILURE, ATTEMPT_SUCCESS]);
        let mem = rt.memory();
        assert!(execsem::is_free(mem, SEM));
        assert_eq!(mem.read_u32(SEM + 16), SEM + 20, "nobody left in the queue");
    }

    /// While the list is locked no task joins it, and none leaves.
    #[test]
    fn a_locked_task_list_stays_as_it_is() {
        let length = |rt: &Runtime<M68kCpu>| {
            let mem = rt.memory();
            let mut node = mem.read_u32(rt.powerpc().task_list);
            let mut length = 0;
            while mem.read_u32(node) != 0 {
                node = mem.read_u32(node);
                length += 1;
            }
            length
        };
        let first: &[Call<'_>] = &[
            ("LockTaskList", &[]),
            ("WaitTime", &[Is(0), Is(30_000)]),
            // Its RunPPC has not started.
            ("CopyMemPPC", &[Is(OTHERS), Is(SCRATCH), Is(4)]),
            ("UnLockTaskList", &[]),
            (UNTIL, &[Is(OTHERS)]),
            // It waits in PowerPC code: this time it ends while we have it.
            ("LockTaskList", &[]),
            ("SignalPPC", &[at(OTHERS), Is(MASK)]),
            (UNTIL, &[Is(OTHERS + 4)]),
            ("WaitTime", &[Is(0), Is(30_000)]),
            // Nobody gets this one, but the structure is still there.
            ("SignalPPC", &[at(OTHERS), Is(MASK)]),
        ];
        let second: &[Call<'_>] = &[("FindTaskPPC", &[Is(0)]), ("WaitPPC", &[Is(MASK)])];
        let unlock = ("UnLockTaskList", &[][..]);
        for unlocked in [false, true] {
            let mut list = first.to_vec();
            if unlocked {
                list.push(unlock);
            }
            // When the first has the list locked.
            let second_68k = [until(RESULTS), second_runs_ppc()].concat();
            let rt = finish(beside(&list, &second_68k, second, |_| {}));
            assert_eq!(rt.memory().read_u32(SCRATCH), 0);
            let [_, waited] = others(&rt);
            assert_eq!(waited, MASK);
            assert_eq!(length(&rt), if unlocked { 1 } else { 2 });
            assert_eq!(rt.powerpc().ended.len(), usize::from(!unlocked));
        }

        let error = error(&mut program(&calls(&[unlock]), |_| {}));
        assert!(error.contains("doesn't have the list locked"), "{error}");
    }

    /// A software interrupt, 68k code, is all that can wake the task: one
    /// that is there before it waits, or comes while it starts to.
    #[test]
    fn software_interrupts_run_while_ppc_code_waits() {
        const NODE: u32 = SCRATCH + 0x20;
        fn queue(ctx: &mut HandlerContext<'_, M68kCpu>) {
            if ctx.mem.read_u32(OTHERS) == 0 {
                ctx.mem.write_u32(OTHERS, 1);
                ctx.tasks.softints.queue(ctx.mem, NODE).unwrap();
            }
        }
        fn queues(ctx: &mut HandlerContext<'_, M68kCpu>) -> Result<(), DispatchError> {
            queue(ctx);
            Ok(())
        }
        fn queues_and_waits(ctx: &mut HandlerContext<'_, M68kCpu>) -> Result<(), DispatchError> {
            queue(ctx);
            wait_ppc(ctx)
        }
        for (name, handler) in [
            ("SetCache", queues as PpcHandler<M68kCpu>),
            ("WaitPPC", queues_and_waits),
        ] {
            let list: &[Call<'_>] = &[
                ("SetCache", &[]),
                ("WaitPPC", &[Is(MASK)]),
                ("WaitTime", &[Is(MASK), Is(0)]),
            ];
            let mut rt = beside(list, &[RTS], &[], |mem| {
                let code = [
                    &[0x2279][..], // movea.l FIRST,a1
                    &high(FIRST),
                    &set_d(0, MASK),
                    &call(-324), // Signal: a6 is exec's base
                    &set_d(0, 0xBAD0_BAD0),
                    &set_a(0, 0xBAD0_BAD0),
                    &[RTS],
                ]
                .concat();
                words_68k(mem, SECOND_68K + 0x200, &code);
                mem.write_u8(NODE + 8, 2); // NT_INTERRUPT
                longs(mem, NODE + 14, &[0, SECOND_68K + 0x200]);
            });
            let calls = rt.ppc_calls_mut();
            let call = calls.iter_mut().find(|call| call.name == name).unwrap();
            call.handler = Some(Function::Own(handler));
            let rt = finish(rt);
            let [_, waited, again] = results(&rt);
            assert_eq!([waited, again], [MASK, 0], "{name}");
            let pair = rt.powerpc().tasks.values().next().unwrap();
            assert!(pair.frames.is_empty());
        }
    }
}
