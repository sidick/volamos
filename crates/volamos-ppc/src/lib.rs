//! A 32-bit, big-endian, user-mode PowerPC interpreter: the processor behind
//! `powerpc.library` in volamos (issue #709).
//!
//! It knows nothing of volamos or AmigaOS. Memory is a [`Bus`] the caller
//! brings, [`PpcState`] is the registers, and [`Ppc::run`] executes until
//! something needs the caller: a [`Stop`]. It is not a second implementation
//! of volamos-core's `Cpu` trait, which is the 68k's shape throughout, and
//! the 68k has to stay alive beside it anyway, since the two call each other.
//!
//! It executes the whole 32-bit user-mode instruction set, floating point
//! (the `fpu` module) included. Supervisor instructions decode, and stop as
//! [`Stop::Unsupported`]. volamos-core's `ppcrun` module is its user.
//!
//! # Caches and alignment
//!
//! There are no caches: what the instructions for them do to memory is all
//! they do, which is something only for `dcbz`. Code that was just written
//! runs without `icbi`.
//!
//! An address need not be aligned. A real processor may take an exception for
//! some of these, but WarpOS then does the access itself (`GetHALInfo` counts
//! them), so a program sees none. Only `lwarx` and `stwcx.` stop, as
//! [`Stop::Alignment`].
//!
//! # Library calls
//!
//! A `powerpc.library` function is a `bctrl` or `blrl` to an address out of a
//! table. [`Ppc::set_stubs`] names a range of addresses that stand for such
//! functions: reaching one is [`Stop::Stub`], the caller does the work and
//! returns by setting `pc` to `lr`. It goes by address, so no opcode is taken
//! from the program (volamos's 68k calls do use one, a line-A word).
//!
//! # What it is checked against
//!
//! Semantics are from Motorola's *Programming Environments* manual (PEM, see
//! [`decode()`]). `tests/vectors/` has a case or more for each instruction, run
//! by `cargo test`; `tools/compare_ppc_qemu.py` runs those and any number of
//! random ones on QEMU's 750 too, and has LLVM's assembler confirm the
//! encodings. Both are only run, as programs; nothing here is from their code.
//! `tests/fpu.rs` compares floating point with the host's.

mod decode;
mod exec;
mod fpu;
mod timing;

pub use decode::{Insn, Op, decode};
pub use timing::Timing;

use std::ops::Range;

/// `XER[SO]`, summary overflow: set with OV, cleared only by `mtspr` and
/// `mcrxr` (PEM 2.1.5).
pub const XER_SO: u32 = 0x8000_0000;
/// `XER[OV]`, overflow.
pub const XER_OV: u32 = 0x4000_0000;
/// `XER[CA]`, carry.
pub const XER_CA: u32 = 0x2000_0000;
/// How much `dcbz` clears: a cache block of the 603, 604 and 750.
pub const CACHE_BLOCK: u32 = 32;
/// The bits XER has: those three, and the byte count of `lswx` and `stswx`.
/// The others are reserved and read as 0.
pub const XER_MASK: u32 = XER_SO | XER_OV | XER_CA | 0x7F;

/// What is outside the processor: guest memory, big-endian, and the time.
///
/// Memory is read and written in the size the instruction has, at any
/// address, and `None` is for where there is none. (Not a `Result`: there is
/// nothing to say about it that the interpreter doesn't know.)
pub trait Bus {
    /// The instruction word at `addr`, a multiple of 4, or `None` if there is
    /// no memory there.
    fn fetch(&mut self, addr: u32) -> Option<u32>;

    /// Reads a byte.
    fn read8(&mut self, addr: u32) -> Option<u8>;
    /// Reads a halfword.
    fn read16(&mut self, addr: u32) -> Option<u16>;
    /// Reads a word.
    fn read32(&mut self, addr: u32) -> Option<u32>;

    /// Writes a byte.
    fn write8(&mut self, addr: u32, value: u8) -> Option<()>;
    /// Writes a halfword.
    fn write16(&mut self, addr: u32, value: u16) -> Option<()>;
    /// Writes a word.
    fn write32(&mut self, addr: u32, value: u32) -> Option<()>;

    /// The time base, which `mftb` reads the halves of. How fast it counts is
    /// the system's affair (PEM 2.2).
    fn time_base(&mut self) -> u64;

    /// `cycles` more have gone by, if they are counted ([`Ppc::timing`]).
    /// Called before anything reads the time base, and when [`Ppc::run`]
    /// returns.
    fn elapsed(&mut self, cycles: u64) {
        let _ = cycles;
    }
}

/// The registers a user-mode program has.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PpcState {
    /// r0-r31.
    pub gpr: [u32; 32],
    /// f0-f31, as the bits of double-precision numbers.
    pub fpr: [u64; 32],
    /// The floating-point status and control register (PEM 2.1.4).
    pub fpscr: u32,
    /// The condition register: CR0 is the most significant four bits, each
    /// field LT, GT, EQ, SO.
    pub cr: u32,
    /// The integer exception register: see [`XER_MASK`].
    pub xer: u32,
    /// The link register.
    pub lr: u32,
    /// The count register.
    pub ctr: u32,
    /// The address of the next instruction. The processor has no such
    /// register a program can read; its last two bits are taken as 0.
    pub pc: u32,
    /// The address `lwarx` has reserved, for `stwcx.` to store at. To be made
    /// `None` when another task has run, as an operating system does: it may
    /// have written there.
    pub reservation: Option<u32>,
    /// The processor version register, which a program can only read. Strictly
    /// a supervisor's, but programs do ask.
    pub pvr: u32,
    /// Whether it is in supervisor mode, where a few more instructions work:
    /// `mfmsr`, and `mfspr` of HID0 and HID1, which are 0. The others are
    /// still [`Stop::Unsupported`].
    pub supervisor: bool,
}

/// Why [`Ppc::run`] returned. In each case [`PpcState::pc`] is the instruction
/// (or stub) it stopped at, which has not been executed: no register has
/// changed. Memory has only if the instruction stores more than one word and
/// part of it was in memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// The instruction limit was reached. Running again goes on.
    Limit,
    /// The program called an address of [`Ppc::set_stubs`].
    Stub,
    /// There is no memory to fetch an instruction from.
    NoMemory,
    /// The instruction loads from or, if `write`, stores to `addr`, and there
    /// is no memory there.
    BadAccess {
        /// Of the word or part of one that failed, for an instruction with
        /// several.
        addr: u32,
        /// Whether it was a store.
        write: bool,
    },
    /// An `lwarx` or `stwcx.` of an address that isn't a multiple of 4.
    Alignment {
        /// The address.
        addr: u32,
    },
    /// A `tw` or `twi` whose condition holds: a program's own check, such as
    /// for a division by 0, or a breakpoint.
    Trap(Insn),
    /// `sc`, a system call.
    SystemCall,
    /// Not an instruction, or a form of one that means nothing: a processor's
    /// illegal instruction exception.
    Illegal(Insn),
    /// A supervisor's instruction in user mode: a processor's privileged
    /// instruction exception.
    Privileged(Op, Insn),
    /// An instruction this interpreter doesn't execute.
    Unsupported(Op, Insn),
}

/// What follows a program instruction by instruction.
trait Watch {
    type Seen;
    /// `insn`, an `op`, is about to be executed in `state`.
    fn before<B: Bus>(&mut self, bus: &mut B, state: &PpcState, op: Op, insn: Insn) -> Self::Seen;
    /// It has been, with `state` the result.
    fn after(&mut self, seen: Self::Seen, state: &PpcState);
}

/// Nothing does.
impl Watch for () {
    type Seen = ();
    #[inline(always)]
    fn before<B: Bus>(&mut self, _: &mut B, _: &PpcState, _: Op, _: Insn) {}
    #[inline(always)]
    fn after(&mut self, (): (), _: &PpcState) {}
}

/// The processor: its registers and where the caller's functions are.
#[derive(Debug, Default, Clone)]
pub struct Ppc {
    /// The registers. Free to change between runs.
    pub state: PpcState,
    /// Counts the cycles, if there. It takes time to.
    pub timing: Option<Box<Timing>>,
    stubs: Range<u32>,
}

impl Ppc {
    /// Makes reaching any address in `stubs` stop with [`Stop::Stub`], in
    /// place of any range given before.
    pub fn set_stubs(&mut self, stubs: Range<u32>) {
        self.stubs = stubs;
    }

    /// Runs up to `limit` instructions from [`PpcState::pc`]. Returns why it
    /// stopped and how many it executed.
    pub fn run<B: Bus>(&mut self, bus: &mut B, limit: u64) -> (Stop, u64) {
        // Taken out for that long, which leaves the loop without it as it is.
        let Some(mut timing) = self.timing.take() else {
            return self.run_watched(bus, limit, &mut ());
        };
        let end = self.run_watched(bus, limit, &mut *timing);
        bus.elapsed(timing.take_cycles());
        self.timing = Some(timing);
        end
    }

    fn run_watched<B: Bus, W: Watch>(
        &mut self,
        bus: &mut B,
        limit: u64,
        watch: &mut W,
    ) -> (Stop, u64) {
        let mut executed = 0;
        loop {
            // First, so that a run ending in a call reports the call.
            let pc = self.state.pc & !3;
            self.state.pc = pc;
            if self.stubs.contains(&pc) {
                return (Stop::Stub, executed);
            }
            if executed == limit {
                return (Stop::Limit, executed);
            }
            let Some(word) = bus.fetch(pc) else {
                return (Stop::NoMemory, executed);
            };
            let insn = Insn(word);
            let Some(op) = decode(insn) else {
                return (Stop::Illegal(insn), executed);
            };
            let seen = watch.before(bus, &self.state, op, insn);
            if let Err(stop) = self.state.execute(bus, op, insn) {
                return (stop, executed);
            }
            watch.after(seen, &self.state);
            executed += 1;
        }
    }
}
