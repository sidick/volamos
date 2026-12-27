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
//! Where `r1` was last is each [`Stack`]'s, and stays with it while other code
//! runs, so nothing is lost when a task or the 68k has its turn. It is noticed
//! before the next instruction. That is too late for the one instruction that
//! stores beyond the red zone: `stwu r1,-N(r1)` (or `stwux`) makes a frame and
//! stores the link to the one before in it. So this looks at those before they
//! run.
//!
//! When `r1` goes up, frames have been left only if the links lead from where
//! it was to where it is. If not, it is
//!
//! - half of a value that takes two instructions,
//! - a stack for a coroutine, say, in an array of a frame that is still in use,
//!   or
//! - the end of an array of variable size, and of a frame without a link, which
//!   are missed. The next frame that is left there makes up for it.
//!
//! On a stack the program has made itself, in a frame or elsewhere, nothing is
//! checked: where it ends is not known.
//!
//! As the bytes just below `r1` may be in use, those of a frame that has been
//! left keep what they had there. So `--sanitize-uninit` doesn't notice that a
//! new frame reads them.
//!
//! # Return addresses
//!
//! `bl` leaves the return address in `lr`, and a function that calls others
//! saves it where it wants. So a [`Call`] has the value of `r1` and the
//! address, and the first place that address is stored to; so has code that the
//! runtime starts, which returns to one of its stubs. At a `blr` it is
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
pub(super) struct Calls {
    calls: VecDeque<Call>,
    /// See [`Self::starts`].
    starts: bool,
}

impl Calls {
    /// The runtime has set the registers for a function to start, with a return
    /// address in `lr`.
    pub(super) fn starts(&mut self) {
        self.starts = true;
    }

    fn push(&mut self, sp: u32, return_address: u32) {
        self.drop_below(sp);
        if self.calls.len() == MAX_CALLS {
            self.calls.pop_front();
        }
        self.calls.push_back(Call {
            sp,
            return_address,
            slot: None,
        });
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.calls.len()
    }

    /// `ChangeStack` has moved the part of the stack in use.
    pub(super) fn moved(&mut self, moved: impl Fn(u32) -> u32) {
        for call in &mut self.calls {
            call.sp = moved(call.sp);
            call.slot = call.slot.map(&moved);
        }
    }

    /// Those whose frames are gone are over, however that came.
    fn drop_below(&mut self, sp: u32) {
        while self.calls.back().is_some_and(|call| call.sp < sp) {
            self.calls.pop_back();
        }
    }
}

impl Stack {
    /// `r1` is, or is going to be, `sp`, which is on this stack.
    fn track<M: AddressSpace + ?Sized>(&mut self, mem: &mut M, sp: u32) {
        let start = self.block.start;
        let limit = |sp: u32| sp.saturating_sub(RED_ZONE).max(start);
        let new = limit(sp);
        let before = match self.tracked {
            None => start,
            Some(before) if sp > before && !self.leads_to(mem, before, sp) => return,
            Some(before) => limit(before),
        };
        let Some(shadow) = mem.shadow_mut() else {
            return;
        };
        self.tracked = Some(sp);
        if new < before {
            shadow.revive_stack(new, before - new);
        } else {
            shadow.mark_unaddressable(before, new - before, PoisonReason::BelowStackPointer);
        }
    }

    /// Whether the frame at `sp` is one that the links lead to from the one at
    /// `frame`.
    fn leads_to<M: AddressSpace + ?Sized>(&self, mem: &M, mut frame: u32, sp: u32) -> bool {
        while frame < sp {
            let caller = peek(mem, frame);
            if caller <= frame || caller > self.block.end - 4 {
                return false;
            }
            frame = caller;
        }
        frame == sp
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
        if std::mem::take(&mut self.calls.starts) {
            self.calls.push(sp, state.lr & !3);
        }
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

    /// It has run, and the next is one of the runtime's stubs. A function of the
    /// library's returns by itself.
    pub(super) fn after_to_stub<M: AddressSpace>(
        &mut self,
        mem: &mut M,
        seen: &Seen,
        state: &PpcState,
    ) {
        match seen.kind {
            Kind::Return => self.returned(mem, seen),
            Kind::Call => {}
            // A jump there, in a function that is only for that: it has been
            // called, and the library's returns to the caller.
            Kind::Other => {
                let called =
                    |call: &Call| call.sp == state.gpr[1] && call.return_address == state.lr & !3;
                self.calls.drop_below(state.gpr[1]);
                if self.calls.calls.back().is_some_and(called) {
                    self.calls.calls.pop_back();
                }
            }
        }
    }

    /// It has run, and the next is one of the program's.
    pub(super) fn after<M: AddressSpace>(&mut self, mem: &mut M, seen: &Seen, pc: u32) {
        let next = seen.pc.wrapping_add(4);
        if pc == next {
            // Not taken, or only for the address.
            return;
        }
        match seen.kind {
            Kind::Call => self.calls.push(seen.sp, next),
            Kind::Return => self.returned(mem, seen),
            Kind::Other => {}
        }
    }

    /// A `blr` has gone to `seen.lr`.
    fn returned<M: AddressSpace>(&mut self, mem: &mut M, seen: &Seen) {
        self.calls.drop_below(seen.sp);
        let calls = &mut self.calls.calls;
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
        let recent = self.calls.calls.iter_mut().rev().take(RECENT);
        for call in recent {
            if call.return_address == value {
                call.slot.get_or_insert(address);
                return;
            }
        }
    }
}

/// Not a read of the program's, for the sanitizer to judge.
fn peek<M: AddressSpace + ?Sized>(mem: &M, address: u32) -> u32 {
    u32::from_be_bytes(std::array::from_fn(|i| {
        mem.peek_u8(address.wrapping_add(i as u32))
    }))
}
