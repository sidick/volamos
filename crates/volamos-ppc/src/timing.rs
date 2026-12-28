//! How many cycles a program takes on a 750 (a G3): [`Timing`].
//!
//! From chapter 6 of Motorola's *MPC750 RISC Microprocessor Family User's
//! Manual* (MPC750UM/D, rev. 1, 12/2001; "UM" here). It follows each
//! instruction through the processor and works out the cycle in which it is
//! fetched, dispatched, executed and completed from those of the instructions
//! before it:
//!
//! - Four instructions are fetched in a cycle, into a queue of six (UM 6.3.1).
//! - Two are dispatched in a cycle, in order, one to each unit; each needs an
//!   entry in the completion queue, which has six, and a rename register for
//!   each general register it sets, of which there are six too (UM 6.6.1.2).
//! - It is executed once its operands are there and its unit is free, for the
//!   cycles of tables 6-3 to 6-8. An instruction that has to wait does so in
//!   its unit's reservation station, of which the load/store unit has two (UM
//!   6.3.3).
//! - Two are completed in a cycle, in order, the second only if it is an
//!   integer instruction or a load (UM 6.6.1.3).
//! - Some wait for all before them, or let none after them go on: "serialized"
//!   (UM 6.3.3.2).
//! - A taken branch is replaced with the instructions at its target, a branch
//!   not taken costs a place in dispatch, and one that depends on a condition
//!   not known yet is predicted with a history table (UM 6.4.1).
//!
//! What it leaves out, so that the numbers are for comparing code and not for
//! predicting a computer's speed:
//!
//! - Every access to memory is taken to be in the first-level cache, and every
//!   address translation in the TLB.
//! - The manual gives a range of cycles for a multiplication and doesn't say
//!   what they depend on. [`multiply_cycles`] has what is assumed.
//! - What the wrong path of a mispredicted branch would have executed is not
//!   followed: it costs the time until the right one is there, no more.
//! - `fsqrt` and `fsqrts` are not in a 750: they count as `fdiv` and `fdivs`.

use crate::decode::{Insn, Op};
use crate::{Bus, CACHE_BLOCK, PpcState, Watch};

/// Places in the instruction queue, in the completion queue, and rename
/// registers for the general ones.
const QUEUE: usize = 6;
/// Instructions fetched from the cache in a cycle, and from the branch target
/// cache.
const FETCHED: u32 = 4;
const FETCHED_FROM_BTIC: u32 = 2;
/// Entries of the branch history table, two bits each (UM 6.3.1).
const HISTORY: usize = 512;
/// The branch target instruction cache: 64 entries, four-way associative (UM
/// 6.3.1).
const BTIC_SETS: usize = 16;
const BTIC_WAYS: usize = 4;

/// `BO` bits: see [`crate::exec`].
const BO_ANY_CONDITION: usize = 0b10000;
const BO_NO_CTR: usize = 0b00100;

const SPR_LR: u32 = 8;
const SPR_CTR: u32 = 9;

/// The units instructions are dispatched to (UM 6.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unit {
    /// Either integer unit.
    Integer,
    /// The first only: multiplications and divisions.
    Integer1,
    Float,
    LoadStore,
    System,
}

/// UM 6.3.3.2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Serialized {
    No,
    /// Not executed before all others have completed.
    Execution,
    /// That, and none after it is dispatched before it has completed.
    Both,
    /// None after it is fetched before it has completed.
    Refetch,
}

/// The registers an instruction reads and sets.
#[derive(Debug, Clone, Copy, Default)]
struct Registers {
    /// Those read, as a bit each, r0 the lowest.
    gpr_in: u32,
    fpr_in: u32,
    gpr_out: u32,
    fpr_out: u32,
    /// CR fields set, CR0 the lowest bit.
    cr_out: u8,
}

/// What an instruction other than a branch takes.
#[derive(Debug, Clone, Copy)]
struct Cost {
    unit: Unit,
    /// Until its results are there.
    latency: u64,
    /// Until its unit takes another.
    busy: u64,
    serialized: Serialized,
}

impl Cost {
    fn new(unit: Unit, latency: u64, busy: u64) -> Self {
        Self {
            unit,
            latency,
            busy,
            serialized: Serialized::No,
        }
    }

    fn serialized(self, serialized: Serialized) -> Self {
        Self { serialized, ..self }
    }
}

/// An instruction about to be executed, with what its time depends on.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Issue {
    pc: u32,
    op: Op,
    insn: Insn,
    /// The effective address, if it loads or stores.
    ea: u32,
    /// rB, for a multiplication.
    rb: u32,
    /// The byte count in XER, for `lswx` and `stswx`.
    string: u32,
}

impl Issue {
    pub(crate) fn new(state: &PpcState, op: Op, insn: Insn) -> Self {
        let rb = state.gpr[insn.b()];
        let base = match insn.a() {
            0 => 0,
            a => state.gpr[a],
        };
        let offset = if insn.0 >> 26 == 31 { rb } else { insn.simm() };
        Self {
            pc: state.pc,
            op,
            insn,
            ea: base.wrapping_add(offset),
            rb,
            string: state.xer & 0x7F,
        }
    }
}

/// The cycles of a multiplication by `value`, the second factor: the manual has
/// only "2,3,4,5" for `mullw` and `mulhw`, "2,3" for `mulli` and "2,3,4,5,6"
/// for `mulhwu` (UM table 6-6). That is what a multiplier taking eight bits a
/// cycle needs for a factor of 32 bits with a sign, of 16, and of 32 without
/// one, which makes 33 with it. Assumed to be so.
fn multiply_cycles(value: i64) -> u64 {
    // Its bits in two's complement, one for the sign.
    let bits = 65 - if value < 0 { !value } else { value }.leading_zeros();
    1 + u64::from(bits.div_ceil(8))
}

/// Loads and stores (UM table 6-8): "2:1", with another cycle if the operand
/// lies across a multiple of eight ("multiple EA calculations occur", UM table
/// 6-1; how many cycles that is, it doesn't say).
fn memory(ea: u32, size: u32) -> Cost {
    let split = u64::from(ea % 8 + size > 8);
    Cost::new(Unit::LoadStore, 2 + split, 1 + split)
}

/// "2+n", `n` being the words.
fn multiple(words: u32) -> Cost {
    let cycles = 2 + u64::from(words);
    Cost::new(Unit::LoadStore, cycles, cycles)
}

/// Tables 6-4 to 6-8 of the manual.
fn cost(issue: &Issue) -> Cost {
    use Serialized::{Both, Execution, Refetch};
    let Issue { op, insn, ea, .. } = *issue;
    let system = |cycles| Cost::new(Unit::System, cycles, cycles);
    let multiply = |value| {
        let cycles = multiply_cycles(value);
        Cost::new(Unit::Integer1, cycles, cycles)
    };
    // A stage of the unit's pipeline each: "1-1-1" and "2-1-1".
    let float = Cost::new(Unit::Float, 3, 1);
    let float_double = Cost::new(Unit::Float, 4, 2);
    let float_alone = |cycles| Cost::new(Unit::Float, cycles, cycles);
    match op {
        // Branches are not dispatched to a unit.
        Op::B | Op::Bc | Op::Bclr | Op::Bcctr => Cost::new(Unit::System, 1, 1),

        // Table 6-4.
        Op::Eieio | Op::Mfmsr | Op::Mftb => system(1),
        Op::Isync | Op::Rfi | Op::Sc => system(2).serialized(Refetch),
        Op::Mfspr | Op::Mtmsr => system(1).serialized(Execution),
        Op::Mtspr => system(2).serialized(Execution),
        Op::Sync => system(3),
        // Table 6-5.
        Op::Crand
        | Op::Crandc
        | Op::Creqv
        | Op::Crnand
        | Op::Crnor
        | Op::Cror
        | Op::Crorc
        | Op::Crxor
        | Op::Mcrf
        | Op::Mcrxr
        | Op::Mfcr
        | Op::Mtcrf => system(1).serialized(Execution),

        // Table 6-6.
        Op::Mulli => multiply(i64::from(insn.simm() as i32)),
        Op::Mullw | Op::Mulhw => multiply(i64::from(issue.rb as i32)),
        Op::Mulhwu => multiply(i64::from(issue.rb)),
        Op::Divw | Op::Divwu => Cost::new(Unit::Integer1, 19, 19),
        Op::Tw | Op::Twi => Cost::new(Unit::Integer, 2, 2),
        Op::Adde | Op::Addme | Op::Addze | Op::Subfe | Op::Subfme | Op::Subfze => {
            Cost::new(Unit::Integer, 1, 1).serialized(Execution)
        }
        Op::Addi
        | Op::Addis
        | Op::Addic
        | Op::AddicDot
        | Op::Subfic
        | Op::Add
        | Op::Addc
        | Op::Subf
        | Op::Subfc
        | Op::Neg
        | Op::Cmp
        | Op::Cmpi
        | Op::Cmpl
        | Op::Cmpli
        | Op::Ori
        | Op::Oris
        | Op::Xori
        | Op::Xoris
        | Op::AndiDot
        | Op::AndisDot
        | Op::And
        | Op::Andc
        | Op::Or
        | Op::Orc
        | Op::Xor
        | Op::Eqv
        | Op::Nand
        | Op::Nor
        | Op::Extsb
        | Op::Extsh
        | Op::Cntlzw
        | Op::Rlwimi
        | Op::Rlwinm
        | Op::Rlwnm
        | Op::Slw
        | Op::Srw
        | Op::Sraw
        | Op::Srawi => Cost::new(Unit::Integer, 1, 1),

        // Table 6-7.
        Op::Fmul | Op::Fmadd | Op::Fmsub | Op::Fnmadd | Op::Fnmsub => float_double,
        Op::Fdiv | Op::Fsqrt => float_alone(31),
        Op::Fdivs | Op::Fsqrts => float_alone(17),
        Op::Fres => float_alone(10),
        Op::Mtfsb0 | Op::Mtfsb1 | Op::Mtfsf | Op::Mtfsfi => float_alone(3),
        Op::Mffs | Op::Mcrfs => float.serialized(Execution),
        Op::Fadd
        | Op::Fadds
        | Op::Fsub
        | Op::Fsubs
        | Op::Fmuls
        | Op::Fmadds
        | Op::Fmsubs
        | Op::Fnmadds
        | Op::Fnmsubs
        | Op::Frsqrte
        | Op::Frsp
        | Op::Fctiw
        | Op::Fctiwz
        | Op::Fcmpu
        | Op::Fcmpo
        | Op::Fsel
        | Op::Fmr
        | Op::Fneg
        | Op::Fabs
        | Op::Fnabs => float,

        // Table 6-8.
        Op::Lbz | Op::Lbzu | Op::Lbzx | Op::Lbzux | Op::Stb | Op::Stbu | Op::Stbx | Op::Stbux => {
            memory(ea, 1)
        }
        Op::Lhz
        | Op::Lhzu
        | Op::Lhzx
        | Op::Lhzux
        | Op::Lha
        | Op::Lhau
        | Op::Lhax
        | Op::Lhaux
        | Op::Lhbrx
        | Op::Sth
        | Op::Sthu
        | Op::Sthx
        | Op::Sthux
        | Op::Sthbrx => memory(ea, 2),
        Op::Lwz
        | Op::Lwzu
        | Op::Lwzx
        | Op::Lwzux
        | Op::Lwbrx
        | Op::Stw
        | Op::Stwu
        | Op::Stwx
        | Op::Stwux
        | Op::Stwbrx
        | Op::Eciwx
        | Op::Ecowx
        | Op::Lfs
        | Op::Lfsu
        | Op::Lfsx
        | Op::Lfsux
        | Op::Stfs
        | Op::Stfsu
        | Op::Stfsx
        | Op::Stfsux
        | Op::Stfiwx => memory(ea, 4),
        Op::Lfd
        | Op::Lfdu
        | Op::Lfdx
        | Op::Lfdux
        | Op::Stfd
        | Op::Stfdu
        | Op::Stfdx
        | Op::Stfdux => memory(ea, 8),
        Op::Lmw => multiple(32 - insn.d() as u32).serialized(Both),
        Op::Stmw => multiple(32 - insn.d() as u32).serialized(Execution),
        Op::Lswi | Op::Stswi | Op::Lswx | Op::Stswx => {
            let bytes = match op {
                Op::Lswx | Op::Stswx => issue.string,
                _ if insn.b() == 0 => 32,
                _ => insn.b() as u32,
            };
            multiple(bytes.div_ceil(4)).serialized(match op {
                Op::Lswi | Op::Lswx => Both,
                _ => Execution,
            })
        }
        Op::Lwarx => Cost::new(Unit::LoadStore, 3, 1).serialized(Execution),
        Op::Stwcx => Cost::new(Unit::LoadStore, 8, 8).serialized(Execution),
        Op::Dcbt | Op::Dcbtst => Cost::new(Unit::LoadStore, 2, 1),
        Op::Dcbf | Op::Dcbst => Cost::new(Unit::LoadStore, 3, 5).serialized(Execution),
        Op::Dcbi => Cost::new(Unit::LoadStore, 3, 3).serialized(Execution),
        Op::Icbi => Cost::new(Unit::LoadStore, 3, 4).serialized(Execution),
        // `dcba` isn't in the table: as the other one that takes a block.
        Op::Dcbz | Op::Dcba => Cost::new(Unit::LoadStore, 3, 6).serialized(Execution),
    }
}

/// The general registers in `registers` as a mask.
fn mask<const N: usize>(registers: [usize; N]) -> u32 {
    registers
        .iter()
        .fold(0, |mask, &register| mask | 1 << register)
}

/// The registers `op` reads and sets. Not those of the serialized ones that
/// move many: nothing else runs beside them.
fn registers(op: Op, insn: Insn) -> Registers {
    let (d, a, b, c) = (insn.d(), insn.a(), insn.b(), insn.c());
    let cr0 = u8::from(insn.rc());
    let cr1 = cr0 << 1;
    let crf_d = 1 << insn.crf_d();
    // `(rA|0)`.
    let base = if a == 0 { 0 } else { mask([a]) };
    let integer = |gpr_in, to, cr_out| Registers {
        gpr_in,
        gpr_out: mask([to]),
        cr_out,
        ..Registers::default()
    };
    let float = |fpr_in| Registers {
        fpr_in,
        fpr_out: mask([d]),
        cr_out: cr1,
        ..Registers::default()
    };
    match op {
        Op::Addi | Op::Addis => integer(base, d, 0),
        Op::Mulli | Op::Subfic | Op::Addic => integer(mask([a]), d, 0),
        Op::AddicDot => integer(mask([a]), d, 1),
        Op::Ori | Op::Oris | Op::Xori | Op::Xoris => integer(mask([d]), a, 0),
        Op::AndiDot | Op::AndisDot => integer(mask([d]), a, 1),
        Op::Rlwinm | Op::Srawi | Op::Extsb | Op::Extsh | Op::Cntlzw => integer(mask([d]), a, cr0),
        Op::Rlwimi => integer(mask([d, a]), a, cr0),
        Op::Rlwnm
        | Op::Slw
        | Op::Srw
        | Op::Sraw
        | Op::And
        | Op::Andc
        | Op::Or
        | Op::Orc
        | Op::Xor
        | Op::Eqv
        | Op::Nand
        | Op::Nor => integer(mask([d, b]), a, cr0),
        Op::Add
        | Op::Addc
        | Op::Adde
        | Op::Subf
        | Op::Subfc
        | Op::Subfe
        | Op::Mullw
        | Op::Mulhw
        | Op::Mulhwu
        | Op::Divw
        | Op::Divwu => integer(mask([a, b]), d, cr0),
        Op::Neg | Op::Addme | Op::Addze | Op::Subfme | Op::Subfze => integer(mask([a]), d, cr0),
        Op::Cmpi | Op::Cmpli => Registers {
            gpr_in: mask([a]),
            cr_out: crf_d,
            ..Registers::default()
        },
        Op::Cmp | Op::Cmpl => Registers {
            gpr_in: mask([a, b]),
            cr_out: crf_d,
            ..Registers::default()
        },
        Op::Twi => Registers {
            gpr_in: mask([a]),
            ..Registers::default()
        },
        Op::Tw => Registers {
            gpr_in: mask([a, b]),
            ..Registers::default()
        },

        Op::Crand
        | Op::Crandc
        | Op::Creqv
        | Op::Crnand
        | Op::Crnor
        | Op::Cror
        | Op::Crorc
        | Op::Crxor => Registers {
            cr_out: 1 << (d / 4),
            ..Registers::default()
        },
        Op::Mcrf | Op::Mcrxr | Op::Mcrfs => Registers {
            cr_out: crf_d,
            ..Registers::default()
        },
        // The first bit of the mask is CR0's.
        Op::Mtcrf => Registers {
            gpr_in: mask([d]),
            cr_out: (insn.crm() as u8).reverse_bits(),
            ..Registers::default()
        },
        Op::Mfcr | Op::Mfspr | Op::Mftb | Op::Mfmsr => integer(0, d, 0),
        Op::Mtspr | Op::Mtmsr => Registers {
            gpr_in: mask([d]),
            ..Registers::default()
        },

        Op::Lbz | Op::Lhz | Op::Lha | Op::Lwz => integer(base, d, 0),
        Op::Lbzx
        | Op::Lhzx
        | Op::Lhax
        | Op::Lwzx
        | Op::Lhbrx
        | Op::Lwbrx
        | Op::Lwarx
        | Op::Eciwx => integer(base | mask([b]), d, 0),
        Op::Lbzu | Op::Lhzu | Op::Lhau | Op::Lwzu => Registers {
            gpr_out: mask([d, a]),
            ..integer(base, d, 0)
        },
        Op::Lbzux | Op::Lhzux | Op::Lhaux | Op::Lwzux => Registers {
            gpr_out: mask([d, a]),
            ..integer(base | mask([b]), d, 0)
        },
        Op::Stb | Op::Sth | Op::Stw => Registers {
            gpr_in: base | mask([d]),
            ..Registers::default()
        },
        Op::Stbx | Op::Sthx | Op::Stwx | Op::Sthbrx | Op::Stwbrx | Op::Ecowx => Registers {
            gpr_in: base | mask([d, b]),
            ..Registers::default()
        },
        Op::Stwcx => Registers {
            gpr_in: base | mask([d, b]),
            cr_out: 1,
            ..Registers::default()
        },
        Op::Stbu | Op::Sthu | Op::Stwu => integer(base | mask([d]), a, 0),
        Op::Stbux | Op::Sthux | Op::Stwux => integer(base | mask([d, b]), a, 0),
        Op::Lfs | Op::Lfd => Registers {
            gpr_in: base,
            fpr_out: mask([d]),
            ..Registers::default()
        },
        Op::Lfsx | Op::Lfdx => Registers {
            gpr_in: base | mask([b]),
            fpr_out: mask([d]),
            ..Registers::default()
        },
        Op::Lfsu | Op::Lfdu => Registers {
            gpr_in: base,
            gpr_out: mask([a]),
            fpr_out: mask([d]),
            ..Registers::default()
        },
        Op::Lfsux | Op::Lfdux => Registers {
            gpr_in: base | mask([b]),
            gpr_out: mask([a]),
            fpr_out: mask([d]),
            ..Registers::default()
        },
        Op::Stfs | Op::Stfd => Registers {
            gpr_in: base,
            fpr_in: mask([d]),
            ..Registers::default()
        },
        Op::Stfsx | Op::Stfdx | Op::Stfiwx => Registers {
            gpr_in: base | mask([b]),
            fpr_in: mask([d]),
            ..Registers::default()
        },
        Op::Stfsu | Op::Stfdu => Registers {
            gpr_in: base,
            gpr_out: mask([a]),
            fpr_in: mask([d]),
            ..Registers::default()
        },
        Op::Stfsux | Op::Stfdux => Registers {
            gpr_in: base | mask([b]),
            gpr_out: mask([a]),
            fpr_in: mask([d]),
            ..Registers::default()
        },
        Op::Dcbt
        | Op::Dcbtst
        | Op::Dcbf
        | Op::Dcbst
        | Op::Dcbi
        | Op::Dcbz
        | Op::Dcba
        | Op::Icbi => Registers {
            gpr_in: base | mask([b]),
            ..Registers::default()
        },
        // Serialized with everything: see above.
        Op::Lmw | Op::Lswi | Op::Lswx | Op::Stmw | Op::Stswi | Op::Stswx => Registers::default(),
        Op::Sync | Op::Isync | Op::Eieio | Op::Rfi | Op::Sc => Registers::default(),
        Op::B | Op::Bc | Op::Bclr | Op::Bcctr => Registers::default(),

        Op::Fadd | Op::Fadds | Op::Fsub | Op::Fsubs | Op::Fdiv | Op::Fdivs => float(mask([a, b])),
        Op::Fmul | Op::Fmuls => float(mask([a, c])),
        Op::Fmadd
        | Op::Fmadds
        | Op::Fmsub
        | Op::Fmsubs
        | Op::Fnmadd
        | Op::Fnmadds
        | Op::Fnmsub
        | Op::Fnmsubs
        | Op::Fsel => float(mask([a, b, c])),
        Op::Fsqrt
        | Op::Fsqrts
        | Op::Fres
        | Op::Frsqrte
        | Op::Frsp
        | Op::Fctiw
        | Op::Fctiwz
        | Op::Fmr
        | Op::Fneg
        | Op::Fabs
        | Op::Fnabs => float(mask([b])),
        Op::Fcmpu | Op::Fcmpo => Registers {
            fpr_in: mask([a, b]),
            cr_out: crf_d,
            ..Registers::default()
        },
        Op::Mffs => float(0),
        Op::Mtfsf => Registers {
            fpr_in: mask([b]),
            cr_out: cr1,
            ..Registers::default()
        },
        Op::Mtfsfi | Op::Mtfsb0 | Op::Mtfsb1 => Registers {
            cr_out: cr1,
            ..Registers::default()
        },
    }
}

/// When something could be used for the last six times: a ring.
#[derive(Debug, Clone, Default)]
struct Places {
    /// The first cycle in which each place is free again.
    free: [u64; QUEUE],
    next: usize,
}

impl Places {
    /// The first cycle in which the place that comes next is free.
    fn next_free(&self) -> u64 {
        self.free[self.next]
    }

    /// Takes it until `free`.
    fn take(&mut self, free: u64) {
        self.free[self.next] = free;
        self.next = (self.next + 1) % QUEUE;
    }
}

/// The branch target instruction cache, of the addresses only.
#[derive(Debug, Clone, Default)]
struct TargetCache {
    /// The most recently used first. 0 is none.
    sets: [[u32; BTIC_WAYS]; BTIC_SETS],
}

impl TargetCache {
    /// Whether the instructions at `target` are in it. They are afterwards.
    fn find(&mut self, target: u32) -> bool {
        let set = &mut self.sets[target as usize / 4 % BTIC_SETS];
        let place = set.iter().position(|&entry| entry == target);
        set[..=place.unwrap_or(BTIC_WAYS - 1)].rotate_right(1);
        set[0] = target;
        place.is_some()
    }
}

/// A 750, as far as time goes. Cycles are counted from 0; "the cycle in which"
/// an instruction is executed is its first there, and the one in which it is
/// completed its last in the completion queue.
#[derive(Debug, Clone)]
pub struct Timing {
    /// The latest cycle anything has happened in.
    time: u64,
    /// What [`Self::take_cycles`] has given of that.
    taken: u64,
    instructions: u64,

    /// The address the next instruction should have. Another: something else
    /// has run in between.
    next_pc: Option<u32>,
    /// The cycle the next instruction is fetched in, unless there is no place
    /// for it, and how many more there can be in the same.
    fetch: u64,
    fetch_left: u32,
    /// The instruction queue.
    queue: Places,

    /// The cycle of the last dispatch, and how many there were in it.
    dispatch: u64,
    dispatched: u32,
    /// None is dispatched before this.
    dispatch_from: u64,
    completion: Places,
    renames: Places,

    integer: [u64; 2],
    float: u64,
    /// The cycles in which the results of the last two were or will be there.
    float_done: [u64; 2],
    /// Free after the last one, and after the one before.
    load_store: [u64; 2],
    load_store_dispatched: u64,
    system: u64,

    /// The cycle in which each can be read.
    gpr: [u64; 32],
    fpr: [u64; 32],
    cr: [u64; 8],
    lr: u64,
    ctr: u64,

    /// The cycle of the last completion, how many there were in it, and how
    /// many general registers they set.
    completed: u64,
    completions: u32,
    completed_registers: u32,

    /// The cycles in which the conditions of predicted branches are known: of
    /// those that may still be open, two at the most.
    predicted: [u64; 2],
    /// For each branch how often it was taken: 0 and 1 predict it not taken, 2
    /// and 3 taken.
    history: Box<[u8; HISTORY]>,
    targets: TargetCache,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            time: 0,
            taken: 0,
            instructions: 0,
            next_pc: None,
            fetch: 0,
            fetch_left: FETCHED,
            queue: Places::default(),
            dispatch: 0,
            dispatched: 0,
            dispatch_from: 0,
            completion: Places::default(),
            renames: Places::default(),
            integer: [0; 2],
            float: 0,
            float_done: [0; 2],
            load_store: [0; 2],
            load_store_dispatched: 0,
            system: 0,
            gpr: [0; 32],
            fpr: [0; 32],
            cr: [0; 8],
            lr: 0,
            ctr: 0,
            completed: 0,
            completions: 0,
            completed_registers: 0,
            predicted: [0; 2],
            // "All entries are set to weakly, not-taken" (UM 2.1.2.2, BHT).
            history: Box::new([1; HISTORY]),
            targets: TargetCache::default(),
        }
    }
}

impl Watch for Timing {
    type Seen = Issue;

    fn before<B: Bus>(&mut self, bus: &mut B, state: &PpcState, op: Op, insn: Insn) -> Issue {
        if matches!(op, Op::Mftb | Op::Mfspr) {
            bus.elapsed(self.take_cycles());
        }
        Issue::new(state, op, insn)
    }

    fn after(&mut self, seen: Issue, state: &PpcState) {
        self.executed(&seen, state.pc);
    }
}

impl Timing {
    /// The cycles since the last call of this.
    pub fn take_cycles(&mut self) -> u64 {
        let cycles = self.time - self.taken;
        self.taken = self.time;
        cycles
    }

    /// How many instructions it has seen.
    pub fn instructions(&self) -> u64 {
        self.instructions
    }

    /// `issue` was executed, and `next_pc` is where the program goes on.
    pub(crate) fn executed(&mut self, issue: &Issue, next_pc: u32) {
        self.instructions += 1;
        if self.next_pc.is_some_and(|expected| expected != issue.pc) {
            // Something else ran in between: a library function, for one. All
            // there was has long completed.
            self.fetch_from(self.time + 1, FETCHED);
        }
        self.next_pc = Some(next_pc & !3);
        match issue.op {
            Op::B | Op::Bc | Op::Bclr | Op::Bcctr => self.branch(issue, next_pc),
            _ => self.other(issue),
        }
    }

    /// The instructions from here on are not there before cycle `cycle`, and
    /// then `count` of them.
    fn fetch_from(&mut self, cycle: u64, count: u32) {
        self.fetch = cycle;
        self.fetch_left = count;
    }

    /// The cycle in which the next instruction is fetched.
    fn fetch(&mut self) -> u64 {
        if self.fetch_left == 0 {
            self.fetch_from(self.fetch + 1, FETCHED);
        }
        // As many as there were empty places the cycle before (UM 6.3.1).
        let room = self.queue.next_free();
        if room > self.fetch {
            self.fetch_from(room, FETCHED);
        }
        self.fetch_left -= 1;
        self.fetch
    }

    /// The first cycle from `from` on in which another can be dispatched.
    fn dispatch_slot(&self, from: u64) -> u64 {
        let from = from.max(self.dispatch_from);
        if from > self.dispatch {
            from
        } else {
            self.dispatch + u64::from(self.dispatched == 2)
        }
    }

    fn dispatch(&mut self, cycle: u64) {
        if cycle == self.dispatch {
            self.dispatched += 1;
        } else {
            self.dispatch = cycle;
            self.dispatched = 1;
        }
        self.queue.take(cycle + 1);
    }

    /// Completes an instruction that has finished in the cycle before
    /// `finished` and set `registers` general registers. `second`: whether it
    /// can be the second of a cycle. Returns the cycle.
    fn complete(&mut self, finished: u64, registers: u32, second: bool) -> u64 {
        // Not before the branches it comes after are decided.
        let mut cycle = finished.max(self.completed).max(self.predicted[1]);
        if cycle == self.completed {
            let fits = second
                && self.completions == 1
                // UM 6.6.1.3.
                && self.completed_registers + registers <= 2;
            if !fits {
                cycle += 1;
            }
        }
        if cycle == self.completed {
            self.completions += 1;
            self.completed_registers += registers;
        } else {
            self.completed = cycle;
            self.completions = 1;
            self.completed_registers = registers;
        }
        self.completion.take(cycle + 1);
        self.time = self.time.max(cycle);
        cycle
    }

    /// Any instruction but a branch.
    fn other(&mut self, issue: &Issue) {
        let cost = cost(issue);
        let registers = registers(issue.op, issue.insn);
        let set = registers.gpr_out.count_ones();

        let mut from = (self.fetch() + 1).max(self.completion.next_free());
        // Two at the most: the last is free after the first.
        for i in 0..set as usize {
            from = from.max(self.renames.free[(self.renames.next + i) % QUEUE]);
        }
        from = self.dispatch_slot(from);
        // A unit can take one that has to wait for its operands, but not a
        // second: two for the load/store unit.
        let mut integer = 0;
        let (free, start) = match cost.unit {
            Unit::Integer1 => (self.integer[0], self.integer[0]),
            Unit::Integer => {
                // The second, as the manual's example has it, if it can be: it
                // leaves the first to a multiplication.
                integer = usize::from(self.integer[1] <= from.max(self.integer[0]));
                (self.integer[integer], self.integer[integer])
            }
            Unit::Float => (self.float, self.float),
            Unit::LoadStore => (
                self.load_store[1].max(self.load_store_dispatched + 1),
                self.load_store[0],
            ),
            Unit::System => (self.system, self.system),
        };
        let dispatch = self.dispatch_slot(from.max(free));
        self.dispatch(dispatch);

        let ready = |mask: u32, cycles: &[u64; 32]| {
            let mut mask = mask;
            let mut latest = 0;
            while mask != 0 {
                latest = latest.max(cycles[mask.trailing_zeros() as usize]);
                mask &= mask - 1;
            }
            latest
        };
        let mut execute = dispatch
            .max(start)
            .max(ready(registers.gpr_in, &self.gpr))
            .max(ready(registers.fpr_in, &self.fpr));
        let alone = matches!(cost.serialized, Serialized::Execution | Serialized::Both);
        if alone {
            execute = execute.max(self.completed + 1);
        }

        let free = execute + cost.busy;
        let finished = execute + cost.latency;
        match cost.unit {
            Unit::Integer | Unit::Integer1 => self.integer[integer] = free,
            Unit::Float => {
                // "There is a single-cycle stall that occurs when the FPU
                // pipeline is full" (UM 6.3.2.2, cycles 3 and 4).
                let full = self.float_done[1] > execute;
                self.float = free + u64::from(full && cost.busy == 1);
                self.float_done = [finished, self.float_done[0]];
            }
            Unit::LoadStore => {
                self.load_store = [free, self.load_store[0]];
                if alone {
                    // It "will not accept further instructions".
                    self.load_store = [free; 2];
                }
                self.load_store_dispatched = dispatch;
            }
            Unit::System => self.system = free,
        }

        let second = match cost.unit {
            Unit::Integer | Unit::Integer1 => true,
            Unit::LoadStore => registers.gpr_out | registers.fpr_out != 0 && !is_store(issue.op),
            Unit::Float | Unit::System => false,
        };
        let completed = self.complete(finished, set, second);
        for _ in 0..set {
            self.renames.take(completed + 1);
        }

        // "Results from these instructions are generally not available or
        // forwarded to subsequent instructions until the instruction
        // completes" (UM 6.3.3.2).
        let ready = if alone { completed + 1 } else { finished };
        for (mask, cycles) in [
            (registers.gpr_out, &mut self.gpr),
            (registers.fpr_out, &mut self.fpr),
        ] {
            let mut mask = mask;
            while mask != 0 {
                cycles[mask.trailing_zeros() as usize] = ready;
                mask &= mask - 1;
            }
        }
        for (field, cycle) in self.cr.iter_mut().enumerate() {
            if registers.cr_out & 1 << field != 0 {
                *cycle = ready;
            }
        }
        // But "using mtspr to write to LR or CTR does provide forwarding to
        // branch instructions".
        if issue.op == Op::Mtspr {
            match issue.insn.spr() {
                SPR_LR => self.lr = finished,
                SPR_CTR => self.ctr = finished,
                _ => {}
            }
        }
        match cost.serialized {
            Serialized::Both => self.dispatch_from = completed + 1,
            Serialized::Refetch => self.fetch_from(completed + 1, FETCHED),
            Serialized::No | Serialized::Execution => {}
        }
    }

    /// A branch, which went to `target`.
    fn branch(&mut self, issue: &Issue, target: u32) {
        let Issue { pc, op, insn, .. } = *issue;
        let bo = insn.d();
        let counts = matches!(op, Op::Bc | Op::Bclr) && bo & BO_NO_CTR == 0;
        let conditional = op != Op::B && bo & BO_ANY_CONDITION == 0;
        // One to the next instruction may have been taken, but there is no
        // telling, unless it always is.
        let always = op == Op::B || (!conditional && !counts);
        let taken = always || target != pc.wrapping_add(4);

        let fetched = self.fetch();
        // "Fetching stops and the branch waits for the mtspr to execute" (UM
        // 6.4.1.3).
        let mut at = fetched;
        if op == Op::Bclr {
            at = at.max(self.lr);
        }
        if op == Op::Bcctr || counts {
            at = at.max(self.ctr);
        }

        let known = self.cr[insn.a() / 4];
        let mut mispredicted = false;
        if conditional && known > at {
            // Two may be open. A third waits for the first of them.
            at = at.max(self.predicted[0]);
            if known > at {
                let history = &mut self.history[pc as usize / 4 % HISTORY];
                mispredicted = (*history >= 2) != taken;
                *history = if taken {
                    (*history + 1).min(3)
                } else {
                    history.saturating_sub(1)
                };
                // Instructions after a second open branch are "fetched, but not
                // executed" until the first is decided.
                if self.predicted[1] > at {
                    self.dispatch_from = self.dispatch_from.max(self.predicted[1] + 1);
                }
                let latest = known.max(self.predicted[1]);
                self.predicted = [self.predicted[1], latest];
            }
        }
        self.time = self.time.max(at);
        if insn.lk() {
            self.lr = at;
        }

        // Those that set LR or CTR go through dispatch and completion, though
        // to no unit; others are gone if taken, and use up a place in dispatch
        // if not (UM 6.4.1.1, 6.4.1.2).
        let sets = insn.lk() || counts;
        if sets || !taken {
            let mut from = at + 1;
            if sets {
                from = from.max(self.completion.next_free());
            }
            let dispatch = self.dispatch_slot(from);
            self.dispatch(dispatch);
            if sets {
                self.complete(dispatch + 1, 0, false);
            }
        }

        if mispredicted {
            // "After one clock cycle required to refetch the original
            // instruction stream" (UM 6.4.1.3.2).
            self.fetch_from(known + 2, FETCHED);
        } else if taken {
            // From the cache of targets in the next cycle, and otherwise one
            // later from the cache of instructions (UM 6.4.1.1). A target in a
            // register can be another one every time: taken not to be kept.
            let fixed = matches!(op, Op::B | Op::Bc);
            if fixed && self.targets.find(target) {
                // "Unless the branch target is the last instruction in a cache
                // block, in which case one instruction is fetched."
                let last = target % CACHE_BLOCK == CACHE_BLOCK - 4;
                self.fetch_from(at + 1, if last { 1 } else { FETCHED_FROM_BTIC });
            } else {
                self.fetch_from(at + 2, FETCHED);
            }
        } else {
            // What was fetched with it is there, but nothing more came.
            self.fetch = self.fetch.max(at);
        }
    }
}

/// Whether `op` stores, though it sets a register: with update.
fn is_store(op: Op) -> bool {
    matches!(
        op,
        Op::Stbu
            | Op::Sthu
            | Op::Stwu
            | Op::Stbux
            | Op::Sthux
            | Op::Stwux
            | Op::Stfsu
            | Op::Stfdu
            | Op::Stfsux
            | Op::Stfdux
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode;

    /// Where instructions of a test are: at 0x1000, 4 bytes each.
    const START: u32 = 0x1000;

    fn step(timing: &mut Timing, pc: u32, word: u32, next: u32) {
        let insn = Insn(word);
        let state = PpcState {
            pc,
            ..PpcState::default()
        };
        let issue = Issue::new(&state, decode(insn).expect("an instruction"), insn);
        timing.executed(&issue, next);
    }

    /// One after the other. Returns the cycle each is dispatched and completed
    /// in.
    fn straight(timing: &mut Timing, from: u32, words: &[u32]) -> Vec<(u64, u64)> {
        let mut cycles = Vec::new();
        for (i, &word) in words.iter().enumerate() {
            let pc = from + 4 * i as u32;
            step(timing, pc, word, pc + 4);
            cycles.push((timing.dispatch, timing.completed));
        }
        cycles
    }

    fn add(d: u32, a: u32, b: u32) -> u32 {
        0x7C00_0214 | d << 21 | a << 16 | b << 11
    }

    fn fadd(d: u32, a: u32, b: u32) -> u32 {
        0xFC00_002A | d << 21 | a << 16 | b << 11
    }

    /// `cmpwi r<a>,0`
    fn cmpwi(a: u32) -> u32 {
        0x2C00_0000 | a << 16
    }

    const LWZ_R3_R4: u32 = 0x8064_0000;
    /// `beq .+16`
    const BEQ: u32 = 0x4182_0010;
    /// `bdnz .`
    const BDNZ: u32 = 0x4200_0000;

    /// The manual's figure 6-5, "Instruction Timing--Cache Hit", as its text
    /// goes through it.
    #[test]
    fn the_manuals_cache_hit_example() {
        let target = 0x2000;
        let mut timing = Timing::default();
        // "Assume a BTIC hit occurs."
        timing.targets.find(target);
        let mut cycles = straight(
            &mut timing,
            START,
            &[add(3, 4, 5), fadd(1, 2, 3), add(6, 4, 5), fadd(4, 2, 3)],
        );
        let pc = START + 16;
        step(&mut timing, pc, 0x4800_0000 | (target - pc), target);
        cycles.extend(straight(
            &mut timing,
            target,
            &[
                fadd(5, 2, 3),
                fadd(6, 2, 3),
                add(7, 4, 5),
                add(8, 4, 5),
                add(9, 4, 5),
                add(10, 4, 5),
                fadd(7, 2, 3),
                add(11, 4, 5),
                fadd(8, 2, 3),
            ],
        ));
        assert_eq!(
            cycles[..11],
            [
                (1, 2),
                (1, 4),
                (2, 4),
                (2, 5),
                // 4 is the branch, 5 is not executed.
                (3, 6),
                (5, 8),
                (5, 8),
                (6, 9),
                (6, 9),
                (7, 10),
                (7, 11),
            ]
        );
        // "The completion queue is full, instructions 13 and 14 cannot be
        // dispatched" in cycle 8.
        assert_eq!((cycles[11].0, cycles[12].0), (9, 9));
    }

    /// Figure 6-10, "Branch Instruction Timing", from its cycle 1 on: the
    /// second branch depends on the `mulhw` and is predicted wrongly.
    #[test]
    fn the_manuals_misprediction_example() {
        let mut timing = Timing::default();
        // add, add, and a branch that counts and isn't taken.
        straight(&mut timing, START, &[add(3, 4, 5), add(6, 4, 5), BDNZ]);
        assert_eq!(timing.dispatch, 2, "after the two adds");
        // mulhw. r3,r4,r5, then beq, which history says is taken.
        let branch = START + 16;
        timing.history[branch as usize / 4 % HISTORY] = 3;
        let executed = straight(&mut timing, START + 12, &[0x7C64_2897, BEQ]);
        assert_eq!(executed[0].0, 2, "with the branch before it");
        assert_eq!(timing.cr[0], 4, "writes back in cycle 4");
        // The instruction after it is in the queue in cycle 6.
        assert_eq!(straight(&mut timing, branch + 4, &[fadd(1, 2, 3)])[0].0, 7);
    }

    #[test]
    fn two_independent_instructions_take_a_cycle_and_dependent_ones_two() {
        let run = |words: [u32; 4]| {
            let mut timing = Timing::default();
            straight(&mut timing, START, &words.repeat(25));
            timing.take_cycles()
        };
        let independent = run([add(3, 1, 2), add(4, 1, 2), add(5, 1, 2), add(6, 1, 2)]);
        let dependent = run([add(3, 3, 2), add(3, 3, 2), add(3, 3, 2), add(3, 3, 2)]);
        assert_eq!(independent, 51);
        assert_eq!(dependent, 101);
    }

    #[test]
    fn a_loads_result_is_there_after_two_cycles() {
        let mut timing = Timing::default();
        let after = |timing: &mut Timing, words: &[u32]| {
            straight(timing, START, words);
            timing.gpr[6]
        };
        let used = after(&mut timing, &[LWZ_R3_R4, add(6, 3, 3)]);
        let not_used = after(&mut Timing::default(), &[LWZ_R3_R4, add(6, 5, 5)]);
        assert_eq!((used, not_used), (4, 2));
    }

    #[test]
    fn divisions_wait_for_each_other_and_multiplications_go_by_the_factor() {
        // divw r3,r4,r5
        let mut timing = Timing::default();
        let cycles = straight(&mut timing, START, &[0x7C64_2BD6, 0x7CC4_2BD6]);
        assert_eq!(cycles, [(1, 20), (20, 39)]);

        for (factor, signed, unsigned) in [
            (0u32, 2, 2),
            (0x7F, 2, 2),
            (0x80, 3, 3),
            (0x7FFF, 3, 3),
            (0x0080_0000, 5, 5),
            (0x7FFF_FFFF, 5, 5),
            (0x8000_0000, 5, 6),
            (0xFFFF_FFFF, 2, 6),
        ] {
            assert_eq!(multiply_cycles(i64::from(factor as i32)), signed);
            assert_eq!(multiply_cycles(i64::from(factor)), unsigned);
        }
        assert_eq!(multiply_cycles(-32768), 3, "the most mulli has");
    }

    #[test]
    fn an_add_with_carry_waits_for_all_before_it_to_complete() {
        // addc r3,r4,r5; adde r6,r7,r8
        let mut timing = Timing::default();
        let cycles = straight(&mut timing, START, &[0x7C64_2814, 0x7CC7_4114]);
        assert_eq!(cycles, [(1, 2), (1, 4)]);
    }

    #[test]
    fn a_loop_branch_is_folded_and_predicted_once_seen() {
        // loop: cmpwi r3,0; bne loop
        const BNE_BACK: u32 = 0x4082_FFFC;
        let mut timing = Timing::default();
        let mut last = 0;
        let mut each = Vec::new();
        for _ in 0..8 {
            step(&mut timing, START, cmpwi(3), START + 4);
            step(&mut timing, START + 4, BNE_BACK, START);
            each.push(timing.dispatch - last);
            last = timing.dispatch;
        }
        // Not taken is what a new entry says: the first is mispredicted. After
        // that, once the target is cached, a turn takes one cycle.
        assert!(each[1] > 2, "{each:?}");
        assert_eq!(each[4..], [1; 4], "{each:?}");
    }

    /// "In which case one instruction is fetched" (UM 6.4.1.3).
    #[test]
    fn a_loop_at_the_end_of_a_cache_block_takes_longer() {
        let turns = |start: u32| {
            let mut timing = Timing::default();
            for _ in 0..100 {
                step(&mut timing, start, add(3, 3, 4), start + 4);
                step(&mut timing, start + 4, BDNZ | 0xFFFC, start);
            }
            timing.take_cycles()
        };
        assert!((100..110).contains(&turns(START)));
        assert!((200..210).contains(&turns(START + 28)));
    }

    #[test]
    fn a_return_waits_for_the_link_register() {
        // mtlr r0; blr; to an add.
        let mut timing = Timing::default();
        step(&mut timing, START, 0x7C08_03A6, START + 4);
        step(&mut timing, START + 4, 0x4E80_0020, 0x2000);
        // Executed in 1, there in 3, the target fetched in 5.
        assert_eq!(straight(&mut timing, 0x2000, &[add(3, 4, 5)])[0].0, 6);
    }

    #[test]
    fn a_branch_to_itself_takes_time() {
        let mut timing = Timing::default();
        for _ in 0..1000 {
            step(&mut timing, START, 0x4800_0000, START);
        }
        assert!((1000..1010).contains(&timing.take_cycles()));
        assert_eq!(timing.take_cycles(), 0, "given once");
        assert_eq!(timing.instructions(), 1000);
    }

    #[test]
    fn a_double_across_eight_bytes_takes_longer() {
        assert_eq!((memory(0x1000, 8).busy, memory(0x1004, 8).busy), (1, 2));
        assert_eq!((memory(0x1004, 4).busy, memory(0x1006, 4).busy), (1, 2));
        assert_eq!(memory(0x1007, 1).busy, 1);
    }

    /// Every instruction there is can be counted, and time doesn't go back.
    #[test]
    fn every_instruction_has_a_cost() {
        let mut timing = Timing::default();
        let mut time = 0;
        let mut seen = std::collections::HashSet::new();
        for opcode in 0..64 {
            for extended in 0..1024 {
                let word = opcode << 26 | 3 << 21 | 4 << 16 | 5 << 11 | extended << 1 | 1;
                let Some(op) = decode(Insn(word)) else {
                    continue;
                };
                seen.insert(op);
                step(&mut timing, START, word, START + 4);
                assert!(timing.time >= time);
                time = timing.time;
            }
        }
        assert_eq!(seen.len(), 181, "all that `Op` has");
    }
}
