//! What each instruction does: PEM chapter 8, under the mnemonic in question.

use crate::decode::{Insn, Op};
use crate::{PpcState, Stop, XER_CA, XER_MASK, XER_OV, XER_SO};

/// `BO` bits (PEM 4.2.4.2, table 4-20), as values of the 5-bit field: don't
/// look at the condition; the condition wanted; don't touch CTR; whether CTR
/// must have become 0.
const BO_ANY_CONDITION: usize = 0b10000;
const BO_CONDITION: usize = 0b01000;
const BO_NO_CTR: usize = 0b00100;
const BO_CTR_ZERO: usize = 0b00010;

/// Special-purpose register numbers a user-mode program has here.
const SPR_XER: u32 = 1;
const SPR_LR: u32 = 8;
const SPR_CTR: u32 = 9;

/// A rotate instruction's mask: ones from bit `mb` to bit `me`, around the end
/// of the word if `mb` is the later.
#[inline]
fn mask(mb: u32, me: u32) -> u32 {
    let from = u32::MAX >> mb;
    let to = u32::MAX << (31 - me);
    if mb <= me { from & to } else { from | to }
}

impl PpcState {
    /// `(rA|0)`: a register, but 0 for r0.
    #[inline]
    fn a_or_zero(&self, insn: Insn) -> u32 {
        match insn.a() {
            0 => 0,
            a => self.gpr[a],
        }
    }

    /// CR bit `bit`, 0 being the most significant.
    #[inline]
    fn cr_bit(&self, bit: usize) -> bool {
        self.cr & (0x8000_0000 >> bit) != 0
    }

    #[inline]
    fn set_cr_bit(&mut self, bit: usize, value: bool) {
        let mask = 0x8000_0000 >> bit;
        self.cr = if value {
            self.cr | mask
        } else {
            self.cr & !mask
        };
    }

    /// Sets the four bits of CR field `field`.
    #[inline]
    fn set_cr_field(&mut self, field: u32, value: u32) {
        let shift = 28 - 4 * field;
        self.cr = self.cr & !(0xF << shift) | value << shift;
    }

    /// Sets CR field `field` to how `a` compares with `b`, and SO.
    #[inline]
    fn compare<T: Ord>(&mut self, field: u32, a: T, b: T) {
        let relation = match a.cmp(&b) {
            std::cmp::Ordering::Less => 0b1000,
            std::cmp::Ordering::Greater => 0b0100,
            std::cmp::Ordering::Equal => 0b0010,
        };
        let so = u32::from(self.xer & XER_SO != 0);
        self.set_cr_field(field, relation | so);
    }

    /// The end of an instruction with an `Rc` bit: `result` into register
    /// `to`, and if asked its comparison with 0 into CR0. After XER is set:
    /// CR0 has the new SO.
    #[inline]
    fn result(&mut self, insn: Insn, to: usize, result: u32) {
        self.gpr[to] = result;
        if insn.rc() {
            self.compare(0, result as i32, 0);
        }
    }

    #[inline]
    fn set_carry(&mut self, carry: bool) {
        self.xer = self.xer & !XER_CA | if carry { XER_CA } else { 0 };
    }

    /// The end of an instruction with an `OE` bit too.
    #[inline]
    fn result_oe(&mut self, insn: Insn, result: u32, overflow: bool) {
        if insn.oe() {
            self.xer = if overflow {
                self.xer | XER_OV | XER_SO
            } else {
                self.xer & !XER_OV
            };
        }
        self.result(insn, insn.d(), result);
    }

    /// `a + b + carry_in`: every add and subtract instruction is this one,
    /// subtraction with the complement of what it takes away.
    #[inline]
    fn add(&mut self, insn: Insn, a: u32, b: u32, carry_in: bool, set_carry: bool) {
        let sum = u64::from(a) + u64::from(b) + u64::from(carry_in);
        let result = sum as u32;
        if set_carry {
            self.set_carry(sum >> 32 != 0);
        }
        // Two of one sign, and a result of the other.
        let overflow = (a ^ result) & (b ^ result) & 0x8000_0000 != 0;
        self.result_oe(insn, result, overflow);
    }

    /// A shift right with sign: `amount` of 32 or more leaves only sign bits.
    /// Carry is whether a negative number lost any ones, for `addze` to make
    /// a division of it.
    #[inline]
    fn shift_right_algebraic(&mut self, insn: Insn, amount: u32) {
        let value = self.gpr[insn.d()] as i32;
        let shifted = i64::from(value) >> amount;
        self.set_carry(value < 0 && shifted << amount != i64::from(value));
        self.result(insn, insn.a(), shifted as u32);
    }

    /// Whether a conditional branch is taken, counting CTR down if its `BO`
    /// says so.
    #[inline]
    fn branch_condition(&mut self, insn: Insn) -> bool {
        let bo = insn.d();
        let ctr_ok = bo & BO_NO_CTR != 0 || {
            self.ctr = self.ctr.wrapping_sub(1);
            (self.ctr == 0) == (bo & BO_CTR_ZERO != 0)
        };
        let condition_ok =
            bo & BO_ANY_CONDITION != 0 || self.cr_bit(insn.a()) == (bo & BO_CONDITION != 0);
        ctr_ok && condition_ok
    }

    /// Executes `insn`, which is an `op`, and moves `pc` on. On `Err` nothing
    /// has changed.
    #[inline]
    pub(crate) fn execute(&mut self, op: Op, insn: Insn) -> Result<(), Stop> {
        let (d, a, b) = (insn.d(), insn.a(), insn.b());
        let (ra, rb) = (self.gpr[a], self.gpr[b]);
        // The logical, rotate and shift instructions go from rS to rA.
        let rs = self.gpr[d];
        let ca = self.xer & XER_CA != 0;
        let next = self.pc.wrapping_add(4);
        let mut target = next;

        match op {
            Op::Addi => self.gpr[d] = self.a_or_zero(insn).wrapping_add(insn.simm()),
            Op::Addis => self.gpr[d] = self.a_or_zero(insn).wrapping_add(insn.uimm() << 16),
            Op::Addic | Op::AddicDot | Op::Subfic => {
                let (x, carry_in) = match op {
                    Op::Subfic => (!ra, 1),
                    _ => (ra, 0),
                };
                let sum = u64::from(x) + u64::from(insn.simm()) + carry_in;
                self.set_carry(sum >> 32 != 0);
                self.gpr[d] = sum as u32;
                if op == Op::AddicDot {
                    self.compare(0, sum as i32, 0);
                }
            }
            Op::Mulli => self.gpr[d] = ra.wrapping_mul(insn.simm()),

            Op::Add => self.add(insn, ra, rb, false, false),
            Op::Addc => self.add(insn, ra, rb, false, true),
            Op::Adde => self.add(insn, ra, rb, ca, true),
            Op::Addme => self.add(insn, ra, u32::MAX, ca, true),
            Op::Addze => self.add(insn, ra, 0, ca, true),
            Op::Subf => self.add(insn, !ra, rb, true, false),
            Op::Subfc => self.add(insn, !ra, rb, true, true),
            Op::Subfe => self.add(insn, !ra, rb, ca, true),
            Op::Subfme => self.add(insn, !ra, u32::MAX, ca, true),
            Op::Subfze => self.add(insn, !ra, 0, ca, true),
            Op::Neg => self.add(insn, !ra, 0, true, false),

            Op::Mullw => {
                let product = i64::from(ra as i32) * i64::from(rb as i32);
                let overflow = i32::try_from(product).is_err();
                self.result_oe(insn, product as u32, overflow);
            }
            Op::Mulhw => {
                let product = i64::from(ra as i32) * i64::from(rb as i32);
                self.result(insn, d, (product >> 32) as u32);
            }
            Op::Mulhwu => {
                let product = u64::from(ra) * u64::from(rb);
                self.result(insn, d, (product >> 32) as u32);
            }
            // The manual leaves the result of a division by 0, and of
            // -2^31 / -1, undefined. Here it is the dividend's sign bit all
            // over, and 0 for the unsigned one.
            Op::Divw => {
                let quotient = (ra as i32).checked_div(rb as i32);
                let undefined = (ra as i32) >> 31;
                self.result_oe(
                    insn,
                    quotient.unwrap_or(undefined) as u32,
                    quotient.is_none(),
                );
            }
            Op::Divwu => {
                let quotient = ra.checked_div(rb);
                self.result_oe(insn, quotient.unwrap_or(0), quotient.is_none());
            }

            Op::Cmpi => self.compare(insn.crf_d(), ra as i32, insn.simm() as i32),
            Op::Cmpli => self.compare(insn.crf_d(), ra, insn.uimm()),
            Op::Cmp => self.compare(insn.crf_d(), ra as i32, rb as i32),
            Op::Cmpl => self.compare(insn.crf_d(), ra, rb),

            Op::Ori => self.gpr[a] = rs | insn.uimm(),
            Op::Oris => self.gpr[a] = rs | insn.uimm() << 16,
            Op::Xori => self.gpr[a] = rs ^ insn.uimm(),
            Op::Xoris => self.gpr[a] = rs ^ insn.uimm() << 16,
            Op::AndiDot | Op::AndisDot => {
                let mask = match op {
                    Op::AndisDot => insn.uimm() << 16,
                    _ => insn.uimm(),
                };
                self.gpr[a] = rs & mask;
                self.compare(0, self.gpr[a] as i32, 0);
            }
            Op::And => self.result(insn, a, rs & rb),
            Op::Andc => self.result(insn, a, rs & !rb),
            Op::Or => self.result(insn, a, rs | rb),
            Op::Orc => self.result(insn, a, rs | !rb),
            Op::Xor => self.result(insn, a, rs ^ rb),
            Op::Eqv => self.result(insn, a, !(rs ^ rb)),
            Op::Nand => self.result(insn, a, !(rs & rb)),
            Op::Nor => self.result(insn, a, !(rs | rb)),
            Op::Extsb => self.result(insn, a, rs as i8 as u32),
            Op::Extsh => self.result(insn, a, rs as i16 as u32),
            Op::Cntlzw => self.result(insn, a, rs.leading_zeros()),

            Op::Rlwinm => {
                let rotated = rs.rotate_left(b as u32);
                self.result(insn, a, rotated & mask(insn.mb(), insn.me()));
            }
            Op::Rlwnm => {
                let rotated = rs.rotate_left(rb & 31);
                self.result(insn, a, rotated & mask(insn.mb(), insn.me()));
            }
            Op::Rlwimi => {
                let mask = mask(insn.mb(), insn.me());
                let rotated = rs.rotate_left(b as u32);
                self.result(insn, a, rotated & mask | ra & !mask);
            }

            // Six bits of the shift count matter: 32 to 63 shift all out.
            Op::Slw => self.result(insn, a, rs.checked_shl(rb & 63).unwrap_or(0)),
            Op::Srw => self.result(insn, a, rs.checked_shr(rb & 63).unwrap_or(0)),
            Op::Sraw => self.shift_right_algebraic(insn, (rb & 63).min(32)),
            Op::Srawi => self.shift_right_algebraic(insn, b as u32),

            Op::Crand => self.set_cr_bit(d, self.cr_bit(a) & self.cr_bit(b)),
            Op::Crandc => self.set_cr_bit(d, self.cr_bit(a) & !self.cr_bit(b)),
            Op::Creqv => self.set_cr_bit(d, self.cr_bit(a) == self.cr_bit(b)),
            Op::Crnand => self.set_cr_bit(d, !(self.cr_bit(a) & self.cr_bit(b))),
            Op::Crnor => self.set_cr_bit(d, !(self.cr_bit(a) | self.cr_bit(b))),
            Op::Cror => self.set_cr_bit(d, self.cr_bit(a) | self.cr_bit(b)),
            Op::Crorc => self.set_cr_bit(d, self.cr_bit(a) | !self.cr_bit(b)),
            Op::Crxor => self.set_cr_bit(d, self.cr_bit(a) != self.cr_bit(b)),
            Op::Mcrf => self.set_cr_field(insn.crf_d(), self.cr >> (28 - 4 * insn.crf_s()) & 0xF),
            Op::Mcrxr => {
                self.set_cr_field(insn.crf_d(), self.xer >> 28);
                self.xer &= 0x0FFF_FFFF;
            }
            Op::Mfcr => self.gpr[d] = self.cr,
            Op::Mtcrf => {
                for field in (0..8).filter(|field| insn.crm() & 0x80 >> field != 0) {
                    self.set_cr_field(field, rs >> (28 - 4 * field) & 0xF);
                }
            }

            Op::Mfspr => {
                self.gpr[d] = match insn.spr() {
                    SPR_XER => self.xer,
                    SPR_LR => self.lr,
                    SPR_CTR => self.ctr,
                    _ => return Err(Stop::Unsupported(op, insn)),
                }
            }
            Op::Mtspr => match insn.spr() {
                SPR_XER => self.xer = rs & XER_MASK,
                SPR_LR => self.lr = rs,
                SPR_CTR => self.ctr = rs,
                _ => return Err(Stop::Unsupported(op, insn)),
            },

            Op::B => {
                let base = if insn.aa() { 0 } else { self.pc };
                target = base.wrapping_add(insn.li());
            }
            Op::Bc => {
                if self.branch_condition(insn) {
                    let base = if insn.aa() { 0 } else { self.pc };
                    target = base.wrapping_add(insn.bd());
                }
            }
            Op::Bclr => {
                if self.branch_condition(insn) {
                    target = self.lr & !3;
                }
            }
            // Counting CTR down here is an invalid form (PEM, bcctr).
            Op::Bcctr if d & BO_NO_CTR == 0 => return Err(Stop::Illegal(insn)),
            Op::Bcctr => {
                if self.branch_condition(insn) {
                    target = self.ctr & !3;
                }
            }

            _ => return Err(Stop::Unsupported(op, insn)),
        }

        // Taken or not (PEM, bc); after a bclr has read the old one.
        if insn.lk() && matches!(op, Op::B | Op::Bc | Op::Bclr | Op::Bcctr) {
            self.lr = next;
        }
        self.pc = target;
        Ok(())
    }
}
