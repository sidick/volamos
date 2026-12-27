//! A 32-bit, big-endian, user-mode PowerPC interpreter: the processor behind
//! `powerpc.library` in volamos (issue #709).
//!
//! It knows nothing of volamos or AmigaOS. Memory is a [`Bus`] the caller
//! brings, [`PpcState`] is the registers, and [`Ppc::run`] executes until
//! something needs the caller: a [`Stop`]. It is not a second implementation
//! of volamos-core's `Cpu` trait, which is the 68k's shape throughout, and
//! the 68k has to stay alive beside it anyway, since the two call each other.
//!
//! **So far** it executes the integer, condition register and branch
//! instructions, and moves to and from LR, CTR and XER. Loads and stores,
//! floating point and the rest decode, and stop as [`Stop::Unsupported`].
//! Nothing in volamos uses the crate yet.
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

mod decode;
mod exec;

pub use decode::{Insn, Op, decode};

use std::ops::Range;

/// `XER[SO]`, summary overflow: set with OV, cleared only by `mtspr` and
/// `mcrxr` (PEM 2.1.5).
pub const XER_SO: u32 = 0x8000_0000;
/// `XER[OV]`, overflow.
pub const XER_OV: u32 = 0x4000_0000;
/// `XER[CA]`, carry.
pub const XER_CA: u32 = 0x2000_0000;
/// The bits XER has: those three, and the byte count of `lswx` and `stswx`.
/// The others are reserved and read as 0.
pub const XER_MASK: u32 = XER_SO | XER_OV | XER_CA | 0x7F;

/// Guest memory, as the interpreter sees it.
pub trait Bus {
    /// The instruction word at `addr`, a multiple of 4, or `None` if there is
    /// no memory there.
    fn fetch(&mut self, addr: u32) -> Option<u32>;
}

/// The registers a user-mode program has, so far without the floating-point
/// ones.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PpcState {
    /// r0-r31.
    pub gpr: [u32; 32],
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
}

/// Why [`Ppc::run`] returned. In each case [`PpcState::pc`] is the instruction
/// (or stub) it stopped at, which has not been executed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// The instruction limit was reached. Running again goes on.
    Limit,
    /// The program called an address of [`Ppc::set_stubs`].
    Stub,
    /// There is no memory to fetch an instruction from.
    NoMemory,
    /// Not an instruction: a processor's illegal instruction exception.
    Illegal(Insn),
    /// An instruction this interpreter doesn't execute (yet).
    Unsupported(Op, Insn),
}

/// The processor: its registers and where the caller's functions are.
#[derive(Debug, Default, Clone)]
pub struct Ppc {
    /// The registers. Free to change between runs.
    pub state: PpcState,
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
            if let Err(stop) = self.state.execute(op, insn) {
                return (stop, executed);
            }
            executed += 1;
        }
    }
}
