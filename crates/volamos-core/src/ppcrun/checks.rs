//! What the sanitizer (`--sanitize`) checks of PowerPC code besides its memory
//! accesses, which go through [`crate::sanitize::ShadowMap`] as any do: the
//! same two things as for the 68k (see that module's doc), but by what the
//! PowerPC's ABIs do.
//!
//! # Below the stack pointer
//!
//! What is below `r1` is dead, except for [`RED_ZONE`] bytes: a function may
//! save registers there before it makes its frame, or load them after it has
//! left that. PowerOpen has 220 bytes for that, those of all the registers a
//! function must keep; PiStorm's library leaves 256 alone.
//!
//! The limit is each [`Stack`]'s, and stays with it while other code runs, so
//! nothing is lost when a task or the 68k has its turn. It moves with `r1`,
//! before the next instruction. That is too late for the one instruction that
//! stores beyond it: `stwu r1,-N(r1)` (or `stwux`) makes a frame and stores the
//! link to the one before in it. So this looks at those before they run.
//!
//! On a stack the program has made itself nothing is checked: where it ends is
//! not known.
//!
//! As the bytes just below `r1` may be in use, those of a frame that has been
//! left keep what they had there. So `--sanitize-uninit` doesn't notice that a
//! new frame reads them.
//!
//! # Return addresses
//!
//! `bl` leaves the return address in `lr`, and a function that calls others
//! saves it where it wants. So a [`Call`] has the value of `r1` and the
//! address, and the first place that address is stored to. At a `blr` it is
//! an overwritten return address if
//!
//! - `r1` is what it was at the call,
//! - the code goes to somewhere else, and
//! - that is what is now where the address was stored.
//!
//! All else that ends a call without its return is no mistake: `longjmp`, a
//! `blr` as a computed jump, and `bl` only for the address of the next
//! instruction.

use std::collections::VecDeque;

use volamos_ppc::{Ppc, PpcState};

use super::{PpcTask, Stack};
use crate::memory::AddressSpace;
use crate::sanitize::PoisonReason;

/// Bytes below `r1` that a function may use.
const RED_ZONE: u32 = 256;

/// The most calls that are remembered: of a deeper recursion, the innermost.
const MAX_CALLS: usize = 0x1_0000;

/// How many of the innermost calls a stored value is compared with. More than
/// one, for functions with a `bl` that is no call before they save `lr`.
const RECENT: usize = 4;

/// A call that hasn't returned.
struct Call {
    sp: u32,
    return_address: u32,
    /// Where that was stored first.
    slot: Option<u32>,
}

/// The calls that a task's code is in, the innermost last.
#[derive(Default)]
pub(super) struct Calls(VecDeque<Call>);

impl Calls {
    /// `ChangeStack` has moved the part of the stack in use.
    pub(super) fn moved(&mut self, moved: impl Fn(u32) -> u32) {
        for call in &mut self.0 {
            call.sp = moved(call.sp);
            call.slot = call.slot.map(&moved);
        }
    }

    /// Those whose frames are gone are over, however that came.
    fn drop_below(&mut self, sp: u32) {
        while self.0.back().is_some_and(|call| call.sp < sp) {
            self.0.pop_back();
        }
    }
}

impl Stack {
    /// `r1` is, or is going to be, `sp`, which is on this stack.
    fn track<M: AddressSpace + ?Sized>(&mut self, mem: &mut M, sp: u32) {
        let Some(shadow) = mem.shadow_mut() else {
            return;
        };
        let start = self.block.start;
        let limit = sp.saturating_sub(RED_ZONE).max(start);
        let before = self.live_from.replace(limit).unwrap_or(start);
        if limit < before {
            shadow.revive_stack(limit, before - limit);
        } else if limit > before {
            shadow.mark_unaddressable(before, limit - before, PoisonReason::BelowStackPointer);
        }
    }
}

/// [`Stack::track`] for the one of these that `sp` is on, if any.
fn track<M: AddressSpace + ?Sized>(stacks: &mut [Stack], mem: &mut M, sp: u32) {
    let mut stacks = stacks.iter_mut();
    if let Some(stack) = stacks.find(|stack| stack.block.contains(&sp)) {
        stack.track(mem, sp);
    }
}

impl PpcTask {
    /// The runtime is going to make a frame at `sp`.
    pub(super) fn make_frame<M: AddressSpace + ?Sized>(&mut self, mem: &mut M, sp: u32) {
        track(&mut self.stacks, mem, sp);
    }
}

/// What an instruction may be that these checks are about.
enum Kind {
    /// `bl` and all others that set `lr`.
    Call,
    /// `blr`, conditional or not.
    Return,
    Other,
}

/// Checks a task's code one instruction at a time.
pub(super) struct Checks<'a> {
    stacks: &'a mut [Stack],
    calls: &'a mut Calls,
    /// The value of `r1` that the stacks have been told.
    sp: Option<u32>,
}

/// The instruction that [`Checks::before`] has seen.
pub(super) struct Seen {
    kind: Kind,
    pc: u32,
    sp: u32,
    lr: u32,
}

impl<'a> Checks<'a> {
    /// With the processor, which is the task's too.
    pub(super) fn of(pair: &'a mut PpcTask) -> (&'a mut Ppc, Self) {
        let checks = Self {
            stacks: &mut pair.stacks,
            calls: &mut pair.calls,
            sp: None,
        };
        (&mut pair.cpu, checks)
    }

    /// The instruction at `pc` is the next.
    pub(super) fn before<M: AddressSpace>(&mut self, mem: &mut M, state: &PpcState) -> Seen {
        let sp = state.gpr[1];
        if self.sp.replace(sp) != Some(sp) {
            track(self.stacks, mem, sp);
        }
        let insn = peek(mem, state.pc);
        let a = (insn >> 16 & 31) as usize;
        let extended = insn >> 1 & 0x3FF;
        let address = || {
            let base = if a == 0 { 0 } else { state.gpr[a] };
            base.wrapping_add(insn as i16 as u32)
        };
        let mut kind = Kind::Other;
        match insn >> 26 {
            // stw, stwu
            36 | 37 => {
                let address = address();
                self.stored(state.gpr[(insn >> 21 & 31) as usize], address);
                if insn >> 26 == 37 && a == 1 && address < sp {
                    track(self.stacks, mem, address);
                }
            }
            // stwux
            31 if extended == 183 && a == 1 => {
                let address = sp.wrapping_add(state.gpr[(insn >> 11 & 31) as usize]);
                if address < sp {
                    track(self.stacks, mem, address);
                }
            }
            // bc, b
            16 | 18 if insn & 1 != 0 => kind = Kind::Call,
            // bclr, bcctr
            19 if matches!(extended, 16 | 528) && insn & 1 != 0 => kind = Kind::Call,
            19 if extended == 16 => kind = Kind::Return,
            _ => {}
        }
        Seen {
            kind,
            pc: state.pc,
            sp,
            lr: state.lr & !3,
        }
    }

    /// It has run, and not called one of the library's functions, which would
    /// have returned by itself.
    pub(super) fn after<M: AddressSpace>(&mut self, mem: &mut M, seen: &Seen, pc: u32) {
        let next = seen.pc.wrapping_add(4);
        if pc == next {
            // Not taken, or only for the address.
            return;
        }
        match seen.kind {
            Kind::Call => {
                self.calls.drop_below(seen.sp);
                if self.calls.0.len() == MAX_CALLS {
                    self.calls.0.pop_front();
                }
                self.calls.0.push_back(Call {
                    sp: seen.sp,
                    return_address: next,
                    slot: None,
                });
            }
            Kind::Return => self.returned(mem, seen),
            Kind::Other => {}
        }
    }

    /// A `blr` has gone to `seen.lr`.
    fn returned<M: AddressSpace>(&mut self, mem: &mut M, seen: &Seen) {
        self.calls.drop_below(seen.sp);
        let calls = &mut self.calls.0;
        // Several, if functions without a frame call others.
        let here = || {
            (0..calls.len())
                .rev()
                .take_while(|&n| calls[n].sp == seen.sp)
        };
        if let Some(n) = here().find(|&n| calls[n].return_address == seen.lr) {
            calls.truncate(n);
            return;
        }
        let overwritten = here().find_map(|n| {
            let slot = calls[n].slot?;
            (peek(mem, slot) & !3 == seen.lr).then_some((n, slot))
        });
        if let Some((n, slot)) = overwritten {
            let expected = calls[n].return_address;
            calls.truncate(n);
            if let Some(shadow) = mem.shadow_mut() {
                shadow.return_address_overwritten(slot, expected, seen.lr);
            }
        }
    }

    fn stored(&mut self, value: u32, address: u32) {
        let recent = self.calls.0.iter_mut().rev().take(RECENT);
        for call in recent {
            if call.return_address == value {
                call.slot.get_or_insert(address);
                return;
            }
        }
    }
}

/// Not a read of the program's, for the sanitizer to judge.
fn peek<M: AddressSpace>(mem: &M, address: u32) -> u32 {
    u32::from_be_bytes(std::array::from_fn(|i| {
        mem.peek_u8(address.wrapping_add(i as u32))
    }))
}
