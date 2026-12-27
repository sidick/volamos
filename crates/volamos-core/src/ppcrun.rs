//! Running PowerPC code beside the 68k (issue #709): `RunPPC`, `Run68K`, and
//! what the run loop needs to know about them. The library around them is
//! [`crate::powerpc`], the processor is the `volamos-ppc` crate, and the
//! functions PowerPC code calls, but for `Run68K`, are in [`functions`].
//!
//! # One task, two processors
//!
//! On a real machine `RunPPC` makes a "mirror" PowerPC task for the calling
//! process, sends it the work and waits; `Run68K` is the same the other way
//! round. So only one of the two ever runs, and here they are one task to
//! [`crate::taskswitch`], which knows nothing of the PowerPC. Which side has
//! the CPU is the newest entry of the task's stack of calls between them
//! ([`Frame`]): in a `RunPPC`, the PowerPC; in a `Run68K`, or with none, the
//! 68k. The side that waits keeps its registers: the 68k's stay in the
//! [`Cpu`] (so a task switch saves and restores them as ever), a PowerPC task
//! has a processor of its own, so a switch need not touch it.
//!
//! The run loop ([`Runtime::run`](crate::dispatch::Runtime::run)) asks
//! [`PpcRuntime::runs`] before each turn, and runs [`run_slice`] instead of
//! the 68k. Both stop at the same deadlines, so PowerPC code is preempted as
//! 68k code is.
//!
//! # Calls from PowerPC code
//!
//! PowerPC code calls a function by the address at `base + LVO + 2`. Here that
//! is one of a block of addresses, 4 bytes each, where the interpreter stops
//! ([`volamos_ppc::Stop::Stub`]) and [`PpcCall`] says what to do. The first is
//! the return address of code that `RunPPC` started, the second that of a
//! procedure `RawDoFmtPPC` calls.
//!
//! The word before each address stays an unknown call's, so that 68k code
//! calling one of these functions is told which.
//!
//! A call that blocks is made again when the task is woken, as in 68k code
//! ([`crate::taskswitch`]): `pc` goes back to the function's address, and the
//! 68k's registers stay those that wait in `RunPPC`
//! ([`Retry::InPowerPc`](crate::taskswitch::Retry::InPowerPc)).
//!
//! # Ground truth
//!
//! `RunPPC` and `Run68K` in `powerpc.doc`, and `struct TaskPPC` in
//! `powerpc/tasksPPC.i`, both Haage & Partner's (WarpUP 5.1). For what these
//! leave open (the size of the PowerPC stack, the answer to a caller that is
//! no process, which signals move), PiStorm's library, as [`crate::powerpc`]
//! has it.
//!
//! # Limits
//!
//! - `PPF_ASYNC`, and `RunPPC`'s `PPF_THROW` (`Run68K` has none), stop the
//!   program and say so.
//! - PowerPC time is not modelled: `RunPPC` refuses under `--clock-mhz`.
//! - A PowerPC semaphore's `ss_Owner`, and the waiting tasks on its queue, are
//!   the 68k tasks of the pairs, not their `struct TaskPPC`.
//! - The sanitizer sees PowerPC accesses, but tracks only the 68k stack.

use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::atomic::Ordering;
use std::time::Instant;

use volamos_ppc::{Bus, Ppc, PpcState, Stop};

use crate::cpu::{
    AddressRegister, Cpu, DataRegister, LimitKind, RegisterSnapshot, RunLimits, capture, restore,
};
use crate::dispatch::{DispatchError, HandlerContext};
use crate::execlist::{LN_NAME, LN_TYPE, add_tail_impl, init_list_header, remove_impl};
use crate::execmem::{MEMF_CLEAR, MEMF_PUBLIC, alloc_aligned_block, free_aligned_block};
use crate::execsem::{
    Obtained, SIGNAL_SEMAPHORE_SIZE, init_semaphore_impl, is_free, obtain_or_block,
    release_and_hand_over,
};
use crate::exectask::{
    CLI_COMMAND_NAME_OFFSET, NT_PROCESS, PR_CLI_OFFSET, PendingTimers, TC_SIGALLOC, TC_SIGRECVD,
    TC_SPLOWER, TC_SPUPPER, TC_STATE, TS_RUN,
};
use crate::guestmem::{addr_from_bptr, read_bstr, read_c_string, write_c_string};
use crate::lvos::powerpc::{FIRST_PPC_LVO, POWERPC_LVOS};
use crate::memory::AddressSpace;
use crate::powerpc::{POWERPC_LIBRARY, Personality};
use crate::taskswitch::TaskScheduler;

pub(crate) mod functions;

/// `struct PowerPC` (`powerpc/powerpc.i`), what both calls take and return.
mod pp {
    pub const CODE: u32 = 0;
    pub const OFFSET: u32 = 4;
    pub const FLAGS: u32 = 8;
    pub const STACKPTR: u32 = 12;
    pub const STACKSIZE: u32 = 16;
    /// `d0`-`d7`, then `a0`-`a6`.
    pub const REGS: u32 = 20;
    /// `fp0`-`fp7`, as doubles.
    pub const FREGS: u32 = 80;

    /// `PPF_ASYNC`: don't wait for the other side.
    pub const ASYNC: u32 = 1 << 0;
    /// `PPF_LINEAR`: the first eight values are `r3`-`r10`.
    pub const LINEAR: u32 = 1 << 1;
    /// `PPF_THROW`: raise an exception first.
    pub const THROW: u32 = 1 << 2;
}

/// `PPERR_SUCCESS`.
const PPERR_SUCCESS: u32 = 0;
/// `PPERR_MISCERR`.
const PPERR_MISCERR: u32 = 3;

/// The PowerPC register for each of `PP_REGS`: the table in `RunPPC`'s
/// autodoc.
const REGISTER_MAP: [usize; 15] = [3, 4, 22, 23, 24, 25, 26, 27, 5, 6, 28, 29, 2, 30, 31];

/// The PowerPC register for each of `PP_REGS`. For `PPF_LINEAR` the autodoc
/// has "the values at the indexes 0-7 map to the registers r3-r10"; of the
/// others, 8 and 9 would be `r5` and `r6`, which are taken, and the rest keep
/// their places. `None`: nowhere.
fn register_for(index: usize, linear: bool) -> Option<usize> {
    match index {
        0..=7 if linear => Some(3 + index),
        8 | 9 if linear => None,
        _ => Some(REGISTER_MAP[index]),
    }
}

/// The PowerPC registers for `PP_FREGS`, with `PPF_LINEAR` too: "the mapping
/// for the FP values remains the same".
const FP_REGISTERS: Range<usize> = 1..9;

/// Offsets in `struct TaskPPC` (`powerpc/tasksPPC.i`), which starts with a
/// `struct Task`.
mod task_ppc {
    pub const STACKSIZE: u32 = 92;
    pub const STACKMEM: u32 = 96;
    pub const TASKPTR: u32 = 104;
    pub const POWERPCBASE: u32 = 188;
    pub const ID: u32 = 208;
    pub const SIZE: u32 = 242;
}

/// Where a task's `struct TaskPtr` is in the block of its `struct TaskPPC`,
/// and after that its name.
const TASK_PTR_OFFSET: u32 = task_ppc::SIZE + 2;
const TASK_NAME_OFFSET: u32 = TASK_PTR_OFFSET + 18;
/// `TaskPtr.tptr_Task`, after a `struct Node` (`powerpc/tasksPPC.i`).
const TPTR_TASK: u32 = 14;

/// `NT_PPCTASK` (`powerpc/tasksPPC.i`).
const NT_PPCTASK: u8 = 100;

/// The signals that belong to the pair, not to one of its two tasks: all but
/// exec's sixteen reserved ones, whose upper four are the `SIGBREAKF_` ones and
/// do move. As PiStorm's library has it.
const SHARED_SIGNALS: u32 = 0xFFFF_F000;

/// Bytes at the start of a PowerPC stack frame before the arguments: the
/// linkage area, whose first long points to the caller's frame. `Run68K` reads
/// stack arguments from "offset 24" too (autodoc).
const LINKAGE_AREA: u32 = 24;
/// Room for the eight register arguments, where the called function may put
/// them.
const REGISTER_ARGUMENTS: u32 = 32;
/// Alignment of a PowerPC stack frame here.
const FRAME_ALIGN: u32 = 32;

/// The time base counts every fourth clock of the bus on the 603, 604 and 750,
/// and a bus of 100 MHz makes that 40 ns.
const NANOS_PER_TICK: u128 = 40;

/// Bytes the runtime takes on the PowerPC stack to call a function: a frame's
/// linkage area and room for the register arguments.
const CALL_FRAME: u32 = 64;

/// The most PowerPC instructions run before looking at the deadline and the
/// run's limits again: the 68k's own batch.
const SLICE: u64 = 1 << 16;

/// One call from one processor to the other that has not returned.
enum Frame {
    /// The PowerPC runs, for a `RunPPC` whose 68k registers are in the [`Cpu`].
    RunPpc {
        /// The caller's `struct PowerPC`.
        args: u32,
        linear: bool,
        /// The PowerPC's registers before: those of the code that waits in a
        /// `Run68K`, if any.
        outer: Box<PpcState>,
        /// How many stacks there were.
        stacks: usize,
        /// The number the next trampoline had then
        /// (`ContinuationStack::last_number`).
        number: u64,
    },
    /// The 68k runs, for a `Run68K`. The PowerPC's registers are in its [`Ppc`].
    Run68k {
        /// The caller's `struct PowerPC`.
        args: u32,
        /// The registers the 68k side has waiting in its `RunPPC`.
        parked: Box<RegisterSnapshot>,
        /// The number of its trampoline.
        number: u64,
    },
    /// The PowerPC runs the procedure of a `RawDoFmtPPC`.
    PutCh(functions::PutCh),
    /// The 68k runs software interrupts, on the stack of its side of the task:
    /// see [`run_softints`].
    SoftInts {
        /// The number of the first one's trampoline.
        number: u64,
    },
}

/// A PowerPC stack.
struct Stack {
    /// The block, from its start to the end of the stack.
    block: Range<u32>,
    /// The size asked for, a little less.
    size: u32,
}

/// The PowerPC side of a 68k process, from its first `RunPPC` to its end.
struct PpcTask {
    cpu: Ppc,
    frames: Vec<Frame>,
    /// The guest's `struct TaskPPC`.
    task_ppc: u32,
    /// The newest is the one the outermost `RunPPC` starts on. Those before it
    /// are what `ChangeStack` left: code that waits may still be on one, so
    /// they stay until the end, or that of the nested `RunPPC` it was called
    /// in.
    stacks: Vec<Stack>,
    /// To be freed: see [`free_unused_stacks`].
    unused: Vec<Stack>,
}

impl PpcTask {
    fn runs(&self) -> bool {
        matches!(
            self.frames.last(),
            Some(Frame::RunPpc { .. } | Frame::PutCh(_))
        )
    }

    /// Which of its stacks `sp` is on.
    fn stack_at(&self, sp: u32) -> Option<&Stack> {
        self.stacks
            .iter()
            .find(|stack| (stack.block.start..=stack.block.end).contains(&sp))
    }

    /// The end of the stack for the outermost `RunPPC`.
    fn stack_top(&self) -> u32 {
        self.stacks.last().expect("made with one").block.end
    }

    /// Goes back to the registers from before a `RunPPC`, and returns those it
    /// ended with. FPSCR stays: it is the task's, rounding mode and all.
    ///
    /// The code that waits, if any, is still on the stack it was on, so those
    /// that `ChangeStack` made since are of no more use.
    fn leave_run_ppc(&mut self, outer: PpcState, stacks: usize) -> PpcState {
        if !self.frames.is_empty() {
            self.unused.extend(self.stacks.drain(stacks..));
        }
        let state = std::mem::replace(&mut self.cpu.state, outer);
        self.cpu.state.fpscr = state.fpscr;
        state
    }
}

/// Everything the runtime has about the PowerPC. Always there; without
/// `--ppc` nothing can add a task to it.
pub struct PpcRuntime {
    base: u32,
    /// See the module doc: the first is the return address.
    stubs: Range<u32>,
    /// The guest's list of its PowerPC tasks, for `LockTaskList`.
    task_list: u32,
    /// The semaphore `LockTaskList` obtains.
    task_list_lock: u32,
    /// The `struct TaskPPC` of tasks that ended while that was held: they stay
    /// on the list until it is free.
    ended: Vec<u32>,
    /// The guest's list of public PowerPC semaphores.
    semaphore_list: u32,
    /// The guest's list of public PowerPC message ports.
    port_list: u32,
    /// Memory that PowerPC code has allocated, by address.
    blocks: BTreeMap<u32, functions::Block>,
    personality: Personality,
    started: Instant,
    /// By the 68k task's address.
    tasks: BTreeMap<u32, PpcTask>,
    last_id: u32,
}

impl Default for PpcRuntime {
    fn default() -> Self {
        Self {
            base: 0,
            stubs: 0..0,
            task_list: 0,
            task_list_lock: 0,
            ended: Vec::new(),
            semaphore_list: 0,
            port_list: 0,
            blocks: BTreeMap::new(),
            personality: Personality::EMU68,
            started: Instant::now(),
            tasks: BTreeMap::new(),
            last_id: 0,
        }
    }
}

impl PpcRuntime {
    /// Sets up for the library at `base`. From `at` on it has [`guest_bytes`]:
    /// the addresses of its functions for PowerPC code, and a list header.
    pub(crate) fn enable(
        &mut self,
        mem: &mut dyn AddressSpace,
        base: u32,
        at: u32,
        personality: Personality,
    ) {
        self.base = base;
        self.personality = personality;
        self.stubs = at..at + stub_bytes();
        self.task_list = self.stubs.end;
        init_list_header(mem, self.task_list);
        self.semaphore_list = self.task_list + LIST_SIZE;
        init_list_header(mem, self.semaphore_list);
        self.port_list = self.semaphore_list + LIST_SIZE;
        init_list_header(mem, self.port_list);
        self.task_list_lock = self.port_list + LIST_SIZE;
        init_semaphore_impl(mem, self.task_list_lock);
        // The first ones are return addresses, which no vector has.
        for (entry, stub) in ppc_functions().zip((at + 4 * RETURN_STUBS..).step_by(4)) {
            let vector = base.wrapping_add(entry.lvo as u32);
            mem.write_u32(vector + 2, stub);
        }
    }

    /// Whether `task` is in PowerPC code.
    pub(crate) fn runs(&self, task: u32) -> bool {
        self.tasks.get(&task).is_some_and(PpcTask::runs)
    }

    /// Whether any process has a PowerPC side.
    pub(crate) fn any_task(&self) -> bool {
        !self.tasks.is_empty()
    }

    /// Whether any process is in PowerPC code.
    pub(crate) fn any_running(&self) -> bool {
        self.tasks.values().any(PpcTask::runs)
    }

    /// The registers of `task`, whose PowerPC code made the call being
    /// handled.
    fn state(&mut self, task: u32) -> &mut PpcState {
        &mut self.pair(task).cpu.state
    }

    fn pair(&mut self, task: u32) -> &mut PpcTask {
        self.tasks
            .get_mut(&task)
            .expect("only a task with a PowerPC side calls from there")
    }

    /// The call the runtime made into `task`'s 68k code with this number has
    /// returned. Any between the processors since then that hasn't was left
    /// without returning, and is over.
    pub(crate) fn drop_calls_after(&mut self, task: u32, returned: u64) {
        let Some(pair) = self.tasks.get_mut(&task) else {
            return;
        };
        let after = |frame: &Frame| match frame {
            Frame::RunPpc { number, .. }
            | Frame::Run68k { number, .. }
            | Frame::PutCh(functions::PutCh { number, .. })
            | Frame::SoftInts { number } => *number > returned,
        };
        while pair.frames.last().is_some_and(after) {
            if let Some(Frame::RunPpc { outer, stacks, .. }) = pair.frames.pop() {
                pair.leave_run_ppc(*outer, stacks);
            }
        }
    }

    /// `Signal` for `target`, if that is a `struct TaskPPC`. "All signals,
    /// which are sent to a task currently waiting for its mirror task to
    /// complete, are transferred automatically to the mirror task" (`SignalPPC`
    /// in `powerpc.doc`): the shared ones go to the side that runs.
    pub(crate) fn signal<M: AddressSpace>(
        &self,
        mem: &mut M,
        tasks: &mut TaskScheduler,
        target: u32,
        signals: u32,
    ) -> bool {
        let pair = self.tasks.iter().find(|(_, p)| p.task_ppc == target);
        if pair.is_none() && !self.ended.contains(&target) {
            return false;
        }
        let received = mem.read_u32(target + TC_SIGRECVD) | signals;
        mem.write_u32(target + TC_SIGRECVD, received);
        let Some((&task, pair)) = pair else {
            // It has ended, and is still on the locked list.
            return true;
        };
        if pair.runs() {
            tasks.wake_if_signal_matches(task, received);
        } else {
            move_signals(mem, target, task);
            tasks.wake_if_signal_matches(task, mem.read_u32(task + TC_SIGRECVD));
        }
        true
    }

    /// The software interrupts `task` ran for are done: the side that ran
    /// before goes on.
    pub(crate) fn softints_done(&mut self, task: u32) {
        if let Some(pair) = self.tasks.get_mut(&task)
            && let Some(Frame::SoftInts { .. }) = pair.frames.last()
        {
            pair.frames.pop();
        }
    }

    /// Where `task`'s PowerPC code is, as `(pc, lr)`.
    pub(crate) fn location(&self, task: u32) -> (u32, u32) {
        self.tasks
            .get(&task)
            .map_or((0, 0), |t| (t.cpu.state.pc, t.cpu.state.lr))
    }

    /// Has the function `task`'s PowerPC code called return to its caller.
    pub(crate) fn return_to_caller(&mut self, task: u32) {
        let state = self.state(task);
        state.pc = state.lr;
    }

    /// Has it call the function whose address is `stub` once more instead:
    /// the call has blocked. A handler that blocks has changed none of the
    /// task's registers, so the arguments and `lr` are still those of the
    /// caller.
    pub(crate) fn call_again(&mut self, task: u32, stub: u32) {
        self.state(task).pc = stub;
    }
}

/// The functions called from PowerPC code, in the order of their addresses.
fn ppc_functions() -> impl Iterator<Item = &'static crate::lvos::LvoEntry> {
    POWERPC_LVOS.iter().filter(|e| e.lvo <= FIRST_PPC_LVO)
}

/// How many of the addresses are return addresses: see the module doc.
const RETURN_STUBS: u32 = 2;

/// The size of the block of addresses that stand for functions.
fn stub_bytes() -> u32 {
    4 * (RETURN_STUBS + ppc_functions().count() as u32)
}

/// The size of a `struct List`, up to a multiple of 4.
const LIST_SIZE: u32 = 16;

/// The size of [`PpcRuntime`]'s own guest memory: the addresses, three
/// `struct List`s and a `struct SignalSemaphore`.
pub(crate) fn guest_bytes() -> u32 {
    stub_bytes() + 3 * LIST_SIZE + SIGNAL_SEMAPHORE_SIZE.next_multiple_of(4)
}

type PpcHandler<C> = fn(&mut HandlerContext<'_, C>) -> Result<(), DispatchError>;

/// What stands behind one of the addresses. The handler finds the arguments
/// in the task's PowerPC registers and leaves its result in `r3`; `pc` is
/// already the caller's.
pub(crate) struct PpcCall<C: Cpu> {
    pub name: &'static str,
    pub lvo: i32,
    handler: Option<functions::Function<C>>,
}

impl<C: Cpu> Clone for PpcCall<C> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<C: Cpu> Copy for PpcCall<C> {}

impl<C: Cpu> PpcCall<C> {
    pub(crate) fn call(&self, ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
        match self.handler {
            Some(function) => function.call(ctx, self.name, self.lvo),
            None => {
                let (caller, _) = ctx.ppc.location(ctx.current_task);
                Err(failed(
                    self.name,
                    self.lvo,
                    format!(
                        "called from PowerPC code at {caller:#010x}: volamos doesn't have this \
                         function yet"
                    ),
                ))
            }
        }
    }
}

/// What to do at each of [`PpcRuntime`]'s addresses, in order.
pub(crate) fn ppc_calls<C: Cpu + 'static>() -> Vec<PpcCall<C>> {
    let return_stubs: [(_, PpcHandler<C>); RETURN_STUBS as usize] = [
        ("<end of RunPPC>", end_run_ppc::<C>),
        ("<end of PutChProc>", functions::end_put_ch::<C>),
    ];
    return_stubs
        .into_iter()
        .map(|(name, handler)| PpcCall {
            name,
            lvo: 0,
            handler: Some(functions::Function::Own(handler)),
        })
        .chain(ppc_functions().map(|entry| PpcCall {
            name: entry.name,
            lvo: entry.lvo,
            handler: functions::function(entry.name),
        }))
        .collect()
}

/// An error of another library's handler that `name` called.
fn renamed(error: DispatchError, name: &str, lvo: i32) -> DispatchError {
    match error {
        DispatchError::HandlerFailed { message, .. } => failed(name, lvo, message),
        other => other,
    }
}

fn failed(name: &str, lvo: i32, message: String) -> DispatchError {
    DispatchError::HandlerFailed {
        library: POWERPC_LIBRARY.to_string(),
        lvo,
        handler_name: name.to_string(),
        message,
    }
}

/// Why [`run_slice`] returned.
pub(crate) enum SliceEnd {
    /// At the address with this index: a function was called.
    Call(usize),
    /// The deadline has passed.
    Preempted,
    /// One of the run's limits was reached.
    Limit(LimitKind),
    /// The program did something that ends it, at `pc`.
    Failed { reason: String, pc: u32 },
}

/// Runs `task`'s PowerPC code until it calls a function, `deadline` passes or
/// `limits` say so.
pub(crate) fn run_slice<M: AddressSpace>(
    ppc: &mut PpcRuntime,
    mem: &mut M,
    task: u32,
    timers: &PendingTimers,
    deadline: Option<Instant>,
    limits: &RunLimits,
) -> SliceEnd {
    let started = ppc.started;
    let first_stub = ppc.stubs.start;
    let cpu = &mut ppc.pair(task).cpu;
    // Something else may have run since, and written there. `lwarx` promises
    // nothing about how long a reservation lasts.
    cpu.state.reservation = None;
    // See `RunLimits::phase`: odd while guest code runs.
    limits.phase.fetch_add(1, Ordering::Relaxed);
    let end = loop {
        if deadline.is_some_and(|deadline| timers.now() >= deadline) {
            break SliceEnd::Preempted;
        }
        if limits
            .stop
            .as_ref()
            .is_some_and(|stop| stop.load(Ordering::Relaxed))
        {
            break SliceEnd::Limit(LimitKind::Stopped);
        }
        let mut count = SLICE;
        if let Some(max) = limits.max_instructions {
            count = count.min(max.saturating_sub(limits.used.load(Ordering::Relaxed)));
            if count == 0 {
                break SliceEnd::Limit(LimitKind::Instructions);
            }
        }
        let (stop, executed) = run_instructions(cpu, mem, timers, started, count);
        limits.used.fetch_add(executed, Ordering::Relaxed);
        let pc = cpu.state.pc;
        let reason = match stop {
            Stop::Limit => continue,
            Stop::Stub => break SliceEnd::Call(((pc - first_stub) / 4) as usize),
            Stop::NoMemory => "there is no memory there to run code from".to_string(),
            Stop::BadAccess { addr, write } => format!(
                "it {} {addr:#010x}, where there is no memory",
                if write { "writes to" } else { "reads from" }
            ),
            Stop::Alignment { addr } => {
                format!("lwarx or stwcx. of {addr:#010x}, which is not a multiple of 4")
            }
            Stop::Trap(insn) => format!("a trap instruction ({:#010x}) fired", insn.0),
            Stop::SystemCall => "a system call (sc), which WarpOS programs don't use".to_string(),
            Stop::Illegal(insn) => format!("{:#010x} is not an instruction", insn.0),
            Stop::Unsupported(op, insn) => {
                format!(
                    "volamos can't run this instruction: {op:?} ({:#010x})",
                    insn.0
                )
            }
        };
        break SliceEnd::Failed {
            reason: format!("in PowerPC code: {reason}"),
            pc,
        };
    };
    limits.phase.fetch_add(1, Ordering::Relaxed);
    end
}

/// [`Ppc::run`] on guest memory. Under the sanitizer, one instruction at a
/// time, so that what it finds is reported at the right one.
fn run_instructions<M: AddressSpace>(
    cpu: &mut Ppc,
    mem: &mut M,
    timers: &PendingTimers,
    started: Instant,
    count: u64,
) -> (Stop, u64) {
    let sanitized = mem.shadow().is_some();
    let mut bus = GuestBus {
        mem,
        timers,
        started,
        sanitized,
    };
    if !sanitized {
        return cpu.run(&mut bus, count);
    }
    for executed in 0..count {
        if let Some(shadow) = bus.mem.shadow_mut() {
            shadow.set_current_pc(cpu.state.pc);
        }
        match cpu.run(&mut bus, 1) {
            (Stop::Limit, _) => {}
            // `n`: a call the instruction made is reported with it.
            (stop, n) => return (stop, executed + n),
        }
    }
    (Stop::Limit, count)
}

/// Guest memory and time, as the interpreter wants them.
struct GuestBus<'a, M> {
    mem: &'a mut M,
    timers: &'a PendingTimers,
    started: Instant,
    sanitized: bool,
}

impl<M: AddressSpace> Bus for GuestBus<'_, M> {
    fn fetch(&mut self, addr: u32) -> Option<u32> {
        if !self.mem.is_mapped(addr, 4) {
            return None;
        }
        if self.sanitized {
            // Not a read of the program's, for the sanitizer to judge.
            let byte = |i| self.mem.peek_u8(addr + i);
            return Some(u32::from_be_bytes([byte(0), byte(1), byte(2), byte(3)]));
        }
        Some(self.mem.read_u32(addr))
    }

    fn read8(&mut self, addr: u32) -> Option<u8> {
        self.mem.is_mapped(addr, 1).then(|| self.mem.read_u8(addr))
    }

    fn read16(&mut self, addr: u32) -> Option<u16> {
        self.mem.is_mapped(addr, 2).then(|| self.mem.read_u16(addr))
    }

    fn read32(&mut self, addr: u32) -> Option<u32> {
        self.mem.is_mapped(addr, 4).then(|| self.mem.read_u32(addr))
    }

    fn write8(&mut self, addr: u32, value: u8) -> Option<()> {
        self.mem
            .is_mapped(addr, 1)
            .then(|| self.mem.write_u8(addr, value))
    }

    fn write16(&mut self, addr: u32, value: u16) -> Option<()> {
        self.mem
            .is_mapped(addr, 2)
            .then(|| self.mem.write_u16(addr, value))
    }

    fn write32(&mut self, addr: u32, value: u32) -> Option<()> {
        self.mem
            .is_mapped(addr, 4)
            .then(|| self.mem.write_u32(addr, value))
    }

    fn time_base(&mut self) -> u64 {
        let elapsed = self.timers.now().saturating_duration_since(self.started);
        (elapsed.as_nanos() / NANOS_PER_TICK) as u64
    }
}

/// Reads one of `PP_REGS` at `args`. Not for the sanitizer to judge: callers
/// set only the ones their function takes, and passing on what is in the
/// others is no use of it.
fn peek_register(mem: &dyn AddressSpace, args: u32, index: usize) -> u32 {
    let at = args.wrapping_add(pp::REGS + 4 * index as u32);
    u32::from_be_bytes(std::array::from_fn(|i| {
        mem.peek_u8(at.wrapping_add(i as u32))
    }))
}

/// [`peek_register`] for one of `PP_FREGS`.
fn peek_fp_register(mem: &dyn AddressSpace, args: u32, index: usize) -> u64 {
    let at = args.wrapping_add(pp::FREGS + 8 * index as u32);
    u64::from_be_bytes(std::array::from_fn(|i| {
        mem.peek_u8(at.wrapping_add(i as u32))
    }))
}

/// Writes one of `PP_FREGS` back.
fn write_fp_register(mem: &mut dyn AddressSpace, args: u32, index: usize, value: u64) {
    let at = args.wrapping_add(pp::FREGS + 8 * index as u32);
    mem.write_u32(at, (value >> 32) as u32);
    mem.write_u32(at.wrapping_add(4), value as u32);
}

/// Moves the pending [`SHARED_SIGNALS`] of one task of a pair to the other:
/// whoever runs has them.
fn move_signals(mem: &mut dyn AddressSpace, from: u32, to: u32) {
    let pending = mem.read_u32(from + TC_SIGRECVD);
    let moved = pending & SHARED_SIGNALS;
    if moved != 0 {
        mem.write_u32(from + TC_SIGRECVD, pending & !moved);
        let there = mem.read_u32(to + TC_SIGRECVD);
        mem.write_u32(to + TC_SIGRECVD, there | moved);
    }
}

/// What the 68k side has for the PowerPC side: its pending signals, and which
/// are allocated, "kept coherent on both CPU's" (`AllocSignalPPC`).
pub(crate) fn pass_to_ppc(mem: &mut dyn AddressSpace, task: u32, task_ppc: u32) {
    move_signals(mem, task, task_ppc);
    let allocated = mem.read_u32(task + TC_SIGALLOC);
    mem.write_u32(task_ppc + TC_SIGALLOC, allocated);
}

/// The name of the program `task` runs, or its own.
fn program_name(mem: &dyn AddressSpace, task: u32) -> Vec<u8> {
    let cli = addr_from_bptr(mem.read_u32(task + PR_CLI_OFFSET));
    if cli != 0 {
        let name = read_bstr(
            mem,
            addr_from_bptr(mem.read_u32(cli + CLI_COMMAND_NAME_OFFSET)),
        );
        if !name.is_empty() {
            return name;
        }
    }
    match mem.read_u32(task + LN_NAME) {
        0 => Vec::new(),
        name => read_c_string(mem, name),
    }
}

/// Makes the PowerPC side of the calling process: its `struct TaskPPC` and its
/// stack. `None` when there is no memory for them.
///
/// The size of the stack is PiStorm's: the 68k's, but at least 512 KiB.
fn create_pair<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Option<PpcTask> {
    let task = ctx.current_task;
    let size_68k = ctx
        .mem
        .read_u32(task + TC_SPUPPER)
        .wrapping_sub(ctx.mem.read_u32(task + TC_SPLOWER));
    let mut name = program_name(ctx.mem, task);
    name.extend(b"_PPC");

    let task_ppc = alloc_aligned_block(
        ctx,
        TASK_NAME_OFFSET + name.len() as u32 + 1,
        MEMF_PUBLIC | MEMF_CLEAR,
        32,
    )?;
    let Some(stack) = create_stack(ctx, task_ppc, size_68k | 0x8_0000) else {
        free_aligned_block(ctx, task_ppc);
        return None;
    };

    let id = ctx.ppc.last_id + 1;
    ctx.ppc.last_id = id;
    let base = ctx.ppc.base;
    let mem = &mut *ctx.mem;
    let name_addr = task_ppc + TASK_NAME_OFFSET;
    write_c_string(mem, name_addr, &name);
    mem.write_u8(task_ppc + LN_TYPE, NT_PPCTASK);
    mem.write_u32(task_ppc + LN_NAME, name_addr);
    mem.write_u8(task_ppc + TC_STATE, TS_RUN);
    let allocated = mem.read_u32(task + TC_SIGALLOC);
    mem.write_u32(task_ppc + TC_SIGALLOC, allocated);
    mem.write_u32(task_ppc + task_ppc::POWERPCBASE, base);
    mem.write_u32(task_ppc + task_ppc::ID, id);
    let node = task_ppc + TASK_PTR_OFFSET;
    mem.write_u32(task_ppc + task_ppc::TASKPTR, node);
    mem.write_u32(node + LN_NAME, name_addr);
    mem.write_u32(node + TPTR_TASK, task_ppc);
    add_tail_impl(mem, ctx.ppc.task_list, node);

    let mut cpu = Ppc::default();
    cpu.set_stubs(ctx.ppc.stubs.clone());
    cpu.state.pvr = ctx.ppc.personality.pvr;
    Some(PpcTask {
        cpu,
        frames: Vec::new(),
        task_ppc,
        stacks: vec![stack],
        unused: Vec::new(),
    })
}

/// Allocates a PowerPC stack of `size` bytes and makes it `task_ppc`'s.
fn create_stack<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    task_ppc: u32,
    size: u32,
) -> Option<Stack> {
    let size = size.checked_next_multiple_of(128)?;
    let block_size = size.checked_add(2048)?;
    let start = alloc_aligned_block(ctx, block_size, MEMF_PUBLIC, 32)?;
    let end = start + block_size;
    // The outermost frame has none before it.
    ctx.mem.write_u32(end - FRAME_ALIGN, 0);
    let stack = Stack {
        block: start..end,
        size,
    };
    show_stack(ctx.mem, task_ppc, &stack);
    Some(stack)
}

/// Puts `stack` into `task_ppc`'s fields.
fn show_stack(mem: &mut dyn AddressSpace, task_ppc: u32, stack: &Stack) {
    mem.write_u32(task_ppc + TC_SPLOWER, stack.block.start);
    mem.write_u32(task_ppc + TC_SPUPPER, stack.block.end);
    mem.write_u32(task_ppc + task_ppc::STACKSIZE, stack.size);
    mem.write_u32(task_ppc + task_ppc::STACKMEM, stack.block.start);
}

/// Frees the stacks that calls now over have left behind.
fn free_unused_stacks<C: Cpu>(ctx: &mut HandlerContext<'_, C>, task: u32) {
    let pair = ctx.ppc.pair(task);
    let unused = std::mem::take(&mut pair.unused);
    if unused.is_empty() {
        return;
    }
    let stack = pair.stacks.last().expect("made with one");
    show_stack(ctx.mem, pair.task_ppc, stack);
    for stack in unused {
        free_aligned_block(ctx, stack.block.start);
    }
}

/// Forgets the PowerPC side of `task`, which has ended, and frees its memory:
/// "Since V14, all the memory allocated by a task during its activity is freed
/// at task removal" (the WarpOS guide).
pub(crate) fn end_task<C: Cpu>(ctx: &mut HandlerContext<'_, C>, task: u32) {
    if let Some(pair) = ctx.ppc.tasks.remove(&task) {
        functions::free_all(ctx, task);
        for stack in pair.stacks.into_iter().chain(pair.unused) {
            free_aligned_block(ctx, stack.block.start);
        }
        ctx.ppc.ended.push(pair.task_ppc);
        // It may have the list locked itself.
        while unlock_task_list(ctx, task).is_ok() {}
        forget_ended(ctx);
    }
}

/// `UnLockTaskList` for `task`; the error is who has it locked.
fn unlock_task_list<C: Cpu>(ctx: &mut HandlerContext<'_, C>, task: u32) -> Result<(), u32> {
    let lock = ctx.ppc.task_list_lock;
    release_and_hand_over(ctx.mem, ctx.heap, ctx.tasks, lock, task)?;
    forget_ended(ctx);
    Ok(())
}

/// Takes the tasks that have ended off the list, unless it is locked: "no
/// resources of removed tasks are freed between LockTaskList and
/// UnLockTaskList" (autodoc).
fn forget_ended<C: Cpu>(ctx: &mut HandlerContext<'_, C>) {
    if !is_free(ctx.mem, ctx.ppc.task_list_lock) {
        return;
    }
    for task_ppc in std::mem::take(&mut ctx.ppc.ended) {
        remove_impl(ctx.mem, task_ppc + TASK_PTR_OFFSET);
        free_aligned_block(ctx, task_ppc);
    }
}

/// Runs the software interrupts that wait (issue #463) for a task in PowerPC
/// code: a real machine's 68k would, whatever the PowerPC does. Their handlers
/// are 68k code, on the stack of the side that waits in `RunPPC`, whose
/// registers they leave as they were.
pub(crate) fn run_softints<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    let number = ctx.continuations.last_number() + 1;
    let task = ctx.current_task;
    // Where the last one's `rts` in the run loop goes "back" to. The 68k
    // doesn't run from there: it is what `pc` was.
    let sp = ctx.cpu.address_register(AddressRegister(7)).wrapping_sub(4);
    ctx.mem.write_u32(sp, ctx.cpu.pc());
    ctx.cpu.set_address_register(AddressRegister(7), sp);
    ctx.ppc.pair(task).frames.push(Frame::SoftInts { number });
    crate::execint::run_pending_softints(ctx)?;
    // The `rts` at the end of a library call, which starts the first.
    let sp = ctx.cpu.address_register(AddressRegister(7));
    let entry = ctx.mem.read_u32(sp);
    ctx.cpu
        .set_address_register(AddressRegister(7), sp.wrapping_add(4));
    ctx.cpu.set_pc(entry);
    Ok(())
}

/// `RunPPC` (LVO -30: `A0` = `struct PowerPC`). `D0` = `PPERR_SUCCESS` once
/// the PowerPC code has returned, which [`end_run_ppc`] sees to: this only
/// starts it. "Runs a PowerPC function. A mirror PPC process is created."
///
/// `PPERR_MISCERR` if the caller is no process or there is no memory for the
/// PowerPC side: PiStorm's answers, the autodoc has nothing on either.
pub(crate) fn run_ppc_handler<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    const LVO: i32 = -30;
    let task = ctx.current_task;
    let args = ctx.cpu.address_register(AddressRegister(0));
    let field = |mem: &C::Memory, offset| mem.read_u32(args.wrapping_add(offset));
    let flags = field(ctx.mem, pp::FLAGS);
    let fail = |message: &str| Err(failed("RunPPC", LVO, message.to_string()));
    if flags & pp::ASYNC != 0 {
        return fail("volamos can't run PowerPC code asynchronously (PPF_ASYNC) yet");
    }
    if flags & pp::THROW != 0 {
        return fail("volamos can't raise a PowerPC exception (PPF_THROW) yet");
    }
    if ctx.cpu.clock_hz().is_some() {
        return fail("--clock-mhz can't count the cycles of PowerPC code");
    }
    if ctx.cpu.sr() & 0x2000 != 0 {
        return fail("called in supervisor mode, where a task can't wait for the PowerPC");
    }

    if ctx.mem.read_u8(task + LN_TYPE) != NT_PROCESS {
        ctx.cpu.set_data_register(DataRegister(0), PPERR_MISCERR);
        return Ok(());
    }
    if !ctx.ppc.tasks.contains_key(&task) {
        // "No new tasks are created" while the list is locked.
        let lock = ctx.ppc.task_list_lock;
        let obtained =
            obtain_or_block(ctx, lock, false, None).map_err(|e| renamed(e, "RunPPC", LVO))?;
        if obtained == Obtained::Blocked {
            return Ok(());
        }
        let pair = create_pair(ctx);
        let unlocked = unlock_task_list(ctx, task);
        debug_assert_eq!(unlocked, Ok(()), "just locked");
        let Some(pair) = pair else {
            ctx.cpu.set_data_register(DataRegister(0), PPERR_MISCERR);
            return Ok(());
        };
        ctx.ppc.tasks.insert(task, pair);
    }
    free_unused_stacks(ctx, task);
    let return_stub = ctx.ppc.stubs.start;
    let pair = ctx.ppc.pair(task);

    // Below the frame of the code that waits in a `Run68K`, if any.
    let outer = pair.cpu.state.clone();
    let caller_frame = match pair.frames.last() {
        Some(_) => outer.gpr[1],
        None => pair.stack_top() - FRAME_ALIGN,
    };
    let from = field(ctx.mem, pp::STACKPTR);
    let mut size = field(ctx.mem, pp::STACKSIZE);
    if from == 0 {
        size = 0;
    }
    if size != 0 && !ctx.mem.is_mapped(from, size) {
        return fail(&format!(
            "PP_STACKPTR ({from:#010x}, {size} bytes) is not all in memory"
        ));
    }
    // The waiting code may have a stack of its own, of unknown size.
    let bottom = pair.stack_at(caller_frame).map_or(0, |s| s.block.start);
    let needed = u64::from(size.max(REGISTER_ARGUMENTS)) + u64::from(LINKAGE_AREA + FRAME_ALIGN);
    if u64::from(caller_frame - bottom) < needed
        || !ctx
            .mem
            .is_mapped(caller_frame - needed as u32, needed as u32)
    {
        return fail(&format!(
            "no room on the PowerPC stack (r1 {caller_frame:#010x}) for {size} bytes of arguments"
        ));
    }
    let frame = (caller_frame - LINKAGE_AREA - size.max(REGISTER_ARGUMENTS)) & !(FRAME_ALIGN - 1);
    ctx.mem.write_u32(frame, caller_frame);
    for i in 0..size {
        let byte = ctx.mem.read_u8(from + i);
        ctx.mem.write_u8(frame + LINKAGE_AREA + i, byte);
    }

    let code = field(ctx.mem, pp::CODE);
    let offset = field(ctx.mem, pp::OFFSET);
    let mut state = PpcState {
        // "if PP_OFFSET is not zero, a PPC library function is executed with
        // PP_CODE containing the library base": through its vector.
        pc: match offset {
            0 => code,
            _ => ctx.mem.read_u32(code.wrapping_add(offset).wrapping_add(2)),
        },
        lr: return_stub,
        pvr: outer.pvr,
        // The task's: `RunPPC` sets no rounding mode.
        fpscr: outer.fpscr,
        ..PpcState::default()
    };
    state.gpr[1] = frame;
    // A small data base, if the code that waits has one.
    state.gpr[13] = outer.gpr[13];
    let linear = flags & pp::LINEAR != 0;
    for index in 0..REGISTER_MAP.len() {
        if let Some(register) = register_for(index, linear) {
            state.gpr[register] = peek_register(ctx.mem, args, index);
        }
    }
    for (index, register) in FP_REGISTERS.enumerate() {
        state.fpr[register] = peek_fp_register(ctx.mem, args, index);
    }
    let task_ppc = pair.task_ppc;
    pair.cpu.state = state;
    pair.frames.push(Frame::RunPpc {
        args,
        linear,
        outer: Box::new(outer),
        stacks: pair.stacks.len(),
        number: ctx.continuations.last_number() + 1,
    });
    pass_to_ppc(ctx.mem, task, task_ppc);
    // The 68k side stays as it is, in this call, until the end.
    ctx.continuations.skip_epilogue_once();
    Ok(())
}

/// The code a `RunPPC` started has returned: "All registers are transferred
/// back from PPC after the PPC call is completed", and the call returns.
fn end_run_ppc<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let task = ctx.current_task;
    let pair = ctx.ppc.pair(task);
    // Unless it left one without returning.
    while let Some(Frame::PutCh(_)) = pair.frames.last() {
        pair.frames.pop();
    }
    let Some(Frame::RunPpc {
        args,
        linear,
        outer,
        stacks,
        ..
    }) = pair.frames.pop()
    else {
        unreachable!("PowerPC code runs only in a RunPPC");
    };
    let state = pair.leave_run_ppc(*outer, stacks);
    for index in 0..REGISTER_MAP.len() {
        if let Some(register) = register_for(index, linear) {
            let at = args.wrapping_add(pp::REGS + 4 * index as u32);
            ctx.mem.write_u32(at, state.gpr[register]);
        }
    }
    for (index, register) in FP_REGISTERS.enumerate() {
        write_fp_register(ctx.mem, args, index, state.fpr[register]);
    }
    let task_ppc = pair.task_ppc;
    move_signals(ctx.mem, task_ppc, task);
    free_unused_stacks(ctx, task);
    ctx.cpu.set_data_register(DataRegister(0), PPERR_SUCCESS);

    // The `rts` that `run_ppc_handler` had the run loop leave out.
    let sp = ctx.cpu.address_register(AddressRegister(7));
    let return_addr = ctx.mem.read_u32(sp);
    if let Some(shadow) = ctx.mem.shadow_mut() {
        shadow.check_return(sp, return_addr);
    }
    ctx.cpu
        .set_address_register(AddressRegister(7), sp.wrapping_add(4));
    ctx.cpu.set_pc(return_addr);
    Ok(())
}

/// `Run68K` (LVO -300: `r4` = `struct PowerPC`). `r3` = `PPERR_SUCCESS` once
/// the 68k code has returned. "Runs a 680x0 function or an AMIGA-OS library
/// function."
///
/// It runs on the 68k stack the process has waiting in its `RunPPC`, so a
/// library function sees an ordinary call by the same task.
fn run_68k_handler<C: Cpu + 'static>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let task = ctx.current_task;
    let args = ctx.ppc.state(task).gpr[4];
    let field = |mem: &C::Memory, offset| mem.read_u32(args.wrapping_add(offset));
    let fail = |message: &str| Err(failed("Run68K", FIRST_PPC_LVO, message.to_string()));
    if field(ctx.mem, pp::FLAGS) & pp::ASYNC != 0 {
        return fail("volamos can't run 68k code asynchronously (PPF_ASYNC) yet");
    }

    let parked = capture(ctx.cpu);
    let from = field(ctx.mem, pp::STACKPTR);
    let size = field(ctx.mem, pp::STACKSIZE);
    if from != 0 && size != 0 {
        // "The stack area to be transferred is located at offset 24 from this
        // position."
        let from = from.wrapping_add(LINKAGE_AREA);
        let sp = parked.a[7].wrapping_sub(size) & !3;
        if !ctx.mem.is_mapped(from, size) || sp > parked.a[7] || !ctx.mem.is_mapped(sp, size) {
            return fail(&format!(
                "no room for {size} bytes of stack arguments, or not all of them ({from:#010x}) \
                 are in memory"
            ));
        }
        if let Some(shadow) = ctx.mem.shadow_mut() {
            shadow.update_stack_pointer(sp);
        }
        ctx.cpu.set_address_register(AddressRegister(7), sp);
        for i in 0..size {
            let byte = ctx.mem.read_u8(from + i);
            ctx.mem.write_u8(sp + i, byte);
        }
    }
    for index in 0..15u8 {
        let value = peek_register(ctx.mem, args, usize::from(index));
        match index {
            0..=7 => ctx.cpu.set_data_register(DataRegister(index), value),
            _ => ctx
                .cpu
                .set_address_register(AddressRegister(index - 8), value),
        }
    }
    if ctx.cpu.has_fpu()
        && let Some(mut fpu) = ctx.cpu.fpu_state()
    {
        for index in 0..fpu.fp.len() {
            fpu.set_double(index, peek_fp_register(ctx.mem, args, index));
        }
        ctx.cpu.set_fpu_state(&fpu);
    }
    let entry = field(ctx.mem, pp::CODE).wrapping_add(field(ctx.mem, pp::OFFSET));
    let pair = ctx.ppc.pair(task);
    pair.frames.push(Frame::Run68k {
        args,
        parked: Box::new(parked),
        number: ctx.continuations.last_number() + 1,
    });
    let task_ppc = pair.task_ppc;
    move_signals(ctx.mem, task_ppc, task);
    ctx.continuations
        .trampoline_now(ctx.cpu, ctx.mem, entry, end_run_68k);
    Ok(())
}

/// The code a `Run68K` started has returned: its registers go to the caller's
/// structure, and the waiting `RunPPC` gets its own back.
fn end_run_68k<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let task = ctx.current_task;
    let pair = ctx.ppc.pair(task);
    // `drop_calls_after` has dropped any newer ones.
    let Some(Frame::Run68k { args, parked, .. }) = pair.frames.pop() else {
        unreachable!("a Run68K returns only while it is the newest call");
    };
    pair.cpu.state.gpr[3] = PPERR_SUCCESS;
    let task_ppc = pair.task_ppc;
    for index in 0..15u8 {
        let value = match index {
            0..=7 => ctx.cpu.data_register(DataRegister(index)),
            _ => ctx.cpu.address_register(AddressRegister(index - 8)),
        };
        let at = args.wrapping_add(pp::REGS + 4 * u32::from(index));
        ctx.mem.write_u32(at, value);
    }
    // Without an FPU, the caller's structure keeps its values.
    if ctx.cpu.has_fpu()
        && let Some(fpu) = ctx.cpu.fpu_state()
    {
        for index in 0..fpu.fp.len() {
            write_fp_register(ctx.mem, args, index, fpu.double(index));
        }
    }
    pass_to_ppc(ctx.mem, task, task_ppc);
    restore(ctx.cpu, &parked);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{CpuType, M68kCpu, TRAP_TABLE_END};
    use crate::dispatch::{DOS_LIBRARY_BASE, EXEC_LIBRARY_BASE, Runtime, StartConfig};
    use crate::memory::FlatMemory;

    /// Where the parts of a test's program are.
    const CODE_68K: u32 = TRAP_TABLE_END;
    pub(super) const SECOND_68K: u32 = CODE_68K + 0x400;
    pub(super) const CODE_PPC: u32 = CODE_68K + 0x800;
    pub(super) const SECOND_PPC: u32 = CODE_68K + 0xC00;
    /// `struct PowerPC`s.
    pub(super) const ARGS: u32 = CODE_68K + 0x1000;
    pub(super) const SECOND_ARGS: u32 = CODE_68K + 0x1100;
    pub(super) const THIRD_ARGS: u32 = CODE_68K + 0x1200;
    pub(super) const DATA: u32 = CODE_68K + 0x1400;
    const END: u32 = CODE_68K + 0x2000;

    pub(super) const RTS: u16 = 0x4E75;
    pub(super) const BLR: u32 = 0x4E80_0020;
    const BCTRL: u32 = 0x4E80_0421;

    // --- PowerPC instructions ---

    pub(super) fn d_form(op: u32, rt: u32, ra: u32, imm: i32) -> u32 {
        op << 26 | rt << 21 | ra << 16 | (imm as u32 & 0xFFFF)
    }
    pub(super) fn addi(rd: u32, ra: u32, imm: i32) -> u32 {
        d_form(14, rd, ra, imm)
    }
    pub(super) fn lwz(rd: u32, offset: i32, ra: u32) -> u32 {
        d_form(32, rd, ra, offset)
    }
    pub(super) fn stw(rs: u32, offset: i32, ra: u32) -> u32 {
        d_form(36, rs, ra, offset)
    }
    fn stwu(rs: u32, offset: i32, ra: u32) -> u32 {
        d_form(37, rs, ra, offset)
    }
    pub(super) fn mr(rd: u32, rs: u32) -> u32 {
        31 << 26 | rs << 21 | rd << 16 | rs << 11 | 444 << 1
    }
    fn add(rd: u32, ra: u32, rb: u32) -> u32 {
        31 << 26 | rd << 21 | ra << 16 | rb << 11 | 266 << 1
    }
    fn cmplw(ra: u32, rb: u32) -> u32 {
        31 << 26 | ra << 16 | rb << 11 | 32 << 1
    }
    fn mflr(rd: u32) -> u32 {
        0x7C08_02A6 | rd << 21
    }
    fn mtlr(rs: u32) -> u32 {
        0x7C08_03A6 | rs << 21
    }
    fn mtctr(rs: u32) -> u32 {
        0x7C09_03A6 | rs << 21
    }
    /// `lis`, `ori`.
    pub(super) fn load(rd: u32, value: u32) -> [u32; 2] {
        [
            d_form(15, rd, 0, (value >> 16) as i32),
            d_form(24, rd, rd, value as i32),
        ]
    }
    /// Calls the library function at `lvo`, with the library's base in `r31`.
    pub(super) fn call_ppc(lvo: i32) -> [u32; 4] {
        [mr(3, 31), lwz(0, lvo + 2, 31), mtctr(0), BCTRL]
    }
    /// `Run68K(args)`.
    fn run_68k(args: u32) -> Vec<u32> {
        [&load(4, args)[..], &call_ppc(-300)].concat()
    }
    /// The frame a function that calls others makes, and its end.
    pub(super) const PROLOGUE: fn() -> [u32; 3] = || [mflr(0), stw(0, 8, 1), stwu(1, -64, 1)];
    pub(super) const EPILOGUE: fn() -> [u32; 4] = || [addi(1, 1, 64), lwz(0, 8, 1), mtlr(0), BLR];

    // --- 68k instructions ---

    /// `move.l #value,dN`.
    pub(super) fn set_d(n: u16, value: u32) -> [u16; 3] {
        [0x203C | (n << 9), (value >> 16) as u16, value as u16]
    }
    /// `movea.l #value,aN`.
    pub(super) fn set_a(n: u16, value: u32) -> [u16; 3] {
        [0x207C | (n << 9), (value >> 16) as u16, value as u16]
    }
    /// `jsr lvo(a6)`.
    pub(super) fn call(lvo: i32) -> [u16; 2] {
        [0x4EAE, lvo as u16]
    }
    /// `lea args,a0`, `jsr -30(a6)`: `RunPPC`.
    pub(super) fn run_ppc(args: u32) -> Vec<u16> {
        [&set_a(0, args)[..], &call(-30)].concat()
    }
    /// `move.l aN,addr` for `a6`, `move.l d0,addr`.
    pub(super) fn store_a6(addr: u32) -> [u16; 3] {
        [0x23CE, (addr >> 16) as u16, addr as u16]
    }
    pub(super) fn store_d0(addr: u32) -> [u16; 3] {
        [0x23C0, (addr >> 16) as u16, addr as u16]
    }
    /// `movem.l d2-d7/a2-a5,addr`.
    pub(super) fn store_saved(addr: u32) -> [u16; 4] {
        [0x48F9, 0x3CFC, (addr >> 16) as u16, addr as u16]
    }

    pub(super) fn words_68k(mem: &mut FlatMemory, at: u32, words: &[u16]) {
        for (addr, &word) in (at..).step_by(2).zip(words) {
            mem.write_u16(addr, word);
        }
    }
    pub(super) fn longs(mem: &mut FlatMemory, at: u32, longs: &[u32]) {
        for (addr, &long) in (at..).step_by(4).zip(longs) {
            mem.write_u32(addr, long);
        }
    }

    /// Opens the library, leaves its base in `a6` and in `r31`'s place of all
    /// three argument structures, and runs `words`.
    pub(super) fn runtime(words: &[u16], setup: impl FnOnce(&mut FlatMemory)) -> Runtime<M68kCpu> {
        runtime_on(M68kCpu::with_config(CpuType::M68040, false), words, setup)
    }

    fn runtime_on(
        cpu: M68kCpu,
        words: &[u16],
        setup: impl FnOnce(&mut FlatMemory),
    ) -> Runtime<M68kCpu> {
        let mut mem = FlatMemory::new(0x40_0000);
        let name = END - 32;
        write_c_string(&mut mem, name, b"powerpc.library");
        let mut full = vec![0x2C78, 4]; // movea.l 4.w,a6
        full.extend(set_a(1, name));
        full.push(0x700F); // moveq #15,d0
        full.extend(call(-552)); // OpenLibrary
        full.push(0x2C40); // movea.l d0,a6
        for args in [ARGS, SECOND_ARGS, THIRD_ARGS] {
            full.extend(store_a6(args + pp::REGS + 4 * 14));
        }
        full.extend(words);
        assert!(full.len() < 0x200);
        words_68k(&mut mem, CODE_68K, &full);
        setup(&mut mem);
        let mut rt = Runtime::new(
            cpu,
            mem,
            StartConfig {
                entry: CODE_68K,
                load_end: END,
                program_name: "prog".to_string(),
                ..StartConfig::default()
            },
        );
        rt.enable_powerpc(Personality::EMU68).unwrap();
        rt
    }

    pub(super) fn run(rt: &mut Runtime<M68kCpu>) -> u32 {
        rt.run(&mut Vec::new(), None).expect("run should succeed") as u32
    }

    pub(super) fn error(rt: &mut Runtime<M68kCpu>) -> String {
        rt.run(&mut Vec::new(), None).unwrap_err().to_string()
    }

    pub(super) fn reg(rt: &Runtime<M68kCpu>, args: u32, index: u32) -> u32 {
        rt.memory().read_u32(args + pp::REGS + 4 * index)
    }

    /// The test's `d2`-`d7`/`a2`-`a5`, and the code that sets them.
    pub(super) const SAVED: [u32; 10] = [
        0xD2D2_0001,
        0xD3D3_0002,
        0xD4D4_0003,
        0xD5D5_0004,
        0xD6D6_0005,
        0xD7D7_0006,
        0xA2A2_0007,
        0xA3A3_0008,
        0xA4A4_0009,
        0xA5A5_000A,
    ];
    pub(super) fn set_saved() -> Vec<u16> {
        SAVED
            .iter()
            .enumerate()
            .flat_map(|(i, &value)| match i as u16 {
                n @ 0..=5 => set_d(n + 2, value),
                n => set_a(n - 4, value),
            })
            .collect()
    }
    pub(super) fn saved(rt: &Runtime<M68kCpu>, at: u32) -> [u32; 10] {
        std::array::from_fn(|i| rt.memory().read_u32(at + 4 * i as u32))
    }

    #[test]
    fn run_ppc_passes_all_registers_both_ways() {
        // The autodoc's table: 2 and 13 are the base registers.
        let map = [3, 4, 22, 23, 24, 25, 26, 27, 5, 6, 28, 29, 2, 30, 31];
        for linear in [false, true] {
            let mut words = set_saved();
            words.extend(run_ppc(ARGS));
            words.extend(store_saved(DATA));
            words.push(RTS);
            let mut rt = runtime(&words, |mem| {
                let mut code: Vec<u32> = Vec::new();
                for i in 0..15u32 {
                    let register = match i {
                        0..=7 if linear => 3 + i,
                        8 | 9 if linear => continue,
                        _ => map[i as usize],
                    };
                    code.push(addi(register, register, 0x100 + i as i32));
                }
                code.push(BLR);
                longs(mem, CODE_PPC, &code);
                longs(mem, ARGS, &[CODE_PPC, 0, if linear { 2 } else { 0 }, 0, 0]);
                for i in 0..14 {
                    mem.write_u32(ARGS + pp::REGS + 4 * i, 0x1111_1000 * (i + 1));
                }
            });
            assert_eq!(run(&mut rt), PPERR_SUCCESS);
            for i in 0..14 {
                let added = match i {
                    8 | 9 if linear => 0,
                    _ => 0x100 + i,
                };
                assert_eq!(
                    reg(&rt, ARGS, i),
                    0x1111_1000 * (i + 1) + added,
                    "index {i}, linear {linear}"
                );
            }
            assert_eq!(saved(&rt, DATA), SAVED, "the 68k keeps its own registers");
        }
    }

    /// `PP_FREGS`, with `PPF_LINEAR` too, and the rounding mode, which is the
    /// PowerPC task's: a call finds it as the last one left it.
    #[test]
    fn run_ppc_passes_the_floating_point_registers() {
        for flags in [0, pp::LINEAR] {
            let words = [run_ppc(ARGS), run_ppc(SECOND_ARGS), vec![RTS]].concat();
            let mut rt = runtime(&words, |mem| {
                // fadd fN,fN,fN, and mtfsfi 7,1: round toward 0
                let mut code: Vec<u32> = (1..9)
                    .map(|n| 0xFC00_002A | n << 21 | n << 16 | n << 11)
                    .collect();
                code.extend([0xFF80_110C, BLR]);
                longs(mem, CODE_PPC, &code);
                longs(mem, ARGS, &[CODE_PPC, 0, flags]);
                for n in 0..8 {
                    let bits = (f64::from(n) + 0.5).to_bits();
                    write_fp_register(mem, ARGS, n as usize, bits);
                }
                // mffs f1
                longs(mem, SECOND_PPC, &[0xFC20_048E, BLR]);
                longs(mem, SECOND_ARGS, &[SECOND_PPC]);
            });
            assert_eq!(run(&mut rt), PPERR_SUCCESS);
            for n in 0..8 {
                let bits = peek_fp_register(rt.memory(), ARGS, n);
                assert_eq!(f64::from_bits(bits), 2.0 * n as f64 + 1.0, "index {n}");
            }
            assert_eq!(peek_fp_register(rt.memory(), SECOND_ARGS, 0) & 3, 1);
        }
    }

    /// And `Run68K` in the FPU's, if there is one; the 68k code that waits
    /// keeps its own.
    #[test]
    fn run_68k_passes_the_floating_point_registers() {
        for fpu in [true, false] {
            let set = [0xF23C, 0x5100, 5]; // fmove.w #5,fp2
            let get = [0xF200, 0x6100]; // fmove.l fp2,d0
            let words = if fpu {
                [&set[..], &run_ppc(ARGS), &get, &[RTS]].concat()
            } else {
                [run_ppc(ARGS), vec![RTS]].concat()
            };
            let cpu = M68kCpu::with_config(CpuType::M68040, fpu);
            let mut rt = runtime_on(cpu, &words, |mem| {
                let code = [&PROLOGUE()[..], &run_68k(SECOND_ARGS), &EPILOGUE()].concat();
                longs(mem, CODE_PPC, &code);
                longs(mem, ARGS, &[CODE_PPC]);
                let add = [0xF200, 0x1D22]; // fadd.x fp7,fp2
                let words = if fpu {
                    [&add[..], &[RTS]].concat()
                } else {
                    vec![RTS]
                };
                words_68k(mem, SECOND_68K, &words);
                longs(mem, SECOND_ARGS, &[SECOND_68K]);
                for n in 0..8 {
                    write_fp_register(mem, SECOND_ARGS, n, (n as f64).to_bits());
                }
            });
            assert_eq!(run(&mut rt), if fpu { 5 } else { PPERR_SUCCESS });
            for n in 0..8 {
                let expected = if fpu && n == 2 { 9.0 } else { n as f64 };
                let bits = peek_fp_register(rt.memory(), SECOND_ARGS, n);
                assert_eq!(f64::from_bits(bits), expected, "index {n}, FPU {fpu}");
            }
        }
    }

    #[test]
    fn ppc_code_calls_a_68k_library_function() {
        let words = [run_ppc(ARGS), vec![RTS]].concat();
        let mut rt = runtime(&words, |mem| {
            let code = [&PROLOGUE()[..], &run_68k(SECOND_ARGS), &EPILOGUE()].concat();
            longs(mem, CODE_PPC, &code);
            longs(mem, ARGS, &[CODE_PPC]);
            // PutStr
            longs(mem, SECOND_ARGS, &[DOS_LIBRARY_BASE, -948i32 as u32]);
            longs(mem, SECOND_ARGS + pp::REGS, &[0, DATA]);
            longs(mem, SECOND_ARGS + pp::REGS + 4 * 14, &[DOS_LIBRARY_BASE]);
            write_c_string(mem, DATA, b"hello from the PowerPC\n");
        });
        // The program stores its library base where this wants dos's.
        let patch = store_a6(SECOND_ARGS + pp::REGS + 4 * 14);
        let at = (CODE_68K..)
            .step_by(2)
            .find(|&a| (0..3).all(|i| rt.memory().read_u16(a + 2 * i) == patch[i as usize]))
            .unwrap();
        words_68k(rt.memory_mut(), at, &[0x4E71; 3]);
        let mut out = Vec::new();
        let mut calls = Vec::new();
        let code = rt
            .run(
                &mut out,
                Some(&mut |call| calls.push(format!("{}/{}", call.library, call.handler_name))),
            )
            .unwrap();
        assert_eq!(code, 0);
        assert_eq!(out, b"hello from the PowerPC\n");
        assert_eq!(reg(&rt, ARGS, 0), PPERR_SUCCESS, "r3 from Run68K");
        assert!(calls.contains(&"powerpc.library(ppc)/Run68K".to_string()));
    }

    /// Fills `r14`-`r30` with `seed` and up.
    fn fill(seed: i32) -> Vec<u32> {
        (14..31).map(|r| addi(r, 0, seed + r as i32)).collect()
    }
    /// `r3` = the sum of `r14`-`r30`.
    fn sum() -> Vec<u32> {
        std::iter::once(addi(3, 0, 0))
            .chain((14..31).map(|r| add(3, 3, r)))
            .collect()
    }
    fn filled_sum(seed: u32) -> u32 {
        (14..31).map(|r| seed + r).sum()
    }

    /// Gate A of issue #709: `RunPPC`, in it `Run68K`, in that `RunPPC`.
    #[test]
    fn a_run_ppc_inside_a_run_68k_leaves_every_context_intact() {
        let words = [
            set_saved(),
            run_ppc(ARGS),
            store_saved(DATA).to_vec(),
            vec![RTS],
        ]
        .concat();
        let mut rt = runtime(&words, |mem| {
            let outer = [
                &PROLOGUE()[..],
                &fill(0x1000),
                &[stw(1, 0x40, 2)],
                &run_68k(SECOND_ARGS),
                &[stw(1, 0x44, 2)],
                &sum(),
                &EPILOGUE(),
            ]
            .concat();
            longs(mem, CODE_PPC, &outer);
            longs(mem, ARGS, &[CODE_PPC]);
            mem.write_u32(ARGS + pp::REGS + 4 * 12, DATA); // r2

            // The 68k code in between.
            let between = [
                set_d(2, 1).to_vec(),
                set_a(2, 2).to_vec(),
                run_ppc(THIRD_ARGS),
                store_saved(DATA + 0x80).to_vec(),
                vec![0x5280, RTS], // addq.l #1,d0
            ]
            .concat();
            words_68k(mem, SECOND_68K, &between);
            longs(mem, SECOND_ARGS, &[SECOND_68K]);

            let inner = [&fill(0x2000)[..], &[stw(1, 0x48, 2)], &sum(), &[BLR]].concat();
            longs(mem, SECOND_PPC, &inner);
            longs(mem, THIRD_ARGS, &[SECOND_PPC]);
            mem.write_u32(THIRD_ARGS + pp::REGS + 4 * 12, DATA);
        });
        assert_eq!(run(&mut rt), PPERR_SUCCESS);
        assert_eq!(reg(&rt, ARGS, 0), filled_sum(0x1000));
        assert_eq!(reg(&rt, THIRD_ARGS, 0), filled_sum(0x2000));
        assert_eq!(reg(&rt, SECOND_ARGS, 0), PPERR_SUCCESS + 1, "d0 of the 68k");
        assert_eq!(saved(&rt, DATA), SAVED);
        assert_eq!(saved(&rt, DATA + 0x80)[0], 1);
        let sp = |at| rt.memory().read_u32(DATA + at);
        assert_eq!(sp(0x40), sp(0x44));
        assert!(sp(0x48) < sp(0x40), "the inner code's frame is below");
        assert!(!rt_runs(&rt));
    }

    fn rt_runs(rt: &Runtime<M68kCpu>) -> bool {
        rt.powerpc().any_running()
    }

    /// Two processes that take turns only if each is stopped while it spins:
    /// `mine` goes up when `other`'s has caught up.
    const ROUNDS: u32 = 3;

    fn take_turns_ppc(seed: i32, mine: u32, other: u32) -> Vec<u32> {
        let mut code = fill(seed);
        code.extend(load(7, mine));
        code.extend(load(8, other));
        code.extend([addi(9, 0, ROUNDS as i32), mtctr(9), addi(9, 0, 0)]);
        // next: r9 += 1; *mine = r9
        code.extend([addi(9, 9, 1), stw(9, 0, 7)]);
        // wait: while *other < r9
        code.extend([lwz(10, 0, 8), cmplw(10, 9), 0x4180_FFF8]);
        code.push(0x4200_0000 | (-20i32 as u32 & 0xFFFC)); // bdnz next
        code.extend(sum());
        code.push(BLR);
        code
    }

    /// The same for the 68k, in `d2` with `d3`-`d7` as they were.
    fn take_turns_68k(mine: u32, other: u32) -> Vec<u16> {
        let mut words = set_saved();
        words.extend([0x7400]); // moveq #0,d2
        // next: addq.l #1,d2; move.l d2,mine
        words.extend([0x5282, 0x23C2, (mine >> 16) as u16, mine as u16]);
        // wait: cmp.l other,d2; bhi.s wait
        words.extend([0xB4B9, (other >> 16) as u16, other as u16, 0x62F8]);
        // cmpi.l #ROUNDS,d2; bcs.s next
        words.extend([0x0C82, 0, ROUNDS as u16, 0x65E8]);
        words.extend(store_saved(DATA + 0x80));
        words
    }

    /// Runs one of those beside PowerPC code: both finish, with their
    /// registers.
    fn beside_another_process(second: Vec<u16>, second_ppc: &[u32]) -> Runtime<M68kCpu> {
        const FIRST: u32 = DATA + 0x100;
        const SECOND: u32 = DATA + 0x104;
        const DONE: u32 = DATA + 0x108;
        let tags = DATA + 0x200;
        let mut words = vec![0x2F0E]; // move.l a6,-(sp)
        words.extend(set_a(6, DOS_LIBRARY_BASE));
        words.extend(set_d(1, tags));
        words.extend(call(-498)); // CreateNewProc
        words.push(0x2C5F); // movea.l (sp)+,a6
        words.extend(set_saved());
        words.extend(run_ppc(ARGS));
        words.extend(store_saved(DATA));
        // wait: tst.l DONE; beq.s wait
        words.extend([0x4AB9, (DONE >> 16) as u16, DONE as u16, 0x67F8]);
        // Delay(2), for the other to end.
        words.extend(set_a(6, DOS_LIBRARY_BASE));
        words.extend(set_d(1, 2));
        words.extend(call(-198));
        words.push(RTS);
        let mut rt = runtime(&words, |mem| {
            longs(mem, CODE_PPC, &take_turns_ppc(0x1000, FIRST, SECOND));
            longs(mem, ARGS, &[CODE_PPC]);
            longs(mem, SECOND_PPC, second_ppc);
            longs(mem, SECOND_ARGS, &[SECOND_PPC]);
            let mut second = second;
            second.extend(set_d(0, 1));
            second.extend(store_d0(DONE));
            second.push(RTS);
            words_68k(mem, SECOND_68K, &second);
            longs(mem, tags, &[0x8000_03EB, SECOND_68K, 0, 0]); // NP_Entry
        });
        run(&mut rt);
        assert_eq!(reg(&rt, ARGS, 0), filled_sum(0x1000));
        assert_eq!(saved(&rt, DATA), SAVED);
        for counter in [FIRST, SECOND] {
            assert_eq!(rt.memory().read_u32(counter), ROUNDS);
        }
        rt
    }

    /// Gate A of issue #709: PowerPC code is preempted by a 68k task and the
    /// other way round, and neither loses a register.
    #[test]
    fn ppc_code_and_a_68k_process_preempt_each_other() {
        let second = take_turns_68k(DATA + 0x104, DATA + 0x100);
        let rt = beside_another_process(second, &[]);
        assert_eq!(saved(&rt, DATA + 0x80)[1..], SAVED[1..]);
    }

    #[test]
    fn two_processes_in_ppc_code_preempt_each_other() {
        let mut second = vec![0x2C79]; // movea.l the base,a6
        let base = SECOND_ARGS + pp::REGS + 4 * 14;
        second.extend([(base >> 16) as u16, base as u16]);
        second.extend(run_ppc(SECOND_ARGS));
        // It leaves memory behind.
        let code = [
            &PROLOGUE()[..],
            &[addi(4, 0, 100), addi(5, 0, 0), addi(6, 0, 0)],
            &call_ppc(-324), // AllocVecPPC
            &EPILOGUE()[..3],
            &take_turns_ppc(0x2000, DATA + 0x104, DATA + 0x100),
        ]
        .concat();
        let rt = beside_another_process(second, &code);
        assert_eq!(reg(&rt, SECOND_ARGS, 0), filled_sum(0x2000));
        let ppc = rt.powerpc();
        let left: Vec<u32> = ppc.tasks.values().map(|pair| pair.task_ppc).collect();
        assert_eq!(left.len(), 1, "the one that ended took its side along");
        assert!(ppc.blocks.is_empty(), "and its memory");
        let mem = rt.memory();
        let node = mem.read_u32(ppc.task_list);
        assert_eq!(mem.read_u32(node + TPTR_TASK), left[0]);
        assert_eq!(mem.read_u32(mem.read_u32(node)), 0, "the only one listed");
    }

    /// Gate D of issue #709: PowerPC code that waits lets a 68k task run, which
    /// wakes it, and goes on from the call with the registers of both sides.
    /// By the real function and by the mirror of exec's `Wait`.
    #[test]
    fn ppc_code_that_blocks_goes_on_when_a_68k_task_wakes_it() {
        const MASK: u32 = 1 << 20;
        const SELF: u32 = DATA + 0x100;
        const ORDER: u32 = DATA + 0x110;
        let tags = DATA + 0x200;
        let this_task = EXEC_LIBRARY_BASE + crate::dispatch::EXEC_BASE_THISTASK_OFFSET;
        let wait = crate::exectask::wait_handler::<M68kCpu>;
        for function in [
            functions::function("WaitPPC").unwrap(),
            // `Wait` has one argument; the others are for registers that `RunPPC`'s
            // caller must get back.
            functions::Function::Mirror(
                wait,
                &[
                    crate::lvos::ArgReg::D(DataRegister(0)),
                    crate::lvos::ArgReg::D(DataRegister(2)),
                    crate::lvos::ArgReg::A(AddressRegister(2)),
                ],
            ),
        ] {
            let words = [
                // move.l ThisTask,SELF
                &[0x23F9, (this_task >> 16) as u16, this_task as u16][..],
                &[(SELF >> 16) as u16, SELF as u16],
                &[0x2F0E], // move.l a6,-(sp)
                &set_a(6, DOS_LIBRARY_BASE),
                &set_d(1, tags),
                &call(-498), // CreateNewProc
                &[0x2C5F],   // movea.l (sp)+,a6
                &set_saved(),
                &run_ppc(ARGS),
                &store_saved(DATA),
                &store_d0(DATA + 0x40),
                &set_a(6, DOS_LIBRARY_BASE),
                &set_d(1, 2),
                &call(-198), // Delay, for the other to end
                &[RTS],
            ]
            .concat();
            let mut rt = runtime(&words, |mem| {
                let twice: Vec<u32> = (0..2)
                    .flat_map(|round| {
                        [
                            &load(4, MASK)[..],
                            &load(10, 0x1234_5678),
                            &call_ppc(-492), // WaitPPC
                            // What it says, and its arguments afterwards.
                            &load(9, DATA + 0x80 + 16 * round),
                            &[stw(3, 0, 9), stw(4, 4, 9), stw(10, 8, 9)],
                            // What the other has written by then.
                            &load(8, ORDER),
                            &[lwz(8, 0, 8), stw(8, 12, 9)],
                        ]
                        .concat()
                    })
                    .collect();
                let code = [&PROLOGUE()[..], &fill(0x1000), &twice, &sum(), &EPILOGUE()].concat();
                longs(mem, CODE_PPC, &code);
                longs(mem, ARGS, &[CODE_PPC]);

                // Other registers, then Signal(SELF, MASK) twice, with a
                // Delay in between, which is when the first one runs.
                let mut second = Vec::new();
                for n in 2..8 {
                    second.extend(set_d(n, 0xBAD0_BAD0));
                }
                for n in 2..6 {
                    second.extend(set_a(n, 0xBAD0_BAD0));
                }
                for round in 1..3 {
                    second.extend(set_d(0, round));
                    second.extend(store_d0(ORDER));
                    second.extend([0x2279, (SELF >> 16) as u16, SELF as u16]); // movea.l SELF,a1
                    second.extend(set_d(0, MASK));
                    second.extend(set_a(6, EXEC_LIBRARY_BASE));
                    second.extend(call(-324));
                    second.extend(set_a(6, DOS_LIBRARY_BASE));
                    second.extend(set_d(1, 1));
                    second.extend(call(-198));
                }
                second.push(RTS);
                words_68k(mem, SECOND_68K, &second);
                longs(mem, tags, &[0x8000_03EB, SECOND_68K, 0, 0]); // NP_Entry
            });
            let calls = rt.ppc_calls_mut();
            let call = calls.iter_mut().find(|call| call.lvo == -492).unwrap();
            assert_eq!(call.name, "WaitPPC");
            call.handler = Some(function);

            run(&mut rt);
            assert_eq!(reg(&rt, ARGS, 0), filled_sum(0x1000));
            assert_eq!(saved(&rt, DATA), SAVED);
            let mem = rt.memory();
            assert_eq!(mem.read_u32(DATA + 0x40), PPERR_SUCCESS);
            for round in 0..2 {
                let results = [0, 4, 8, 12].map(|i| mem.read_u32(DATA + 0x80 + 16 * round + i));
                assert_eq!(results, [MASK, MASK, 0x1234_5678, round + 1]);
            }
        }
    }

    #[test]
    fn stack_arguments_are_copied_both_ways() {
        let words = [run_ppc(ARGS), vec![RTS]].concat();
        let mut rt = runtime(&words, |mem| {
            // Reads its own three, passes two on from its frame.
            let code = [
                &[lwz(14, 24, 1), lwz(15, 28, 1), lwz(16, 32, 1)][..],
                &PROLOGUE(),
                &[stw(15, 24, 1), stw(16, 28, 1)],
                &load(5, SECOND_ARGS),
                &[stw(1, pp::STACKPTR as i32, 5)],
                &run_68k(SECOND_ARGS),
                &[mr(3, 14)],
                &EPILOGUE(),
            ]
            .concat();
            longs(mem, CODE_PPC, &code);
            longs(mem, ARGS, &[CODE_PPC, 0, 0, DATA, 12]);
            longs(mem, DATA, &[0x1111, 0x2222, 0x3333]);
            // move.l 4(sp),d0; add.l 8(sp),d0; rts
            words_68k(mem, SECOND_68K, &[0x202F, 4, 0xD0AF, 8, RTS]);
            longs(mem, SECOND_ARGS, &[SECOND_68K, 0, 0, 0, 8]);
        });
        assert_eq!(run(&mut rt), 0);
        assert_eq!(reg(&rt, ARGS, 0), 0x1111);
        assert_eq!(reg(&rt, SECOND_ARGS, 0), 0x2222 + 0x3333);
    }

    #[test]
    fn a_pending_signal_goes_with_whoever_runs() {
        const CTRL_C: u32 = 1 << 12;
        // SetSignal(CTRL_C, CTRL_C) first; then RunPPC, SetSignal(0, 0).
        let exec = set_a(6, EXEC_LIBRARY_BASE);
        let words = [
            &[0x2F0E][..],
            &exec,
            &set_d(0, CTRL_C),
            &set_d(1, CTRL_C),
            &call(-306),
            &[0x2C5F],
            &run_ppc(ARGS),
            &exec,
            &set_d(0, 0),
            &set_d(1, 0),
            &call(-306),
            &[RTS],
        ]
        .concat();
        let mut rt = runtime(&words, |mem| {
            // Its own tc_SigRecvd to r22 and r3, before and after a Run68K
            // that reads the 68k's.
            let own = [
                &[addi(4, 0, 0)][..],
                &call_ppc(-348),
                &[lwz(3, TC_SIGRECVD as i32, 3)],
            ]
            .concat();
            let code = [
                &PROLOGUE()[..],
                &own,
                &[mr(22, 3)],
                &run_68k(SECOND_ARGS),
                &own,
                &EPILOGUE(),
            ]
            .concat();
            longs(mem, CODE_PPC, &code);
            longs(mem, ARGS, &[CODE_PPC]);
            let code = [&exec[..], &set_d(0, 0), &set_d(1, 0), &call(-306), &[RTS]].concat();
            words_68k(mem, SECOND_68K, &code);
            longs(mem, SECOND_ARGS, &[SECOND_68K]);
        });
        assert_eq!(run(&mut rt) & CTRL_C, CTRL_C, "back with the 68k");
        for index in [2, 0] {
            assert_eq!(reg(&rt, ARGS, index) & CTRL_C, CTRL_C, "with the PowerPC");
        }
        assert_eq!(reg(&rt, SECOND_ARGS, 0) & CTRL_C, CTRL_C, "in a Run68K");
    }

    #[test]
    fn find_task_ppc_finds_its_own_task_and_others_by_name() {
        // Through PP_OFFSET, so without any PowerPC code: r4 = NULL, then a
        // name, then one that isn't there.
        let mut words = Vec::new();
        for args in [ARGS, SECOND_ARGS, THIRD_ARGS] {
            words.extend(store_a6(args));
            words.extend(run_ppc(args));
        }
        words.extend(call(-90)); // GetPPCState
        words.push(RTS);
        let mut rt = runtime(&words, |mem| {
            for (args, name) in [(ARGS, 0), (SECOND_ARGS, DATA), (THIRD_ARGS, DATA + 5)] {
                mem.write_u32(args + pp::OFFSET, -348i32 as u32);
                mem.write_u32(args + pp::REGS + 4, name);
            }
            write_c_string(mem, DATA, b"prog_PPC");
        });
        assert_eq!(run(&mut rt), 0b011, "installed, and the PowerPC idle");
        let task = reg(&rt, ARGS, 0);
        assert_eq!(reg(&rt, SECOND_ARGS, 0), task);
        assert_eq!(reg(&rt, THIRD_ARGS, 0), 0);
        let mem = rt.memory();
        assert_eq!(mem.read_u8(task + LN_TYPE), NT_PPCTASK);
        let size = mem.read_u32(task + task_ppc::STACKSIZE);
        assert!(size >= 512 * 1024);
        let bounds = mem.read_u32(task + TC_SPUPPER) - mem.read_u32(task + TC_SPLOWER);
        assert!(bounds >= size);
        assert_ne!(mem.read_u32(task + task_ppc::ID), 0);
    }

    #[test]
    fn what_ppc_code_cannot_do_stops_the_program_and_says_where() {
        for (code, flags, expected) in [
            (vec![0], 0, "0x00000000 is not an instruction"),
            // mfmsr r3
            (vec![0x7C60_00A6], 0, "volamos can't run this instruction: "),
            (vec![0x7FE0_0008], 0, "a trap instruction"),
            (vec![0x4400_0002], 0, "a system call"),
            (
                vec![d_form(15, 5, 0, 0x7000), lwz(3, 0, 5)],
                0,
                "it reads from 0x70000000",
            ),
            (call_ppc(-780).to_vec(), 0, "powerpc.library(-780)"),
            (vec![BLR], pp::ASYNC, "PPF_ASYNC"),
            (vec![BLR], pp::THROW, "PPF_THROW"),
        ] {
            let words = [run_ppc(ARGS), vec![RTS]].concat();
            let mut rt = runtime(&words, |mem| {
                longs(mem, CODE_PPC, &code);
                longs(mem, ARGS, &[CODE_PPC, 0, flags]);
            });
            let error = error(&mut rt);
            assert!(error.contains(expected), "{expected}: {error}");
            if flags == 0 {
                // The last instruction, or after the call.
                let at = [CODE_PPC, CODE_PPC + 4, CODE_PPC + 16].map(|a| format!("{a:#010x}"));
                assert!(at.iter().any(|at| error.contains(at)), "{error}");
            }
        }
    }

    #[test]
    fn a_ppc_loop_is_stopped_by_the_run_limits() {
        let words = [run_ppc(ARGS), vec![RTS]].concat();
        let mut rt = runtime(&words, |mem| {
            longs(mem, CODE_PPC, &[0x4800_0000]); // b .
            longs(mem, ARGS, &[CODE_PPC]);
        });
        let limits = RunLimits {
            max_instructions: Some(200_000),
            ..RunLimits::default()
        };
        rt.set_run_limits(limits.clone());
        let error = error(&mut rt);
        assert!(error.contains("after 200000 instructions"), "{error}");
        assert!(error.contains(&format!("{CODE_PPC:#010x}")), "{error}");
        assert!(RunLimits::phase_is_host(
            limits.phase.load(Ordering::Relaxed)
        ));
    }

    #[test]
    fn run_ppc_refuses_when_cycles_are_counted() {
        let words = [run_ppc(ARGS), vec![RTS]].concat();
        let mut cpu = M68kCpu::with_config(CpuType::M68040, false);
        cpu.set_clock_mhz(Some(25.0));
        let mut rt = runtime_on(cpu, &words, |mem| longs(mem, ARGS, &[CODE_PPC]));
        assert!(error(&mut rt).contains("--clock-mhz"));
    }

    /// PowerPC code reads past an `AllocVec32` block: reported, at that
    /// instruction. What the callers leave unset in `PP_REGS` is not.
    #[test]
    fn the_sanitizer_sees_what_ppc_code_reads() {
        let block = ARGS + pp::REGS + 4;
        let words = [
            &set_d(0, 32)[..],
            &set_d(1, 0),
            &call(-54), // AllocVec32
            &store_d0(block),
            &run_ppc(ARGS),
            &[RTS],
        ]
        .concat();
        let mut rt = runtime(&words, |mem| {
            longs(
                mem,
                CODE_PPC,
                &[addi(5, 0, 1), stw(5, 0, 4), lwz(3, 32, 4), BLR],
            );
            longs(mem, ARGS, &[CODE_PPC]);
        });
        rt.memory_mut().enable_sanitizer();
        rt.enable_heap_sanitizer();
        assert_eq!(run(&mut rt), 0);
        let violations = rt.memory().shadow().unwrap().violations();
        assert!(!violations.is_empty());
        for violation in violations.iter() {
            assert_eq!(violation.pc, CODE_PPC + 8, "{violation:?}");
        }
    }

    /// A nested `RunPPC` works on the stack the waiting code has made its own,
    /// below or above the first.
    #[test]
    fn a_nested_run_ppc_uses_the_stack_its_caller_switched_to() {
        for stack in [DATA + 0x800, 0x3F_0000] {
            let words = [run_ppc(ARGS), vec![RTS]].concat();
            let mut rt = runtime(&words, |mem| {
                let code = [
                    &PROLOGUE()[..],
                    &[mr(30, 1)],
                    &load(1, stack),
                    &run_68k(SECOND_ARGS),
                    &[mr(1, 30)],
                    &EPILOGUE(),
                ]
                .concat();
                longs(mem, CODE_PPC, &code);
                longs(mem, ARGS, &[CODE_PPC]);
                words_68k(mem, SECOND_68K, &[run_ppc(THIRD_ARGS), vec![RTS]].concat());
                longs(mem, SECOND_ARGS, &[SECOND_68K]);
                longs(mem, SECOND_PPC, &[mr(3, 1), BLR]);
                longs(mem, THIRD_ARGS, &[SECOND_PPC]);
            });
            assert_eq!(run(&mut rt), PPERR_SUCCESS);
            let inner = reg(&rt, THIRD_ARGS, 0);
            assert!(inner < stack && inner > stack - 0x100, "{inner:#x}");
        }
    }

    /// 68k code in a `Run68K` goes back to where an outer call of the
    /// runtime's returns, as a command does that exits by `pr_ReturnAddr`: the
    /// calls in between are over, and the next `RunPPC` starts afresh.
    #[test]
    fn a_68k_function_that_leaves_by_an_outer_return_ends_the_calls_between() {
        const FORMAT: u32 = DATA;
        const SAVED_SP: u32 = DATA + 0x40;
        const LEFT: u32 = DATA + 0x44;
        let words = [
            &[0x2F0E][..], // move.l a6,-(sp)
            &set_a(0, FORMAT),
            &set_a(2, SECOND_68K),
            &set_a(6, EXEC_LIBRARY_BASE),
            &call(-522), // RawDoFmt, which calls a2 for each character
            &[0x2C5F],   // movea.l (sp)+,a6
            &run_ppc(THIRD_ARGS),
            &[RTS],
        ]
        .concat();
        let mut rt = runtime(&words, |mem| {
            write_c_string(mem, FORMAT, b"ab");
            let base = ARGS + pp::REGS + 4 * 14;
            let hook = [
                &[0x23CF, (SAVED_SP >> 16) as u16, SAVED_SP as u16][..], // move.l sp,
                &[0x2C79, (base >> 16) as u16, base as u16],             // movea.l the base,a6
                &run_ppc(ARGS),
                &[0x7001, RTS], // moveq #1,d0: not reached
            ]
            .concat();
            words_68k(mem, SECOND_68K, &hook);
            let leave = SECOND_68K + 0x100;
            // addq.l #1,LEFT; movea.l SAVED_SP,sp; rts
            let code = [
                0x52B9,
                (LEFT >> 16) as u16,
                LEFT as u16,
                0x2E79,
                (SAVED_SP >> 16) as u16,
                SAVED_SP as u16,
                RTS,
            ];
            words_68k(mem, leave, &code);
            longs(
                mem,
                CODE_PPC,
                // mtfsfi 7,1 first: round toward 0
                &[&[0xFF80_110C], &PROLOGUE()[..], &run_68k(SECOND_ARGS), &[0]].concat(),
            );
            longs(mem, ARGS, &[CODE_PPC]);
            longs(mem, SECOND_ARGS, &[leave]);
            // and mffs f1
            longs(mem, SECOND_PPC, &[mr(3, 1), 0xFC20_048E, BLR]);
            longs(mem, THIRD_ARGS, &[SECOND_PPC]);
        });
        assert_eq!(run(&mut rt), PPERR_SUCCESS);
        assert_eq!(rt.memory().read_u32(LEFT), 3, "once for each, and the NUL");
        let pair = rt.powerpc().tasks.values().next().unwrap();
        assert!(pair.frames.is_empty());
        let sp = reg(&rt, THIRD_ARGS, 0);
        assert!(
            pair.stack_top() - sp <= 128,
            "at the top of the stack again"
        );
        let fpscr = peek_fp_register(rt.memory(), THIRD_ARGS, 0);
        assert_eq!(fpscr & 3, 1, "the rounding mode is the task's");
    }

    /// A process's `tc_Launch` is for its 68k side, which PowerPC code keeps
    /// waiting: it is not called for a switch in or out of that.
    #[test]
    fn the_switch_hooks_are_not_called_in_ppc_code() {
        use crate::exectask::{TC_FLAGS, TC_LAUNCH_OFFSET, TC_SWITCH_OFFSET, TF_LAUNCH, TF_SWITCH};
        let code = take_turns_ppc(0x1000, DATA, DATA + 4);
        let words = [
            &[0x2F0E][..],
            &set_a(6, DOS_LIBRARY_BASE),
            &set_d(1, DATA + 0x200),
            &call(-498), // CreateNewProc
            &[0x2C5F],
            &run_ppc(ARGS),
            &[RTS],
        ]
        .concat();
        let mut rt = runtime(&words, |mem| {
            longs(mem, ARGS, &[CODE_PPC]);
            words_68k(
                mem,
                SECOND_68K,
                &[take_turns_68k(DATA + 4, DATA), vec![RTS]].concat(),
            );
            longs(mem, DATA + 0x200, &[0x8000_03EB, SECOND_68K, 0, 0]);
        });
        // The hooks point at an ILLEGAL. The PowerPC code turns them on, and off
        // at its end: a switch can come before and after it too.
        let task = rt.current_task();
        let mem = rt.memory_mut();
        let flags = |value: u8| {
            let [high, low] = load(12, task + TC_FLAGS);
            // li r11,value; stb r11,0(r12)
            [
                high,
                low,
                d_form(14, 11, 0, value.into()),
                d_form(38, 11, 12, 0),
            ]
        };
        let (&end, code) = code.split_last().unwrap();
        assert_eq!(end, BLR);
        let code = [&flags(TF_SWITCH | TF_LAUNCH)[..], code, &flags(0), &[BLR]].concat();
        longs(mem, CODE_PPC, &code);
        mem.write_u16(DATA + 0x300, 0x4AFC);
        mem.write_u32(task + TC_SWITCH_OFFSET, DATA + 0x300);
        mem.write_u32(task + TC_LAUNCH_OFFSET, DATA + 0x300);
        // If one is called, both processes may wait for each other for good.
        rt.set_run_limits(RunLimits {
            max_instructions: Some(200_000_000),
            ..RunLimits::default()
        });
        run(&mut rt);
        assert_eq!(reg(&rt, ARGS, 0), filled_sum(0x1000));
    }
}
