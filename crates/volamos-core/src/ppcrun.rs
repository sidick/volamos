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
//! procedure `RawDoFmtPPC` calls; for the others, and for PowerPC tasks that
//! belong to no 68k process, see [`tasks`].
//!
//! # Asynchronous calls
//!
//! With `PPF_ASYNC` both sides run at once, so there are two tasks: the
//! PowerPC side becomes one of its own ([`split`]), under the address of its
//! `struct TaskPPC`, beside the process. As soon as the side that made the
//! call waits for it (`WaitForPPC`, `WaitFor68K`), the call is like one made
//! without the flag from the start, and the two are one task again ([`join`]).
//! They are too when the side called is done first.
//!
//! So a call back is no matter: "If an asynchronely called PPC function
//! performs a 68K call, the call is only performed when WaitForPPC is called
//! by the 68K process", and here it blocks until the two are one task, and is
//! then made again ([`wait_for_the_other_side`]). It is the same the other way
//! round.
//!
//! What the PowerPC side is blocked in, if it is, when the process takes it
//! back ([`take_over`]), is a call that is made again too.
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
//! no process, which signals move, and when), PiStorm's library, as [`crate::powerpc`]
//! has it.
//!
//! # Limits
//!
//! - `RunPPC`'s `PPF_THROW` (`Run68K` has none) stops the program and says so.
//! - So does 68k code called by `Run68K` that returns without a `WaitForPPC`
//!   for the asynchronous `RunPPC` it has made. PowerPC code that returns
//!   without a `WaitFor68K` waits for the 68k code instead.
//! - Under `--clock-mhz` PowerPC code takes time too, at the rate of
//!   `--ppc-clock-mhz`: [`volamos_ppc::Timing`] says how many cycles. Library
//!   functions, and the switch from one processor to the other, take none.
//! - The sanitizer doesn't check stacks that PowerPC code has made itself.

use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use checks::Checks;
use volamos_ppc::{Bus, Ppc, PpcState, Stop};

use crate::cpu::{
    AddressRegister, Cpu, DataRegister, LimitKind, RegisterSnapshot, RunLimits, capture, restore,
};
use crate::dispatch::{DispatchError, HandlerContext};
use crate::execlist::{LN_NAME, LN_TYPE, add_tail_impl, init_list_header, remove_impl};
use crate::execmem::{MEMF_CLEAR, MEMF_PUBLIC, alloc_aligned_block, free_aligned_block};
use crate::execsem::{
    Obtained, SIGNAL_SEMAPHORE_SIZE, init_semaphore_impl, is_free, obtain_or_block,
    release_and_hand_over, remove_waiter,
};
use crate::exectask::{
    CLI_COMMAND_NAME_OFFSET, NT_PROCESS, PR_CLI_OFFSET, PendingTimers, TC_SIGALLOC, TC_SIGRECVD,
    TC_SPLOWER, TC_SPUPPER, TC_STATE, TS_RUN, fold_pending_host_break, leave_for_good,
    wait_for_an_event,
};
use crate::guestmem::{addr_from_bptr, read_bstr, read_c_string, write_c_string};
use crate::lvos::powerpc::{FIRST_PPC_LVO, POWERPC_LVOS};
use crate::memory::AddressSpace;
use crate::powerpc::{POWERPC_LIBRARY, Personality};
use crate::taskswitch::TaskScheduler;

mod checks;
pub(crate) mod functions;
mod profile;
pub(crate) mod tasks;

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
    pub const SIZE: u32 = 144;

    /// `PPF_ASYNC`: don't wait for the other side.
    pub const ASYNC: u32 = 1 << 0;
    /// `PPF_LINEAR`: the first eight values are `r3`-`r10`.
    pub const LINEAR: u32 = 1 << 1;
    /// `PPF_THROW`: raise an exception first.
    pub const THROW: u32 = 1 << 2;
}

/// `PPERR_SUCCESS`.
const PPERR_SUCCESS: u32 = 0;
/// `PPERR_ASYNCERR`: "a synchrone PPC call was made after an asynchrone PPC
/// call".
const PPERR_ASYNCERR: u32 = 1;
/// `PPERR_WAITERR`: "WaitForPPC is called after a synchrone PPC call".
const PPERR_WAITERR: u32 = 2;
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
    pub const FLAGS: u32 = 108;
    pub const POWERPCBASE: u32 = 188;
    pub const ID: u32 = 208;
    pub const NICE: u32 = 212;
    /// A message to reply to when the task is gone.
    pub const MESSAGE_RIP: u32 = 238;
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
        /// The caller's `struct PowerPC`. `None`: an asynchronous one that
        /// the PowerPC code hasn't waited for before its end, which it goes
        /// on with after this.
        args: Option<u32>,
        /// The registers the 68k side has waiting in its `RunPPC`.
        parked: Box<RegisterSnapshot>,
        /// The number of its trampoline.
        number: u64,
    },
    /// The PowerPC runs the code of a task that `CreateTaskPPC` made: always
    /// the first, and there until the task ends.
    Task {
        /// Where to go on when it returns.
        exit_code: Option<u32>,
        /// `r2` for that.
        r2: u32,
    },
    /// The PowerPC runs a callback of `SnoopTask`'s.
    Snoop(tasks::SnoopCalls),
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
    /// Under the sanitizer, where `r1` was last: see [`checks`]. `None` before
    /// it has been here.
    tracked: Option<u32>,
}

/// An asynchronous `RunPPC` that no `WaitForPPC` has been made for.
enum AsyncRunPpc {
    /// The two sides are [`split`]. Its [`Frame`] is the newest `RunPpc`.
    Running,
    /// The registers it ended with.
    Done { state: Box<PpcState>, linear: bool },
}

/// An asynchronous `Run68K` that no `WaitFor68K` has been made for.
enum AsyncRun68k {
    /// The two sides are [`split`]. With what its [`Frame`] will have.
    Running {
        parked: Box<RegisterSnapshot>,
        number: u64,
    },
    Done(Registers68k),
}

/// What a `Run68K` returns.
struct Registers68k {
    /// `d0`-`d7`, then `a0`-`a6`.
    integer: [u32; 15],
    /// As doubles. Without an FPU, the caller's structure keeps its values.
    fp: Option<[u64; 8]>,
}

/// Bytes of the 68k stack that a PowerPC side has while it is a task of its
/// own: see [`TaskScheduler::spawn_powerpc`].
const SOFTINT_STACK_SIZE: u32 = 4096;

/// The PowerPC side of a 68k process, from its first `RunPPC` to its end.
struct PpcTask {
    /// The process.
    task_68k: u32,
    /// Its `tp_Id`: no two have the same, ever.
    id: u32,
    /// Whether it is a task that `CreateTaskPPC` made.
    created: bool,
    /// Whether it is about to end, or to be removed.
    ending: bool,
    /// While either is `Running`, the two sides are [`split`]. No more than
    /// one is: the side called can't make a call before the other waits for it.
    run_ppc: Option<AsyncRunPpc>,
    run_68k: Option<AsyncRun68k>,
    /// The block of its [`SOFTINT_STACK_SIZE`], once it has needed one.
    softint_stack: Option<u32>,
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
    /// For the sanitizer.
    calls: checks::Calls,
}

impl PpcTask {
    fn runs(&self) -> bool {
        matches!(
            self.frames.last(),
            Some(Frame::RunPpc { .. } | Frame::Task { .. } | Frame::Snoop(_) | Frame::PutCh(_))
        )
    }

    /// Which of its stacks `sp` is on.
    fn stack_at(&self, sp: u32) -> Option<&Stack> {
        self.stacks
            .iter()
            .find(|stack| (stack.block.start..=stack.block.end).contains(&sp))
    }

    /// `r1` and the stack it is on. Or, if it is on none, the one that it is
    /// not far below, which it may have overflowed.
    fn stack_in_use(&self) -> Option<(u32, Range<u32>)> {
        const FAR: u32 = 0x1_0000;
        let sp = self.cpu.state.gpr[1];
        let below = |stack: &&Stack| {
            let start = stack.block.start;
            (start.saturating_sub(FAR)..start).contains(&sp)
        };
        let stack = self.stack_at(sp).or_else(|| {
            self.stacks
                .iter()
                .filter(below)
                .min_by_key(|s| s.block.start)
        })?;
        Some((sp, stack.block.clone()))
    }

    /// The addresses of the calls that led to the function that is running,
    /// innermost first, without its own to the library.
    ///
    /// All calling conventions keep the address of the caller's frame at `r1`,
    /// and the return address is at a place in that frame which the function's
    /// code tells: see [`CallSite`]. It ends where that doesn't say, rather than
    /// guess: what is in the other places may be from an earlier call.
    fn callers(&self, mem: &dyn AddressSpace, sites: &mut BTreeMap<u32, CallSite>) -> Vec<u32> {
        let mut callers = Vec::new();
        let mut sp = self.cpu.state.gpr[1];
        let mut return_addr = self.cpu.state.lr;
        let Some(end) = self.stack_at(sp).map(|stack| stack.block.end) else {
            return callers;
        };
        let caller_frame = |sp: u32| {
            let frame = mem.is_mapped(sp, 4).then(|| peek_u32(mem, sp))?;
            (frame > sp && frame <= end.saturating_sub(12)).then_some(frame)
        };
        while callers.len() < MAX_CALLERS {
            let known = sites.get(&return_addr).filter(|site| site.holds(mem));
            let site = known.copied().unwrap_or_else(|| {
                let site = CallSite::of(mem, return_addr);
                sites.insert(return_addr, site);
                site
            });
            let Some(mut frame) = caller_frame(sp) else {
                break;
            };
            if site.extra_frame == Some(frame - sp) {
                match caller_frame(frame) {
                    Some(next) => frame = next,
                    None => break,
                }
            }
            let Some(saved_at) = site.saved_at else {
                break;
            };
            return_addr = peek_u32(mem, frame + saved_at);
            // Not one of the runtime's, which the outermost function returns to.
            if !is_return_address(mem, return_addr) {
                break;
            }
            callers.push(return_addr - 4);
            sp = frame;
        }
        callers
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

/// Which of the two calls from one processor to the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SwitchCall {
    RunPpc,
    Run68k,
}

impl SwitchCall {
    /// The function's name.
    pub fn name(self) -> &'static str {
        match self {
            Self::RunPpc => "RunPPC",
            Self::Run68k => "Run68K",
        }
    }
}

/// A place that calls the other processor, and what it runs there.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Switch {
    pub call: SwitchCall,
    /// The address of the instruction that makes the call.
    pub caller: u32,
    /// `PP_CODE` and `PP_OFFSET`: with an offset, a library's base and the
    /// function's.
    pub code: u32,
    pub offset: u32,
    /// The library's name, if it was loaded from disk: it may be gone by the
    /// time of the report, and another at its address.
    pub library: Option<String>,
}

/// How often a [`Switch`] was made.
#[derive(Default)]
pub(crate) struct SwitchCount {
    pub calls: u64,
    /// By the calls that led there, innermost first: see [`PpcTask::callers`].
    /// None for a `RunPPC`, as 68k code has no chain of stack frames. Not more
    /// than [`MAX_PATHS`]: a recursive function can have millions.
    pub paths: BTreeMap<Vec<u32>, u64>,
}

/// What `--ppc-report` counts.
#[derive(Default)]
struct Switches {
    counts: BTreeMap<Switch, SwitchCount>,
    /// By return address.
    sites: BTreeMap<u32, CallSite>,
}

/// The most paths kept for a [`Switch`]: the first ones.
const MAX_PATHS: usize = 256;

/// The most calls [`PpcTask::callers`] goes back.
const MAX_CALLERS: usize = 32;

/// Whether `return_addr` can be one: a branch that sets the link register is
/// in front of it (`bl`, `bcl`, or `bclrl` and `bcctrl`).
fn is_return_address(mem: &dyn AddressSpace, return_addr: u32) -> bool {
    let at = return_addr.wrapping_sub(4);
    if !at.is_multiple_of(4) || !mem.is_mapped(at, 4) {
        return false;
    }
    let insn = peek_u32(mem, at);
    let extended = insn >> 1 & 0x3FF;
    insn & 1 != 0
        && match insn >> 26 {
            16 | 18 => true,
            19 => matches!(extended, 16 | 528),
            _ => false,
        }
}

/// What the code before a return address says about the stack frames there.
#[derive(Clone, Copy)]
struct CallSite {
    /// The size of a frame made for that call alone. gcc does for one to a
    /// WarpOS library, whose convention isn't that of the program:
    ///
    /// ```text
    /// stwu  r1,-320(r1)
    /// mfcr  r12
    /// stw   r12,124(r1)
    /// mflr  r12
    /// stw   r12,128(r1)
    /// mtlr  r31
    /// blrl
    /// ```
    extra_frame: Option<u32>,
    /// Where in its caller's frame the function has saved its return address:
    /// at 4 in gcc's programs (System V's convention), and at 8 in those of
    /// the other compilers and in libraries (PowerOpen's).
    saved_at: Option<u32>,
    /// Instructions that this is from, with their addresses: the call, and
    /// those that save the return address in the two frames. Other code may be
    /// loaded there later.
    seen: [(u32, u32); 5],
}

impl CallSite {
    /// Whether the code is still what this is from. Not known if it said
    /// nothing.
    fn holds(&self, mem: &dyn AddressSpace) -> bool {
        let mut seen = self.seen.iter();
        self.saved_at.is_some()
            && seen.all(|&(at, insn)| mem.is_mapped(at, 4) && peek_u32(mem, at) == insn)
    }

    /// Looks back from `return_addr` for the places that save the link register
    /// on the stack: `mflr rX`, and `stw rX,d(r1)`. The nearest one is the
    /// function's own, or first those of extra frames, which are told from it
    /// by the `mfcr r12` after their `stwu`.
    ///
    /// A function that keeps its return address in another way has no
    /// `saved_at`.
    fn of(mem: &dyn AddressSpace, return_addr: u32) -> Self {
        /// How long a function can be, in bytes.
        const FAR: u32 = 0x1_0000;
        const MFCR_R12: u32 = 0x7D80_0026;
        let call = return_addr.wrapping_sub(4);
        let call = match mem.is_mapped(call, 4) {
            true => (call, peek_u32(mem, call)),
            false => (0, 0),
        };
        let mut site = Self {
            extra_frame: None,
            saved_at: None,
            seen: [call; 5],
        };
        for back in 1..=FAR / 4 {
            let at = return_addr.wrapping_sub(4 * back);
            if !at.is_multiple_of(4) || !mem.is_mapped(at, 4) {
                break;
            }
            let insn = peek_u32(mem, at);
            if insn & !0x03E0_0000 != 0x7C08_02A6 {
                continue;
            }
            if gets_own_address(mem, at) {
                continue;
            }
            let Some(save) = SavedLinkRegister::after(mem, at, return_addr) else {
                break;
            };
            let seen = [(at, insn), (save.at, peek_u32(mem, save.at))];
            if let Some((stwu, size)) = save.frame
                && save.offset < size
                && peek_u32(mem, stwu + 4) == MFCR_R12
            {
                let gone = removes_frame(mem, save.at..return_addr, size);
                if !gone && site.extra_frame.is_none() {
                    site.extra_frame = Some(size);
                    site.seen[1..3].copy_from_slice(&seen);
                }
                continue;
            }
            let size = save.frame.map_or(0, |(_, size)| size);
            site.saved_at = save.offset.checked_sub(size);
            site.saved_at = site.saved_at.filter(|above| matches!(above, 4 | 8));
            site.seen[3..].copy_from_slice(&seen);
            break;
        }
        site
    }
}

/// Whether the `mflr` at `mflr` is for the address of the code itself, which
/// the program finds its data by: there is a call of the next instruction not
/// far before it, `bcl 20,31,$+4` or `bl $+4`.
fn gets_own_address(mem: &dyn AddressSpace, mflr: u32) -> bool {
    /// In instructions: gcc's prologue has others in between.
    const NEAR: u32 = 16;
    let before = (1..=NEAR).map(|back| mflr.wrapping_sub(4 * back));
    before
        .take_while(|&at| mem.is_mapped(at, 4))
        .map(|at| peek_u32(mem, at))
        // The nearest that sets the link register, by `bl`, `bcl` or `bcctrl`,
        // unless another `mflr` has had that already.
        .find(|insn| {
            insn & 1 != 0 && matches!(insn >> 26, 16 | 18 | 19)
                || insn & !0x03E0_0000 == 0x7C08_02A6
        })
        .is_some_and(|insn| matches!(insn, 0x429F_0005 | 0x4800_0005))
}

/// Whether `code` takes a frame of `size` bytes off the stack.
fn removes_frame(mem: &dyn AddressSpace, code: Range<u32>, size: u32) -> bool {
    // `addi r1,r1,size` and `lwz r1,0(r1)`
    let ends = [0x3821_0000 | size & 0xFFFF, 0x8021_0000];
    code.step_by(4).any(|at| ends.contains(&peek_u32(mem, at)))
}

/// Where a function stores what an `mflr` got.
struct SavedLinkRegister {
    /// The address of the `stw rX,offset(r1)`.
    at: u32,
    offset: u32,
    /// The `stwu` that has made a frame before that, if one has, and the size.
    frame: Option<(u32, u32)>,
}

impl SavedLinkRegister {
    /// For the `mflr` at `mflr`, in the code up to `end`.
    fn after(mem: &dyn AddressSpace, mflr: u32, end: u32) -> Option<Self> {
        /// In instructions: a prologue saves other registers in between.
        const NEAR: u32 = 32;
        /// From the `stwu` to an `mflr` after it.
        const NEARER: u32 = 12;
        const BLR: u32 = 0x4E80_0020;
        const BCTR: u32 = 0x4E80_0420;
        let register = peek_u32(mem, mflr) & 0x03E0_0000;
        let at = (mflr + 4..end)
            .step_by(4)
            .take(NEAR as usize)
            .find(|&at| peek_u32(mem, at) & 0xFFFF_0000 == 0x9001_0000 | register)?;
        let mut frame = None;
        let start = mflr.saturating_sub(4 * NEARER);
        for at in (start..at).step_by(4).rev() {
            if !mem.is_mapped(at, 4) {
                break;
            }
            let insn = peek_u32(mem, at);
            // `stwu r1,-size(r1)`
            if insn & 0xFFFF_8000 == 0x9421_8000 {
                frame = Some((at, 0x1_0000 - (insn & 0xFFFF)));
                break;
            }
            // The end of the function before: `blr`, `bctr` or `b`, or a `bl`
            // that doesn't return.
            let ends = matches!(insn, BLR | BCTR) || insn >> 26 == 18 && insn & 1 == 0;
            if ends || at < mflr && is_return_address(mem, at + 4) {
                break;
            }
        }
        Some(Self {
            at,
            offset: peek_u32(mem, at) & 0xFFFF,
            frame,
        })
    }
}

/// Reads without the sanitizer seeing it.
fn peek_u32(mem: &dyn AddressSpace, addr: u32) -> u32 {
    u32::from_be_bytes(std::array::from_fn(|i| {
        mem.peek_u8(addr.wrapping_add(i as u32))
    }))
}

/// Where the `jsr` is that returns to `return_addr`: the four bytes of a
/// `jsr d16(an)`, which is how a library is called, or else the two of a
/// `jsr (an)`.
fn jsr_before(mem: &dyn AddressSpace, return_addr: u32) -> u32 {
    let at = return_addr.wrapping_sub(4);
    let opcode = u16::from_be_bytes([mem.peek_u8(at), mem.peek_u8(at.wrapping_add(1))]);
    match opcode {
        0x4EA8..=0x4EAF => at,
        _ => return_addr.wrapping_sub(2),
    }
}

/// Counts a call that has been made, not one that failed or has to wait first,
/// and has it take its time.
fn count_switch<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    call: SwitchCall,
    caller: u32,
    (code, offset): (u32, u32),
) {
    if let Some(cost) = &mut ctx.ppc.switch_cost {
        cost.count += 1;
        ctx.timers.clock().add_switch_time(cost.each);
    }
    let Some(mut switches) = ctx.ppc.switches.take() else {
        return;
    };
    let callers = match call {
        SwitchCall::RunPpc => Vec::new(),
        SwitchCall::Run68k => {
            let pair = ctx.ppc.pair(ctx.current_task);
            pair.callers(ctx.mem, &mut switches.sites)
        }
    };
    let library = match offset {
        0 => None,
        _ => ctx.registry.loaded_library_of(code).map(str::to_string),
    };
    let switch = Switch {
        call,
        caller,
        code,
        offset,
        library,
    };
    let count = switches.counts.entry(switch).or_default();
    count.calls += 1;
    if count.paths.len() < MAX_PATHS || count.paths.contains_key(&callers) {
        *count.paths.entry(callers).or_default() += 1;
    }
    ctx.ppc.switches = Some(switches);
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
    /// When the time base was 0.
    started: Instant,
    /// How many instructions PowerPC code has executed.
    pub(crate) instructions: u64,
    /// By the address of the task it is part of, the process or, while the two
    /// are [`split`], its own `struct TaskPPC`.
    tasks: BTreeMap<u32, PpcTask>,
    last_id: u32,
    /// The callbacks of `SnoopTask`, the oldest first.
    snoops: Vec<tasks::Snoop>,
    last_snoop: u32,
    /// For `--ppc-report`, how often each place has called the other
    /// processor. `None`: not asked for.
    switches: Option<Switches>,
    /// For `--profile`. `None`: not asked for.
    profile: Option<profile::Profile>,
    /// See [`SwitchCost`]. `None`: not asked for.
    pub(crate) switch_cost: Option<SwitchCost>,
}

/// What `--ppc-switch-cost` charges for the calls from one processor to the
/// other (issue #742).
///
/// On a PowerPC card each is slow: the other processor has to be signalled,
/// and what is in the caches written back. How much is there makes a
/// difference, which one time for all of them leaves out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwitchCost {
    /// There and back, for a `RunPPC` or a `Run68K`.
    pub each: Duration,
    /// How many there have been.
    pub count: u64,
}

impl SwitchCost {
    /// What all of them took.
    pub fn total(&self) -> Duration {
        let each = u64::try_from(self.each.as_nanos()).unwrap_or(u64::MAX);
        Duration::from_nanos(each.saturating_mul(self.count))
    }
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
            instructions: 0,
            tasks: BTreeMap::new(),
            last_id: 0,
            snoops: Vec::new(),
            last_snoop: 0,
            switches: None,
            profile: None,
            switch_cost: None,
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
        now: Instant,
    ) {
        self.started = now;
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

    /// Counts the switches from here on: see [`Self::switches`].
    pub(crate) fn count_switches(&mut self) {
        self.switches.get_or_insert_default();
    }

    /// Each place that has called the other processor, and how often.
    pub(crate) fn switches(&self) -> Option<&BTreeMap<Switch, SwitchCount>> {
        self.switches.as_ref().map(|switches| &switches.counts)
    }

    /// Keeps what the code costs from here on: see [`profile`].
    pub(crate) fn enable_profile(&mut self) {
        self.profile.get_or_insert_default();
    }

    /// What it has cost since then, ending that.
    pub(crate) fn take_profile(&mut self) -> Option<crate::profile::Costs> {
        self.profile.take().map(profile::Profile::finish)
    }

    /// Whether `task` is in PowerPC code.
    pub(crate) fn runs(&self, task: u32) -> bool {
        self.tasks.get(&task).is_some_and(PpcTask::runs)
    }

    /// Whether any process has a PowerPC side.
    pub(crate) fn any_task(&self) -> bool {
        !self.tasks.is_empty()
    }

    /// Whether any PowerPC code can run: it is in that, and waits for nothing.
    pub(crate) fn any_running(&self, scheduler: &TaskScheduler) -> bool {
        let mut tasks = self.tasks.iter();
        tasks.any(|(&task, pair)| pair.runs() && scheduler.can_run(task))
    }

    /// For `--stack-report`: `task`'s `struct TaskPPC`, `r1`, and the PowerPC
    /// stack that is on, or a little below. `None` for one the program has made
    /// itself.
    pub(crate) fn stack_in_use(&self, task: u32) -> Option<(u32, u32, Range<u32>)> {
        let pair = self.tasks.get(&task)?;
        let (sp, block) = pair.stack_in_use()?;
        Some((pair.task_ppc, sp, block))
    }

    /// Whether there is a task that `CreateTaskPPC` made.
    pub(crate) fn any_created(&self) -> bool {
        self.tasks.values().any(|pair| pair.created)
    }

    /// The return address with this index: see [`RETURN_STUBS`].
    fn return_stub(&self, index: u32) -> u32 {
        self.stubs.start + 4 * index
    }

    /// The registers of `task`, whose PowerPC code made the call being
    /// handled.
    fn state(&mut self, task: u32) -> &mut PpcState {
        &mut self.pair(task).cpu.state
    }

    /// The task that the PowerPC side of `task` is part of, if it has one.
    fn powerpc_side(&self, task: u32) -> Option<u32> {
        if self.tasks.contains_key(&task) {
            return Some(task);
        }
        let mut sides = self.tasks.iter();
        sides
            .find(|(_, pair)| pair.task_68k == task)
            .map(|(&side, _)| side)
    }

    /// Who the code that `task` is in is to a semaphore: "PPC semaphores" have
    /// a `struct TaskPPC` as `ss_Owner`.
    pub(crate) fn caller(&self, task: u32) -> u32 {
        match self.tasks.get(&task) {
            Some(pair) if pair.runs() => pair.task_ppc,
            _ => task,
        }
    }

    fn pair(&mut self, task: u32) -> &mut PpcTask {
        self.tasks
            .get_mut(&task)
            .expect("only a task with a PowerPC side calls from there")
    }

    /// The call the runtime made into `task`'s 68k code with this number has
    /// returned. Any between the processors since then that hasn't was left
    /// without returning, and is over.
    pub(crate) fn drop_calls_after(
        &mut self,
        scheduler: &mut TaskScheduler,
        task: u32,
        returned: u64,
    ) {
        let Some(pair) = self.tasks.get_mut(&task) else {
            return;
        };
        let after = |frame: &Frame| match frame {
            Frame::RunPpc { number, .. }
            | Frame::Run68k { number, .. }
            | Frame::PutCh(functions::PutCh { number, .. })
            | Frame::Snoop(tasks::SnoopCalls { number, .. })
            | Frame::SoftInts { number } => *number > returned,
            Frame::Task { .. } => false,
        };
        let mut left = Vec::new();
        while pair.frames.last().is_some_and(after) {
            match pair.frames.pop() {
                Some(Frame::RunPpc { outer, stacks, .. }) => {
                    pair.leave_run_ppc(*outer, stacks);
                }
                frame => left.extend(frame),
            }
        }
        self.left_without_returning(scheduler, left);
    }

    /// The procedures and callbacks that `task`'s PowerPC code has been called
    /// in since the last call between the processors are over: that has
    /// returned, so they were left without returning.
    fn drop_callbacks(&mut self, scheduler: &mut TaskScheduler, task: u32) {
        let frames = &mut self.pair(task).frames;
        let callback = |frame: &Frame| matches!(frame, Frame::PutCh(_) | Frame::Snoop(_));
        let kept = frames.iter().rposition(|frame| !callback(frame));
        let left = frames.split_off(kept.map_or(0, |last| last + 1));
        self.left_without_returning(scheduler, left);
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

    /// `task`'s registers but for the floating-point ones, in lines, with
    /// `locate`'s names for `pc` and `lr`.
    pub(crate) fn describe_registers(
        &self,
        task: u32,
        locate: impl Fn(u32) -> Option<String>,
    ) -> Option<String> {
        use std::fmt::Write as _;
        let state = &self.tasks.get(&task)?.cpu.state;
        let mut text = String::new();
        for (name, address) in [("pc", state.pc), ("lr", state.lr)] {
            let place = locate(address).map_or(String::new(), |place| format!(" ({place})"));
            let _ = writeln!(text, "  {name:<5} {address:08x}{place}");
        }
        let _ = writeln!(
            text,
            "  ctr   {:08x}  cr {:08x}  xer {:08x}  fpscr {:08x}",
            state.ctr, state.cr, state.xer, state.fpscr
        );
        for (row, values) in state.gpr.chunks(8).enumerate() {
            let first = format!("r{}", 8 * row);
            let values: Vec<_> = values.iter().map(|value| format!("{value:08x}")).collect();
            let _ = writeln!(text, "  {first:<5} {}", values.join(" "));
        }
        Some(text)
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

    /// `r4` to `r7` of `task`: no function has more arguments.
    pub(crate) fn arguments(&mut self, task: u32) -> [u32; 4] {
        let gpr = &self.state(task).gpr;
        std::array::from_fn(|n| gpr[4 + n])
    }

    /// `r3` of `task`: a function's result, once it is done.
    pub(crate) fn result(&mut self, task: u32) -> u32 {
        self.state(task).gpr[3]
    }
}

/// The functions called from PowerPC code, in the order of their addresses.
fn ppc_functions() -> impl Iterator<Item = &'static crate::lvos::LvoEntry> {
    POWERPC_LVOS.iter().filter(|e| e.lvo <= FIRST_PPC_LVO)
}

/// How many of the addresses are return addresses: see the module doc. These
/// are their indexes.
const RETURN_STUBS: u32 = 5;
const RETURN_FROM_RUN_PPC: u32 = 0;
const RETURN_FROM_PUT_CH: u32 = 1;
const RETURN_FROM_TASK: u32 = 2;
/// No code returns there: a task that is to end goes there.
const END_OF_TASK: u32 = 3;
const RETURN_FROM_SNOOP: u32 = 4;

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
        // Asked for first: the handler may end the task.
        let (caller, _) = ctx.ppc.location(ctx.current_task);
        let done = match self.handler {
            Some(function) => function.call(ctx, self.name, self.lvo),
            None => Err(failed(
                self.name,
                self.lvo,
                "volamos doesn't have this function yet".to_string(),
            )),
        };
        match done {
            // The addresses that aren't functions have no caller.
            Err(DispatchError::HandlerFailed {
                library,
                lvo,
                handler_name,
                message,
            }) if self.lvo != 0 => Err(DispatchError::HandlerFailed {
                library,
                lvo,
                handler_name,
                message: format!("called from PowerPC code at {caller:#010x}: {message}"),
            }),
            done => done,
        }
    }
}

/// What to do at each of [`PpcRuntime`]'s addresses, in order.
pub(crate) fn ppc_calls<C: Cpu + 'static>() -> Vec<PpcCall<C>> {
    let return_stubs: [(_, PpcHandler<C>); RETURN_STUBS as usize] = [
        ("<end of RunPPC>", end_run_ppc::<C>),
        ("<end of PutChProc>", functions::end_put_ch::<C>),
        ("<end of CreateTaskPPC>", tasks::end_task_code::<C>),
        ("<DeleteTaskPPC>", tasks::finish_task::<C>),
        ("<end of SnoopTask>", tasks::end_snoop::<C>),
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

/// When [`run_slice`] is to return. The two clocks are the same without
/// `--clock-mhz`.
pub(crate) enum SliceDeadline {
    /// On the run's clock ([`crate::runclock`]): a task's turn ends.
    Run(Instant),
    /// On the host's, whatever the run's is: a debugger looks after its
    /// connection.
    Host(Instant),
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
    deadline: Option<SliceDeadline>,
    limits: &RunLimits,
) -> SliceEnd {
    let started = ppc.started;
    let mut ran = 0;
    let stubs = ppc.stubs.clone();
    let mut profile = ppc.profile.take();
    let pair = ppc.pair(task);
    let place = profile.as_ref().map(|_| profile::Place {
        task: pair.id,
        depth: pair.frames.len(),
        stacks: pair.stacks.iter().map(|s| s.block.clone()).collect(),
        stubs: stubs.clone(),
    });
    let (cpu, mut checks) = Checks::of(pair);
    // Something else may have run since, and written there. `lwarx` promises
    // nothing about how long a reservation lasts.
    cpu.state.reservation = None;
    // See `RunLimits::phase`: odd while guest code runs.
    limits.phase.fetch_add(1, Ordering::Relaxed);
    let end = loop {
        if deadline.as_ref().is_some_and(|deadline| match deadline {
            SliceDeadline::Run(at) => timers.now() >= *at,
            SliceDeadline::Host(at) => Instant::now() >= *at,
        }) {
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
        let (stop, executed) = {
            let profile = profile.as_mut().zip(place.as_ref());
            let profile = profile.map(|(profile, place)| Profiling { profile, place });
            run_instructions(cpu, &mut checks, profile, mem, timers, started, count)
        };
        limits.used.fetch_add(executed, Ordering::Relaxed);
        ran += executed;
        let pc = cpu.state.pc;
        let reason = match stop {
            Stop::Limit => continue,
            Stop::Stub => break SliceEnd::Call(((pc - stubs.start) / 4) as usize),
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
            Stop::Privileged(op, insn) => {
                format!(
                    "an instruction for supervisor mode, {op:?} ({:#010x}), in user mode",
                    insn.0
                )
            }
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
    ppc.instructions += ran;
    ppc.profile = profile;
    end
}

/// Who [`run_instructions`] tells what it has run.
struct Profiling<'a> {
    profile: &'a mut profile::Profile,
    place: &'a profile::Place,
}

/// [`Ppc::run`] on guest memory. Under the sanitizer, one instruction at a
/// time, so that what it finds is reported at the right one, with the
/// [`checks`]. So too for a profile.
fn run_instructions<M: AddressSpace>(
    cpu: &mut Ppc,
    checks: &mut Checks<'_>,
    mut profiling: Option<Profiling<'_>>,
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
        cycles: 0,
    };
    if !sanitized && profiling.is_none() {
        return cpu.run(&mut bus, count);
    }
    for executed in 0..count {
        if let Some(shadow) = bus.mem.shadow_mut() {
            shadow.set_current_pc(cpu.state.pc);
        }
        let seen = sanitized.then(|| checks.before(bus.mem, &cpu.state));
        let mut instruction = profiling.as_ref().map(|_| profile::Executed {
            pc: cpu.state.pc,
            insn: bus.fetch(cpu.state.pc).unwrap_or(0),
            lr: cpu.state.lr,
            sp: cpu.state.gpr[1],
            cycles: 0,
            next_pc: 0,
        });
        bus.cycles = 0;
        let (stop, n) = cpu.run(&mut bus, 1);
        if n != 0
            && let (Some(to), Some(instruction)) = (&mut profiling, &mut instruction)
        {
            instruction.cycles = bus.cycles;
            instruction.next_pc = cpu.state.pc;
            to.profile.executed(to.place, instruction);
        }
        match (stop, n) {
            (Stop::Limit, _) => {
                if let Some(seen) = seen {
                    checks.after(bus.mem, &seen, cpu.state.pc);
                }
            }
            // `n`: a call the instruction made is reported with it.
            (stop, n) => {
                if n != 0
                    && matches!(stop, Stop::Stub)
                    && let Some(seen) = seen
                {
                    checks.after_to_stub(bus.mem, &seen, &cpu.state);
                }
                return (stop, executed + n);
            }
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
    /// Those that have gone by, if they are counted.
    cycles: u64,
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

    fn elapsed(&mut self, cycles: u64) {
        self.cycles += cycles;
        self.timers.clock().add_powerpc_cycles(cycles);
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
    peek_u32(mem, at)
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
    let (task_ppc, stack) = allocate_side(ctx, &name, size_68k | 0x8_0000)?;
    Some(make_side(ctx, task, task_ppc, stack))
}

/// Allocates a `struct TaskPPC`, with this name, and its stack.
fn allocate_side<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    name: &[u8],
    stack_size: u32,
) -> Option<(u32, Stack)> {
    let task_ppc = alloc_aligned_block(
        ctx,
        TASK_NAME_OFFSET + name.len() as u32 + 1,
        MEMF_PUBLIC | MEMF_CLEAR,
        32,
    )?;
    let Some(stack) = create_stack(ctx, task_ppc, stack_size) else {
        free_aligned_block(ctx, task_ppc);
        return None;
    };
    write_c_string(ctx.mem, task_ppc + TASK_NAME_OFFSET, name);
    Some((task_ppc, stack))
}

/// Makes what [`allocate_side`] has allocated the PowerPC side of the process
/// `task`.
fn make_side<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    task: u32,
    task_ppc: u32,
    stack: Stack,
) -> PpcTask {
    let id = ctx.ppc.last_id + 1;
    ctx.ppc.last_id = id;
    let base = ctx.ppc.base;
    let mem = &mut *ctx.mem;
    let name_addr = task_ppc + TASK_NAME_OFFSET;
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

    ctx.tasks.set_runs_as(task_ppc, task);
    let mut cpu = Ppc::default();
    if ctx.timers.clock().powerpc_hz().is_some() {
        cpu.timing = Some(Box::default());
    }
    cpu.set_stubs(ctx.ppc.stubs.clone());
    cpu.state.pvr = ctx.ppc.personality.pvr;
    PpcTask {
        task_68k: task,
        id,
        created: false,
        ending: false,
        run_ppc: None,
        run_68k: None,
        softint_stack: None,
        cpu,
        frames: Vec::new(),
        task_ppc,
        stacks: vec![stack],
        unused: Vec::new(),
        calls: checks::Calls::default(),
    }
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
        tracked: None,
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
    let Some(side) = ctx.ppc.powerpc_side(task) else {
        return;
    };
    if side != task {
        // It still ran by itself.
        stop_powerpc_side(ctx, side);
        ctx.timers.remove_owned_by(side);
    }
    let pair = ctx.ppc.tasks.remove(&side).expect("just found");
    let task_ppc = pair.task_ppc;
    ctx.ppc.left_without_returning(ctx.tasks, pair.frames);
    // One handed to it that it hasn't woken to take: to the next.
    for sem in ctx.tasks.take_semaphore_grants_of(task_ppc) {
        let _ = release_and_hand_over(ctx.mem, ctx.heap, ctx.tasks, sem, task_ppc);
    }
    ctx.tasks.forget_powerpc(task_ppc);
    functions::free_all(ctx, task_ppc);
    for stack in pair.stacks.into_iter().chain(pair.unused) {
        free_aligned_block(ctx, stack.block.start);
    }
    if let Some(stack) = pair.softint_stack {
        free_aligned_block(ctx, stack);
    }
    ctx.ppc.ended.push(task_ppc);
    // It may have the list locked itself.
    for owner in [task, task_ppc] {
        while unlock_task_list(ctx, owner).is_ok() {}
    }
    forget_ended(ctx);
}

/// Makes the PowerPC side of the calling process, `task`, a task of its own
/// that is ready to run, for an asynchronous call. [`make_softint_stack`] has
/// succeeded.
fn split<C: Cpu>(ctx: &mut HandlerContext<'_, C>, task: u32) {
    let pair = ctx.ppc.tasks.remove(&task).expect("it makes the call");
    let stack = pair.softint_stack.expect("made before the call");
    let task_ppc = pair.task_ppc;
    ctx.ppc.tasks.insert(task_ppc, pair);
    ctx.tasks
        .spawn_powerpc(task_ppc, stack..stack + SOFTINT_STACK_SIZE);
}

/// Makes the 68k stack that [`split`] needs. `false`: no memory.
fn make_softint_stack<C: Cpu>(ctx: &mut HandlerContext<'_, C>, task: u32) -> bool {
    if ctx.ppc.pair(task).softint_stack.is_some() {
        return true;
    }
    let stack = alloc_aligned_block(ctx, SOFTINT_STACK_SIZE, MEMF_PUBLIC, 32);
    ctx.ppc.pair(task).softint_stack = stack;
    stack.is_some()
}

/// Makes the two sides that [`split`] has made two tasks one again, the
/// process. The caller sees to the task there was for the PowerPC side:
/// [`take_over`] or [`leave_for_good`].
fn join(ppc: &mut PpcRuntime, tasks: &mut TaskScheduler, task_ppc: u32) {
    let pair = ppc.tasks.remove(&task_ppc).expect("they are split");
    let task = pair.task_68k;
    ppc.tasks.insert(task, pair);
    tasks.set_runs_as(task_ppc, task);
}

/// [`join`] by the process, which is the running task. What the PowerPC side
/// was blocked in, if it was, is a call it makes again, now as the process: a
/// time limit goes on, a place in a semaphore's queue is lost.
fn take_over<C: Cpu>(ctx: &mut HandlerContext<'_, C>, task_ppc: u32) {
    let task = ctx.current_task;
    stop_powerpc_side(ctx, task_ppc);
    ctx.timers.hand_over_delay(task_ppc, task);
    join(ctx.ppc, ctx.tasks, task_ppc);
    pass_to_ppc(ctx.mem, task, task_ppc);
}

/// Takes the PowerPC side `task_ppc` from the scheduler: it is not running.
/// A semaphore it has been handed stays its own.
fn stop_powerpc_side<C: Cpu>(ctx: &mut HandlerContext<'_, C>, task_ppc: u32) {
    if let Some(sem) = ctx.tasks.blocked_on_semaphore(task_ppc) {
        remove_waiter(ctx.mem, ctx.heap, sem, task_ppc);
    }
    ctx.tasks.stop_powerpc(task_ppc);
    ctx.dos.parked_procs.remove(&task_ppc);
}

/// Blocks a side that has been called asynchronously and calls back until the
/// other waits for it, and the two are one task. The caller must return at once: the call is made again then.
fn wait_for_the_other_side<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
    name: &str,
    lvo: i32,
) -> Result<(), DispatchError> {
    loop {
        ctx.timers.fire_due(ctx.mem, ctx.tasks);
        fold_pending_host_break(ctx.mem, ctx.tasks);
        if crate::execint::retry_after_softints(ctx)? {
            return Ok(());
        }
        let retry = ctx.retry();
        if ctx
            .tasks
            .block_current_on_mirror(ctx.cpu, ctx.mem, retry)
            .is_ok()
        {
            return Ok(());
        }
        if !wait_for_an_event(ctx) {
            let message = "the other side of the process never waits for this asynchronous call: \
                           no task can run, and no timer is pending";
            return Err(failed(name, lvo, message.to_string()));
        }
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
        let message = ctx.mem.read_u32(task_ppc + task_ppc::MESSAGE_RIP);
        free_aligned_block(ctx, task_ppc);
        if message != 0 {
            // `TASKATTR_NOTIFYMSG`: "sent to the reply port, as soon as the
            // child task has been removed from the system". Only a packet for
            // a file system of the host's could fail, which it is not.
            let _ = functions::messages::reply_to(ctx, message);
        }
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
///
/// With `PPF_ASYNC` it returns at once ("68K process returns immediately"), and
/// any other `RunPPC` before the `WaitForPPC` gets `PPERR_ASYNCERR`. Arguments
/// on the stack are copied before that, so what the autodoc warns of can't
/// happen to them. PiStorm's library refuses them.
pub(crate) fn run_ppc_handler<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    const LVO: i32 = -30;
    let task = ctx.current_task;
    let args = ctx.cpu.address_register(AddressRegister(0));
    let field = |mem: &C::Memory, offset| mem.read_u32(args.wrapping_add(offset));
    let flags = field(ctx.mem, pp::FLAGS);
    let fail = |message: &str| Err(failed("RunPPC", LVO, message.to_string()));
    if flags & pp::THROW != 0 {
        return fail("volamos can't raise a PowerPC exception (PPF_THROW) yet");
    }
    if ctx.cpu.sr() & 0x2000 != 0 {
        return fail("called in supervisor mode, where a task can't wait for the PowerPC");
    }

    if ctx.mem.read_u8(task + LN_TYPE) != NT_PROCESS {
        ctx.cpu.set_data_register(DataRegister(0), PPERR_MISCERR);
        return Ok(());
    }
    if let Some(side) = ctx.ppc.powerpc_side(task) {
        if ctx.ppc.pair(side).run_ppc.is_some() {
            ctx.cpu.set_data_register(DataRegister(0), PPERR_ASYNCERR);
            return Ok(());
        }
        if side != task {
            return wait_for_the_other_side(ctx, "RunPPC", LVO);
        }
    }
    let new = ctx.ppc.powerpc_side(task).is_none();
    if new {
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
    let asynchronous = flags & pp::ASYNC != 0;
    if asynchronous && !make_softint_stack(ctx, task) {
        ctx.cpu.set_data_register(DataRegister(0), PPERR_MISCERR);
        return Ok(());
    }
    free_unused_stacks(ctx, task);
    let return_stub = ctx.ppc.return_stub(RETURN_FROM_RUN_PPC);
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
    pair.make_frame(ctx.mem, frame);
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
    let entry = state.pc;
    pair.cpu.state = state;
    if pair.frames.is_empty() {
        pair.calls = checks::Calls::default();
    }
    pair.calls.starts();
    pair.frames.push(Frame::RunPpc {
        args,
        linear,
        outer: Box::new(outer),
        stacks: pair.stacks.len(),
        number: ctx.continuations.last_number() + 1,
    });
    pass_to_ppc(ctx.mem, task, task_ppc);
    let return_addr = ctx
        .mem
        .read_u32(ctx.cpu.address_register(AddressRegister(7)));
    let caller = jsr_before(ctx.mem, return_addr);
    count_switch(ctx, SwitchCall::RunPpc, caller, (code, offset));
    if new {
        tasks::snoop_run_ppc(ctx, entry)?;
    }
    if asynchronous {
        ctx.ppc.pair(task).run_ppc = Some(AsyncRunPpc::Running);
        split(ctx, task);
        ctx.cpu.set_data_register(DataRegister(0), PPERR_SUCCESS);
        return Ok(());
    }
    // The 68k side stays as it is, in this call, until the end.
    ctx.continuations.skip_epilogue_once();
    Ok(())
}

/// The code a `RunPPC` started has returned: "All registers are transferred
/// back from PPC after the PPC call is completed", and the call returns, or if
/// it was asynchronous its `WaitForPPC` finds them.
fn end_run_ppc<C: Cpu + 'static>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let side = ctx.current_task;
    ctx.ppc.drop_callbacks(ctx.tasks, side);
    let pair = ctx.ppc.pair(side);
    if let Some(AsyncRun68k::Running { parked, number }) = pair.run_68k.take() {
        // The stack its 68k code runs on is the one this returns on: first a
        // `WaitFor68K`, then here again.
        let again = ctx.ppc.return_stub(RETURN_FROM_RUN_PPC);
        ctx.ppc.pair(side).cpu.state.pc = again;
        return become_run_68k(ctx, None, parked, number);
    }
    let Some(Frame::RunPpc {
        args,
        linear,
        outer,
        stacks,
        ..
    }) = pair.frames.pop()
    else {
        unreachable!("only a RunPPC's code returns there");
    };
    let state = pair.leave_run_ppc(*outer, stacks);
    let (task, task_ppc) = (pair.task_68k, pair.task_ppc);
    if side != task {
        let state = Box::new(state);
        pair.run_ppc = Some(AsyncRunPpc::Done { state, linear });
        give_to_68k(ctx, task_ppc, task);
        join(ctx.ppc, ctx.tasks, task_ppc);
        free_unused_stacks(ctx, task);
        return leave_for_good(ctx);
    }
    write_ppc_registers(ctx.mem, args, linear, &state);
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

/// [`move_signals`] to the 68k side when that is a task of its own, which may
/// wait for one.
fn give_to_68k<C: Cpu>(ctx: &mut HandlerContext<'_, C>, task_ppc: u32, task: u32) {
    move_signals(ctx.mem, task_ppc, task);
    let received = ctx.mem.read_u32(task + TC_SIGRECVD);
    ctx.tasks.wake_if_signal_matches(task, received);
}

/// Writes the registers a `RunPPC` returns to the structure at `args`.
fn write_ppc_registers(mem: &mut dyn AddressSpace, args: u32, linear: bool, state: &PpcState) {
    for index in 0..REGISTER_MAP.len() {
        if let Some(register) = register_for(index, linear) {
            let at = args.wrapping_add(pp::REGS + 4 * index as u32);
            mem.write_u32(at, state.gpr[register]);
        }
    }
    for (index, register) in FP_REGISTERS.enumerate() {
        write_fp_register(mem, args, index, state.fpr[register]);
    }
}

/// `WaitForPPC` (LVO -36: `A0` = `struct PowerPC`). "After an asynchrone PPC
/// call was done (see RunPPC) this function must be called to wait for the
/// completion of the PowerPC function. All registers transferred to the PowerPC
/// with RunPPC are returned into the PowerPC Structure", which "has not to be
/// initialized", so `PPF_LINEAR` is the call's.
///
/// `D0` = `PPERR_SUCCESS`, or `PPERR_WAITERR` with no such call to wait for.
pub(crate) fn wait_for_ppc_handler<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    const LVO: i32 = -36;
    let task = ctx.current_task;
    let args = ctx.cpu.address_register(AddressRegister(0));
    let side = ctx.ppc.powerpc_side(task);
    let status = match side.and_then(|side| ctx.ppc.pair(side).run_ppc.take()) {
        None => PPERR_WAITERR,
        Some(AsyncRunPpc::Done { state, linear }) => {
            write_ppc_registers(ctx.mem, args, linear, &state);
            PPERR_SUCCESS
        }
        Some(AsyncRunPpc::Running) => {
            if ctx.cpu.sr() & 0x2000 != 0 {
                let message = "called in supervisor mode, where a task can't wait for the PowerPC";
                return Err(failed("WaitForPPC", LVO, message.to_string()));
            }
            take_over(ctx, side.expect("it has the call"));
            // From here on as in `run_ppc_handler`.
            let mut frames = ctx.ppc.pair(task).frames.iter_mut().rev();
            let call = frames.find_map(|frame| match frame {
                Frame::RunPpc { args, .. } => Some(args),
                _ => None,
            });
            *call.expect("the call is still running") = args;
            ctx.continuations.skip_epilogue_once();
            return Ok(());
        }
    };
    ctx.cpu.set_data_register(DataRegister(0), status);
    Ok(())
}

/// `Run68K` (LVO -300: `r4` = `struct PowerPC`). `r3` = `PPERR_SUCCESS` once
/// the 68k code has returned. "Runs a 680x0 function or an AMIGA-OS library
/// function."
///
/// It runs on the 68k stack the process has waiting in its `RunPPC`, so a
/// library function sees an ordinary call by the same task.
///
/// With `PPF_ASYNC` the PowerPC code goes on at once, and any other `Run68K`
/// before the `WaitFor68K` gets `PPERR_ASYNCERR`.
fn run_68k_handler<C: Cpu + 'static>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let side = ctx.current_task;
    let args = ctx.ppc.state(side).gpr[4];
    let field = |mem: &C::Memory, offset| mem.read_u32(args.wrapping_add(offset));
    let fail = |message: &str| Err(failed("Run68K", FIRST_PPC_LVO, message.to_string()));
    let pair = ctx.ppc.pair(side);
    if pair.run_68k.is_some() {
        pair.cpu.state.gpr[3] = PPERR_ASYNCERR;
        return Ok(());
    }
    let task = pair.task_68k;
    if side != task {
        return wait_for_the_other_side(ctx, "Run68K", FIRST_PPC_LVO);
    }
    let asynchronous = field(ctx.mem, pp::FLAGS) & pp::ASYNC != 0;
    if asynchronous && !make_softint_stack(ctx, task) {
        ctx.ppc.state(task).gpr[3] = PPERR_MISCERR;
        return Ok(());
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
    let (code, offset) = (field(ctx.mem, pp::CODE), field(ctx.mem, pp::OFFSET));
    let entry = code.wrapping_add(offset);
    let caller = ctx.ppc.state(task).lr.wrapping_sub(4);
    count_switch(ctx, SwitchCall::Run68k, caller, (code, offset));
    let pair = ctx.ppc.pair(task);
    let parked = Box::new(parked);
    let number = ctx.continuations.last_number() + 1;
    if asynchronous {
        pair.run_68k = Some(AsyncRun68k::Running { parked, number });
        pair.cpu.state.gpr[3] = PPERR_SUCCESS;
    } else {
        pair.frames.push(Frame::Run68k {
            args: Some(args),
            parked,
            number,
        });
    }
    let task_ppc = pair.task_ppc;
    move_signals(ctx.mem, task_ppc, task);
    ctx.continuations
        .trampoline_now(ctx.cpu, ctx.mem, entry, end_run_68k);
    if asynchronous {
        split(ctx, task);
    }
    Ok(())
}

/// The code a `Run68K` started has returned: its registers go to the caller's
/// structure, or if it was asynchronous to its `WaitFor68K`, and the waiting
/// `RunPPC` gets its own back.
fn end_run_68k<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let task = ctx.current_task;
    let registers = Registers68k {
        integer: std::array::from_fn(|index| match index as u8 {
            index @ 0..=7 => ctx.cpu.data_register(DataRegister(index)),
            index => ctx.cpu.address_register(AddressRegister(index - 8)),
        }),
        fp: ctx
            .cpu
            .has_fpu()
            .then(|| ctx.cpu.fpu_state())
            .flatten()
            .map(|fpu| std::array::from_fn(|index| fpu.double(index))),
    };
    let side = ctx.ppc.powerpc_side(task).expect("it made the call");
    let pair = ctx.ppc.pair(side);
    if side != task {
        let Some(AsyncRun68k::Running { parked, .. }) = pair.run_68k.take() else {
            let message = "the 68k code returned without a WaitForPPC for the asynchronous \
                           RunPPC it has made";
            return Err(failed("Run68K", FIRST_PPC_LVO, message.to_string()));
        };
        pair.run_68k = Some(AsyncRun68k::Done(registers));
        restore(ctx.cpu, &parked);
        take_over(ctx, side);
        return Ok(());
    }
    // `drop_calls_after` has dropped any newer ones.
    let Some(Frame::Run68k { args, parked, .. }) = pair.frames.pop() else {
        unreachable!("a Run68K returns only while it is the newest call");
    };
    // Done, but never waited for.
    pair.run_ppc = None;
    let task_ppc = pair.task_ppc;
    if let Some(args) = args {
        pair.cpu.state.gpr[3] = PPERR_SUCCESS;
        write_68k_registers(ctx.mem, args, &registers);
    }
    pass_to_ppc(ctx.mem, task, task_ppc);
    restore(ctx.cpu, &parked);
    Ok(())
}

/// Writes what a `Run68K` returns to the structure at `args`.
fn write_68k_registers(mem: &mut dyn AddressSpace, args: u32, registers: &Registers68k) {
    for (index, &value) in (0..).zip(&registers.integer) {
        mem.write_u32(args.wrapping_add(pp::REGS + 4 * index), value);
    }
    for (index, &value) in registers.fp.iter().flatten().enumerate() {
        write_fp_register(mem, args, index, value);
    }
}

/// `WaitFor68K` (LVO -306: `r4` = `struct PowerPC`): [`wait_for_ppc_handler`]
/// the other way round. `r3` = the status.
fn wait_for_68k_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let side = ctx.current_task;
    let pair = ctx.ppc.pair(side);
    let args = pair.cpu.state.gpr[4];
    match pair.run_68k.take() {
        None => pair.cpu.state.gpr[3] = PPERR_WAITERR,
        Some(AsyncRun68k::Done(registers)) => {
            pair.cpu.state.gpr[3] = PPERR_SUCCESS;
            write_68k_registers(ctx.mem, args, &registers);
        }
        Some(AsyncRun68k::Running { parked, number }) => {
            return become_run_68k(ctx, Some(args), parked, number);
        }
    }
    Ok(())
}

/// Makes the asynchronous `Run68K` that still runs, of the PowerPC side that
/// is the running task, one like any other, so that only the process goes on:
/// see [`Frame::Run68k`].
fn become_run_68k<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    args: Option<u32>,
    parked: Box<RegisterSnapshot>,
    number: u64,
) -> Result<(), DispatchError> {
    let task_ppc = ctx.current_task;
    let pair = ctx.ppc.pair(task_ppc);
    pair.frames.push(Frame::Run68k {
        args,
        parked,
        number,
    });
    let task = pair.task_68k;
    give_to_68k(ctx, task_ppc, task);
    join(ctx.ppc, ctx.tasks, task_ppc);
    ctx.tasks.wake_mirror(task);
    leave_for_good(ctx)
}

#[cfg(test)]
mod async_tests;
#[cfg(test)]
mod checks_tests;
#[cfg(test)]
mod task_tests;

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
    pub(super) fn stwu(rs: u32, offset: i32, ra: u32) -> u32 {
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
    pub(super) fn mflr(rd: u32) -> u32 {
        0x7C08_02A6 | rd << 21
    }
    pub(super) fn mtlr(rs: u32) -> u32 {
        0x7C08_03A6 | rs << 21
    }
    pub(super) fn mtctr(rs: u32) -> u32 {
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

    /// By place and by what runs there, the busiest first; and a call that
    /// fails is none.
    #[test]
    fn switches_are_counted_by_caller_and_target() {
        const PUT_STR: i32 = -948;
        let words = [
            run_ppc(ARGS),
            vec![0x7401], // moveq #1,d2
            run_ppc(ARGS),
            vec![0x51CA, -12i32 as u16], // dbf d2,<that run_ppc>
            vec![RTS],
        ]
        .concat();
        let mut rt = runtime(&words, |mem| {
            let code = [
                &PROLOGUE()[..],
                &run_68k(SECOND_ARGS),
                &run_68k(THIRD_ARGS),
                &EPILOGUE(),
            ]
            .concat();
            longs(mem, CODE_PPC, &code);
            longs(mem, ARGS, &[CODE_PPC]);
            longs(mem, SECOND_ARGS, &[SECOND_68K]);
            longs(mem, THIRD_ARGS, &[DOS_LIBRARY_BASE, PUT_STR as u32]);
            longs(mem, THIRD_ARGS + pp::REGS, &[0, DATA]); // d1
            words_68k(mem, SECOND_68K, &[RTS]);
            write_c_string(mem, DATA, b"x");
        });
        assert_eq!(rt.powerpc_switches(), None, "not asked for");
        rt.count_powerpc_switches();
        assert_eq!(rt.powerpc_switches(), Some(Vec::new()));
        run(&mut rt);

        // `jsr -30(a6)` and `bctrl`
        let jsrs: Vec<u32> = (CODE_68K..CODE_68K + 0x200)
            .step_by(2)
            .filter(|&a| rt.memory().read_u32(a) == 0x4EAE_FFE2)
            .collect();
        let bctrls: Vec<u32> = (CODE_PPC..CODE_PPC + 0x100)
            .step_by(4)
            .filter(|&a| rt.memory().read_u32(a) == BCTRL)
            .collect();
        let found: Vec<_> = rt
            .powerpc_switches()
            .unwrap()
            .into_iter()
            .map(|s| (s.call, s.caller, s.target, s.function, s.count))
            .collect();
        let put_str = DOS_LIBRARY_BASE.wrapping_add(PUT_STR as u32);
        use SwitchCall::{Run68k, RunPpc};
        assert_eq!(
            found,
            [
                (Run68k, bctrls[0], SECOND_68K, None, 3),
                (
                    Run68k,
                    bctrls[1],
                    put_str,
                    Some("dos.library/PutStr".to_string()),
                    3
                ),
                (RunPpc, jsrs[1], CODE_PPC, None, 2),
                (RunPpc, jsrs[0], CODE_PPC, None, 1),
            ]
        );
    }

    /// The start and the end of a function that calls others.
    #[derive(Clone)]
    struct Frame(Vec<u32>, Vec<u32>);

    fn power_open() -> Frame {
        Frame(PROLOGUE().to_vec(), EPILOGUE().to_vec())
    }
    /// As gcc's programs have.
    fn system_v() -> Frame {
        Frame(
            vec![mflr(0), stwu(1, -64, 1), stw(0, 68, 1)],
            vec![lwz(0, 68, 1), addi(1, 1, 64), mtlr(0), BLR],
        )
    }
    /// The frame that gcc makes for a call to a library.
    fn for_a_library() -> Frame {
        Frame(
            vec![
                stwu(1, -320, 1),
                0x7D80_0026, // mfcr r12
                stw(12, 124, 1),
                mflr(12),
                stw(12, 128, 1),
            ],
            vec![addi(1, 1, 320)],
        )
    }
    /// `frame`, with `value` left at `offset` from `r1` by an earlier call.
    fn with_left_over(mut frame: Frame, offset: i32, value: u32) -> Frame {
        frame.0.extend(load(12, value));
        frame.0.push(stw(12, offset, 1));
        frame
    }
    fn inside(outer: Frame, inner: Frame) -> Frame {
        Frame([outer.0, inner.0].concat(), [inner.1, outer.1].concat())
    }

    /// Where the second and the third function of [`paths`] are.
    const MIDDLE: u32 = 0x100;
    const INNER: u32 = 0x200;

    /// `RunPPC` of a function that calls another `calls` times, that one a
    /// third as often, and that the 68k. Returns how often it did, and the
    /// paths there, as offsets of the calls.
    fn paths(frames: [Frame; 3], calls: u32) -> (u64, Vec<(Vec<u32>, u64)>) {
        let words = [run_ppc(ARGS), vec![RTS]].concat();
        let [outer, middle, inner] = frames;
        let mut rt = runtime(&words, |mem| {
            for (at, frame, to) in [(0, outer, MIDDLE), (MIDDLE, middle, INNER)] {
                let first = at + 4 * frame.0.len() as u32;
                let calls = (0..calls).map(|n| 18 << 26 | (to - first - 4 * n) | 1);
                let code = [frame.0, calls.collect(), frame.1].concat();
                assert!(code.len() <= 0x40);
                longs(mem, CODE_PPC + at, &code);
            }
            let code = [inner.0, run_68k(SECOND_ARGS), inner.1].concat();
            longs(mem, CODE_PPC + INNER, &code);
            longs(mem, ARGS, &[CODE_PPC]);
            longs(mem, SECOND_ARGS, &[SECOND_68K]);
            words_68k(mem, SECOND_68K, &[RTS]);
        });
        rt.count_powerpc_switches();
        run(&mut rt);
        let mut switches = rt.powerpc_switches().unwrap();
        switches.retain(|switch| switch.call == SwitchCall::Run68k);
        assert_eq!(switches.len(), 1, "one place: {switches:?}");
        let switch = switches.remove(0);
        let offsets = |calls: Vec<u32>| calls.iter().map(|call| call - CODE_PPC).collect();
        let paths = switch.paths.into_iter();
        (
            switch.count,
            paths.map(|(calls, n)| (offsets(calls), n)).collect(),
        )
    }

    #[test]
    fn a_switch_has_the_calls_that_led_to_it() {
        for frame in [power_open(), system_v()] {
            let paths = paths([frame.clone(), frame.clone(), frame], 1);
            assert_eq!(paths, (1, vec![(vec![MIDDLE + 0xC, 0xC], 1)]));
        }
    }

    /// A return address from an earlier call is where the other convention
    /// has it, or where a library's function would, in every frame.
    #[test]
    fn a_left_over_return_address_is_no_caller() {
        // Behind the call that the function in the middle makes.
        let stale = CODE_PPC + MIDDLE + 0x1C;
        for frame in [
            with_left_over(power_open(), 4, stale),
            with_left_over(system_v(), 8, stale),
        ] {
            let paths = paths([frame.clone(), frame.clone(), frame], 1);
            assert_eq!(paths, (1, vec![(vec![MIDDLE + 0x18, 0x18], 1)]));
        }
    }

    /// Whether it is for the call to the 68k, or for one to a library's
    /// function that makes that.
    #[test]
    fn gccs_frame_for_a_library_call_is_no_caller() {
        let stale = CODE_PPC + MIDDLE + 0x30;
        let calls_a_library = || {
            let function = with_left_over(system_v(), 4, stale);
            inside(function, for_a_library())
        };
        let found = paths([system_v(), system_v(), calls_a_library()], 1);
        assert_eq!(found, (1, vec![(vec![MIDDLE + 0xC, 0xC], 1)]));
        let found = paths([system_v(), calls_a_library(), power_open()], 1);
        assert_eq!(found, (1, vec![(vec![MIDDLE + 0x2C, 0xC], 1)]));
    }

    /// `(extra_frame, saved_at)` for the call at the end of `code`.
    fn call_site(code: &[Vec<u32>]) -> (Option<u32>, Option<u32>) {
        let code = [&code.concat()[..], &[BL]].concat();
        let mut mem = FlatMemory::new(0x1000);
        longs(&mut mem, 0x100, &code);
        let site = CallSite::of(&mem, 0x100 + 4 * code.len() as u32);
        (site.extra_frame, site.saved_at)
    }
    const BL: u32 = 18 << 26 | 0x40 | 1;

    #[test]
    fn the_frame_of_the_function_before_is_not_this_ones() {
        const B: u32 = 18 << 26 | 0x40;
        const BCTR: u32 = 0x4E80_0420;
        for end in [BLR, B, BCTR] {
            let before = vec![stwu(1, -64, 1), addi(1, 1, 64), end];
            let site = call_site(&[before, power_open().0]);
            assert_eq!(site, (None, Some(8)), "{end:#010x}");
        }
        // `bl abort`, at the end of one.
        let before = [power_open().0, vec![BL]].concat();
        assert_eq!(call_site(&[before, power_open().0]), (None, Some(8)));
    }

    /// Not at the place where the function before has.
    #[test]
    fn a_return_address_kept_in_a_register_is_not_looked_for() {
        let before = power_open();
        let function = vec![mflr(31), stwu(1, -64, 1)];
        let before = [before.0, before.1].concat();
        assert_eq!(call_site(&[before.clone(), function]), (None, None));
        // Or where only the function knows.
        let function = vec![stwu(1, -64, 1), mflr(0), stw(0, 56, 1)];
        assert_eq!(call_site(&[before.clone(), function]), (None, None));
        // `li r0,5` in between: what is stored is something else.
        let function = vec![mflr(0), stwu(1, -64, 1), mr(31, 0), addi(0, 0, 5)];
        let site = call_site(&[before, function, vec![stw(0, 12, 1)]]);
        assert_eq!(site, (None, None));
    }

    /// The start of a function in a program made by gcc 16.2, which gets its
    /// own address before it stores the one it returns to.
    #[test]
    fn code_that_gets_its_own_address_has_a_return_address_too() {
        let function = vec![
            stwu(1, -208, 1),
            mflr(0),
            0x429F_0005, // bcl 20,31,$+4
            addi(9, 0, 0),
            addi(8, 0, -294),
            stw(30, 200, 1),
            mflr(30),
            stw(0, 212, 1),
        ];
        let site = call_site(std::slice::from_ref(&function));
        assert_eq!(site, (None, Some(4)));
        let site = call_site(&[function, for_a_library().0]);
        assert_eq!(site, (Some(320), Some(4)));
    }

    #[test]
    fn an_extra_frame_is_only_there_until_it_is_removed() {
        let library = for_a_library();
        let call = vec![BL];
        let site = call_site(&[system_v().0, library.0.clone()]);
        assert_eq!(site, (Some(320), Some(4)));
        let arguments = vec![addi(3, 3, 1); 100];
        let site = call_site(&[system_v().0, library.0.clone(), arguments]);
        assert_eq!(site, (Some(320), Some(4)));
        let site = call_site(&[system_v().0, library.0, call, library.1]);
        assert_eq!(site, (None, Some(4)));
    }

    #[test]
    fn a_call_site_does_not_hold_for_other_code_at_its_address() {
        let mut mem = FlatMemory::new(0x1000);
        let put = |mem: &mut FlatMemory, frame: Frame| {
            longs(mem, 0x100, &[&frame.0[..], &[BL]].concat());
        };
        put(&mut mem, power_open());
        let site = CallSite::of(&mem, 0x110);
        assert!(site.holds(&mem));
        put(&mut mem, system_v());
        assert!(!site.holds(&mem));
        // One that says nothing would hold for any code with the same call.
        put(&mut mem, Frame(vec![mflr(31), 0, 0], vec![]));
        assert!(!CallSite::of(&mem, 0x110).holds(&mem));
    }

    #[test]
    fn a_place_keeps_a_limited_number_of_paths() {
        let (count, paths) = paths([power_open(), power_open(), power_open()], 17);
        assert_eq!((count, paths.len()), (17 * 17, MAX_PATHS));
    }

    /// The library is closed and expunged, and another loaded where it was.
    #[test]
    fn a_switch_keeps_the_name_of_a_library_that_is_gone() {
        const BASE: u32 = SECOND_68K + 0x100;
        let words = [run_ppc(ARGS), vec![RTS]].concat();
        let mut rt = runtime(&words, |mem| {
            let code = [&PROLOGUE()[..], &run_68k(SECOND_ARGS), &EPILOGUE()].concat();
            longs(mem, CODE_PPC, &code);
            longs(mem, ARGS, &[CODE_PPC]);
            longs(mem, SECOND_ARGS, &[BASE, -30i32 as u32]);
            words_68k(mem, BASE - 30, &[RTS]);
        });
        rt.count_powerpc_switches();
        rt.registry_for_test()
            .register_loaded("first.library", BASE, 0, None);
        run(&mut rt);
        let registry = rt.registry_for_test();
        registry.unregister_loaded("first.library");
        registry.register_loaded("second.library", BASE, 0, None);
        let functions: Vec<_> = rt
            .powerpc_switches()
            .unwrap()
            .into_iter()
            .filter_map(|switch| switch.function)
            .collect();
        assert_eq!(functions, ["first.library(-30)"]);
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

    /// WarpOS programs count loops in CTR around `Run68K`, though the ABI has
    /// it as volatile (PiStorm's library, commit `8e7c69f`, on WarpRace).
    #[test]
    fn run_68k_keeps_ctr() {
        let mut rt = runtime(&[&run_ppc(ARGS)[..], &[RTS]].concat(), |mem| {
            let code = [
                &PROLOGUE()[..],
                &[addi(9, 0, 3), mtctr(9)],
                // next: Run68K, through LR
                &load(4, SECOND_ARGS),
                &[mr(3, 31), lwz(0, -300 + 2, 31), mtlr(0), 0x4E80_0021], // blrl
                &[0x4200_0000 | (-24i32 as u32 & 0xFFFC)],                // bdnz next
                &EPILOGUE(),
            ]
            .concat();
            longs(mem, CODE_PPC, &code);
            longs(mem, ARGS, &[CODE_PPC]);
            // addq.l #1,DATA
            let count = [0x52B9, (DATA >> 16) as u16, DATA as u16, RTS];
            words_68k(mem, SECOND_68K, &count);
            longs(mem, SECOND_ARGS, &[SECOND_68K]);
        });
        run(&mut rt);
        assert_eq!(rt.memory().read_u32(DATA), 3);
    }

    fn rt_runs(rt: &Runtime<M68kCpu>) -> bool {
        rt.powerpc().tasks.values().any(PpcTask::runs)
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
            // mfmsr r3; eciwx r3,0,r3
            (vec![0x7C60_00A6], 0, "for supervisor mode, Mfmsr"),
            (
                vec![0x7C60_1A6C],
                0,
                "volamos can't run this instruction: Eciwx",
            ),
            (vec![0x7FE0_0008], 0, "a trap instruction"),
            (vec![0x4400_0002], 0, "a system call"),
            (
                vec![d_form(15, 5, 0, 0x7000), lwz(3, 0, 5)],
                0,
                "it reads from 0x70000000",
            ),
            (call_ppc(-780).to_vec(), 0, "powerpc.library(-780)"),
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

    /// A loop of 1000 turns of a cycle each, and the time base before and after.
    #[test]
    fn powerpc_code_takes_time_under_clock_mhz() {
        const RESULTS: u32 = ARGS + 0x200;
        let run = || {
            let words = [run_ppc(ARGS), vec![RTS]].concat();
            let mut cpu = M68kCpu::with_config(CpuType::M68040, false);
            cpu.set_clock_mhz(Some(25.0));
            let mut rt = runtime_on(cpu, &words, |mem| {
                longs(
                    mem,
                    CODE_PPC,
                    &[
                        0x7C0C_42E6,                    // mftb r0
                        0x3CC0_0000 | RESULTS >> 16,    // lis r6,RESULTS@h
                        0x60C6_0000 | RESULTS & 0xFFFF, // ori r6,r6,RESULTS@l
                        0x9006_0000,                    // stw r0,0(r6)
                        0x3880_2710,                    // li r4,10000
                        0x7C89_03A6,                    // mtctr r4
                        0x6000_0000,                    // nop: see below
                        0x3863_0001,                    // loop: addi r3,r3,1
                        0x4200_FFFC,                    // bdnz loop
                        0x7C0C_42E6,                    // mftb r0
                        0x9006_0004,                    // stw r0,4(r6)
                        0x4E80_0020,                    // blr
                    ],
                );
                longs(mem, ARGS, &[CODE_PPC]);
            });
            // Not in the last word of a cache block, which takes another cycle.
            assert_ne!((CODE_PPC + 7 * 4) % 32, 28);
            assert_eq!((CODE_PPC + 6 * 4) % 32, 28, "no use for the nop");
            rt.set_powerpc_clock(100_000_000.0);
            rt.run(&mut std::io::sink(), None).expect("runs");
            let ticks = rt.memory().read_u32(RESULTS + 4) - rt.memory().read_u32(RESULTS);
            (
                rt.powerpc_work().expect("counted"),
                ticks,
                rt.emulated_cycles(),
            )
        };
        let (work, ticks, all) = run();
        assert_eq!(work.instructions, 7 + 20_000 + 3);
        assert!((10_000..10_100).contains(&work.cycles), "{work:?}");
        // 40 ns a tick, and 10 a cycle.
        assert!((2_500..2_510).contains(&ticks), "{ticks}");
        assert_eq!(work.cycles_68k, work.cycles / 4);
        assert!(all.expect("counted").0 > work.cycles_68k);
        assert_eq!(run(), (work, ticks, all), "the same every time");
    }

    /// Emulated time is behind the host's by all the time the program was
    /// stopped in the debugger, whose deadline is in the host's.
    #[test]
    fn a_debuggers_deadline_is_on_the_hosts_clock_under_clock_mhz() {
        use crate::dispatch::{DebugLimits, DebugStop};
        let words = [run_ppc(ARGS), vec![RTS]].concat();
        let mut cpu = M68kCpu::with_config(CpuType::M68040, false);
        cpu.set_clock_mhz(Some(25.0));
        let mut rt = runtime_on(cpu, &words, |mem| {
            longs(mem, CODE_PPC, &[0x4800_0000]); // b .
            longs(mem, ARGS, &[CODE_PPC]);
        });
        std::thread::sleep(std::time::Duration::from_millis(200));
        // Far fewer than 200 ms of emulated time would take, 80 million cycles.
        rt.set_run_limits(RunLimits {
            max_instructions: Some(10_000_000),
            ..RunLimits::default()
        });
        let mut limits = DebugLimits {
            breakpoints: &[],
            budget: u64::MAX,
            // Ahead, or the run stops at the end of `RunPPC`'s own call.
            deadline: Some(Instant::now() + std::time::Duration::from_millis(20)),
        };
        let stop = rt.run_debug(&mut Vec::new(), None, &mut limits);
        assert!(matches!(stop, Ok(DebugStop::BudgetExhausted)), "{stop:?}");
        let work = rt.powerpc_work().unwrap();
        assert!(work.instructions > 0, "no PowerPC code ran");
    }

    #[test]
    fn powerpc_work_is_only_counted_when_asked() {
        let words = [run_ppc(ARGS), vec![RTS]].concat();
        let mut rt = runtime(&words, |mem| {
            longs(mem, CODE_PPC, &[0x4E80_0020]);
            longs(mem, ARGS, &[CODE_PPC]);
        });
        rt.run(&mut std::io::sink(), None).expect("runs");
        assert_eq!(rt.powerpc_work(), None);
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
