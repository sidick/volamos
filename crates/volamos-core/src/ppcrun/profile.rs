//! `--profile` for PowerPC code: what each instruction cost and which function
//! called which, as [`crate::profile`] has them for the 68k.
//!
//! # How calls are followed
//!
//! `bl` leaves the return address in `lr`, and nothing on the stack. So a call
//! is any branch that sets `lr`, unless it goes to the instruction after it,
//! which is how code finds out where it is. It is over when a `blr` goes to its
//! return address. That is the innermost call's, or one's further out with the
//! same `r1` as now, if those in between were left by a `longjmp` or an
//! exception.
//!
//! A program that leaves functions that way over and over must not collect
//! their calls, so those whose `r1` was below that of a new call are over too.
//! Only on the same stack, though: `ChangeStack` moves to another, and so do
//! coroutines. Above where the code was started it can't be the same. So is a
//! call from the same place with the same `r1`: a function that calls itself
//! has to keep its return address somewhere.
//!
//! # Calls by and of the runtime
//!
//! A call of a library function goes to one of the runtime's stubs. It runs in
//! no time, and the code goes on after it. If it goes on somewhere else, the
//! runtime has started a function: that of a `RunPPC`, a task's first, or a
//! callback. If a library call is open then, it is what led there, as when
//! `Run68K` calls 68k code that calls `RunPPC`, and the cost is part of its
//! caller's.
//!
//! # Tasks
//!
//! Each has its own calls, and what one of them costs is measured by what its
//! task has executed. So the turns of other tasks are not in it.

use std::collections::HashMap;
use std::ops::Range;

use crate::profile::{AddrMap, Cost, Costs};

/// A call that hasn't returned.
struct Call {
    entry: u32,
    /// The function it was made from and the address of the call. `None` if
    /// the runtime made it.
    from: Option<(u32, u32)>,
    return_address: u32,
    /// `r1` at the time.
    sp: u32,
    /// What the task had executed.
    start: Cost,
}

/// A library call that hasn't returned.
struct LibraryCall {
    site: u32,
    return_address: u32,
}

#[derive(Default)]
struct Task {
    calls: Vec<Call>,
    library_calls: Vec<LibraryCall>,
    /// Open calls of each function, for recursion.
    open: AddrMap<u32, u32>,
    executed: Cost,
    /// The last instruction went to a stub, or there was none.
    outside: bool,
}

/// An instruction that has been executed.
pub(super) struct Executed {
    pub(super) pc: u32,
    pub(super) insn: u32,
    /// `lr` before it.
    pub(super) lr: u32,
    /// `r1` before it.
    pub(super) sp: u32,
    pub(super) cycles: u64,
    pub(super) next_pc: u32,
}

/// What an instruction may be that this is about.
#[derive(PartialEq)]
enum Kind {
    /// Any branch that sets `lr`.
    Call,
    /// `blr`, conditional or not.
    Return,
    Other,
}

fn kind(insn: u32) -> Kind {
    let to_register = matches!(insn >> 1 & 0x3FF, 16 | 528);
    match insn >> 26 {
        16 | 18 if insn & 1 != 0 => Kind::Call,
        19 if to_register && insn & 1 != 0 => Kind::Call,
        19 if insn >> 1 & 0x3FF == 16 => Kind::Return,
        _ => Kind::Other,
    }
}

/// See the module doc.
#[derive(Default)]
pub(crate) struct Profile {
    costs: Costs,
    /// By `tp_Id`.
    tasks: HashMap<u32, Task>,
}

impl Profile {
    /// `task` has executed an instruction. `stubs`: where library functions
    /// are, and the return addresses of functions the runtime starts.
    pub(super) fn executed(&mut self, task: u32, stubs: &Range<u32>, now: &Executed) {
        let costs = &mut self.costs;
        let task = self.tasks.entry(task).or_insert_with(|| Task {
            outside: true,
            ..Task::default()
        });
        if std::mem::take(&mut task.outside) {
            task.enter(costs, now);
        }
        let cost = Cost {
            instructions: 1,
            cycles: now.cycles,
        };
        costs.executed(now.pc, cost);
        task.executed.add(cost);

        let after = now.pc.wrapping_add(4);
        let next_pc = now.next_pc & !3;
        if next_pc == after {
            return;
        }
        let to_stub = stubs.contains(&next_pc);
        match kind(now.insn) {
            Kind::Call if to_stub => {
                task.library_calls.push(LibraryCall {
                    site: now.pc,
                    return_address: after,
                });
            }
            Kind::Call => {
                task.drop_left(costs, now.pc, now.sp);
                let from = task.calls.last().map(|call| (call.entry, now.pc));
                task.call(costs, from, next_pc, after, now.sp);
            }
            Kind::Return => task.returned(costs, now.lr & !3, now.sp),
            // A jump there in place of a call and a return: the function
            // returns to this one's caller.
            Kind::Other if to_stub => {
                let return_address = now.lr & !3;
                task.returned(costs, return_address, now.sp);
                // Else it was a return by other means than `blr`.
                if return_address != next_pc {
                    task.library_calls.push(LibraryCall {
                        site: now.pc,
                        return_address,
                    });
                }
            }
            Kind::Other => {}
        }
        task.outside = to_stub;
    }

    /// Ends all calls that are open, as the program has, and gives the costs.
    pub(crate) fn finish(mut self) -> Costs {
        for task in self.tasks.values_mut() {
            task.close_from(&mut self.costs, 0);
        }
        self.costs
    }
}

impl Task {
    /// The runtime goes on with the code at `now.pc`.
    fn enter(&mut self, costs: &mut Costs, now: &Executed) {
        let back = |call: &LibraryCall| call.return_address == now.pc;
        if let Some(n) = self.library_calls.iter().rposition(back) {
            self.library_calls.truncate(n);
            return;
        }
        let from = match (self.calls.last(), self.library_calls.last()) {
            (Some(call), Some(library_call)) => Some((call.entry, library_call.site)),
            _ => None,
        };
        self.call(costs, from, now.pc, now.lr & !3, now.sp);
    }

    fn call(
        &mut self,
        costs: &mut Costs,
        from: Option<(u32, u32)>,
        entry: u32,
        return_address: u32,
        sp: u32,
    ) {
        costs.called(from, entry);
        *self.open.entry(entry).or_default() += 1;
        self.calls.push(Call {
            entry,
            from,
            return_address,
            sp,
            start: self.executed,
        });
    }

    /// Ends the calls that were left without a return: see the module doc.
    fn drop_left(&mut self, costs: &mut Costs, site: u32, sp: u32) {
        let started = self.calls.iter().rposition(|call| call.from.is_none());
        let started = started.unwrap_or(0);
        if self.calls.get(started).is_none_or(|call| sp > call.sp) {
            return;
        }
        let kept = self.calls.iter().rposition(|call| call.sp >= sp);
        self.close_from(costs, kept.map_or(0, |n| n + 1));
        let again = |call: &Call| call.from.is_some_and(|(_, from)| from == site);
        let calls = self.calls.iter().enumerate().rev();
        let mut here = calls.take_while(|(_, call)| call.sp == sp);
        if let Some((n, _)) = here.find(|(_, call)| again(call)) {
            self.close_from(costs, n);
        }
    }

    /// A `blr` has gone to `address`.
    fn returned(&mut self, costs: &mut Costs, address: u32, sp: u32) {
        let last = self.calls.len().wrapping_sub(1);
        let innermost = |n: usize| n == last;
        let mut calls = self.calls.iter().enumerate().rev();
        let over = calls
            .find(|&(n, call)| call.return_address == address && (innermost(n) || call.sp == sp));
        if let Some((n, _)) = over {
            self.close_from(costs, n);
        }
    }

    /// Ends the calls from the one with this index on.
    fn close_from(&mut self, costs: &mut Costs, index: usize) {
        while self.calls.len() > index
            && let Some(call) = self.calls.pop()
        {
            let open = self.open.entry(call.entry).or_default();
            *open -= 1;
            let outermost = *open == 0;
            let inclusive = self.executed.since(call.start);
            costs.returned(call.from, call.entry, inclusive, outermost);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::{Edge, Function};

    const STUBS: Range<u32> = 0x100..0x200;
    /// The return address of what the runtime starts, and two functions.
    const END: u32 = 0x100;
    const RUN_68K: u32 = 0x180;

    const BL: u32 = 0x4800_0001;
    const B: u32 = 0x4800_0000;
    const BLR: u32 = 0x4E80_0020;
    const NOP: u32 = 0x6000_0000;

    const MAIN: u32 = 0x1000;
    const F: u32 = 0x2000;
    const G: u32 = 0x3000;

    /// A task's code as it runs: `lr` and `r1` are what the last step left.
    struct Code<'a> {
        profile: &'a mut Profile,
        task: u32,
        pc: u32,
        lr: u32,
        sp: u32,
    }

    impl Code<'_> {
        /// Runs `insn`, which goes to `next_pc`. Each takes 10 cycles.
        fn step(&mut self, insn: u32, next_pc: u32) {
            let now = Executed {
                pc: self.pc,
                insn,
                lr: self.lr,
                sp: self.sp,
                cycles: 10,
                next_pc,
            };
            self.profile.executed(self.task, &STUBS, &now);
            if insn == BL {
                self.lr = self.pc + 4;
            }
            self.pc = next_pc;
        }

        fn nops(&mut self, count: u32) {
            for _ in 0..count {
                self.step(NOP, self.pc + 4);
            }
        }

        fn call(&mut self, to: u32) {
            self.step(BL, to);
        }

        fn ret(&mut self, to: u32) {
            self.lr = to;
            self.step(BLR, to);
        }
    }

    /// The runtime starts [`MAIN`].
    fn start(profile: &mut Profile, task: u32) -> Code<'_> {
        Code {
            profile,
            task,
            pc: MAIN,
            lr: END,
            sp: 0x9000,
        }
    }

    fn function(calls: u64, instructions: u64) -> Function {
        Function {
            calls,
            inclusive: Cost {
                instructions,
                cycles: 10 * instructions,
            },
        }
    }

    fn edge(calls: u64, instructions: u64) -> Edge {
        let Function { calls, inclusive } = function(calls, instructions);
        Edge { calls, inclusive }
    }

    #[test]
    fn functions_without_a_frame_are_told_apart_by_their_return_addresses() {
        let mut profile = Profile::default();
        let mut code = start(&mut profile, 1);
        code.call(F);
        code.nops(1);
        code.call(G);
        code.nops(2);
        code.ret(F + 8);
        code.ret(MAIN + 4);
        code.nops(1);
        code.ret(END);
        let costs = profile.finish();
        assert_eq!(costs.total(), function(1, 9).inclusive);
        assert_eq!(costs.functions()[&MAIN], function(1, 9));
        assert_eq!(costs.functions()[&F], function(1, 6));
        assert_eq!(costs.functions()[&G], function(1, 3));
        assert_eq!(costs.edges()[&(MAIN, MAIN, F)], edge(1, 6));
        assert_eq!(costs.edges()[&(F, F + 4, G)], edge(1, 3));
        assert_eq!(costs.edges().len(), 2);
    }

    #[test]
    fn a_branch_to_the_next_instruction_for_its_address_is_no_call() {
        let mut profile = Profile::default();
        let mut code = start(&mut profile, 1);
        code.call(MAIN + 4);
        code.ret(END);
        let costs = profile.finish();
        assert_eq!(costs.functions().len(), 1);
        assert_eq!(costs.functions()[&MAIN], function(1, 2));
    }

    #[test]
    fn recursion_counts_inclusive_cost_once() {
        let mut profile = Profile::default();
        let mut code = start(&mut profile, 1);
        code.call(F);
        code.sp -= 64;
        code.call(F);
        code.nops(1);
        code.ret(F + 4);
        code.sp += 64;
        code.ret(MAIN + 4);
        code.ret(END);
        let costs = profile.finish();
        assert_eq!(costs.functions()[&F], function(2, 4));
        assert_eq!(costs.edges()[&(F, F, F)], edge(1, 2));
    }

    /// `Run68K` calls 68k code, which calls `RunPPC`; the first runs on after.
    #[test]
    fn a_function_the_runtime_starts_in_a_library_call_is_its_callers() {
        let mut profile = Profile::default();
        let mut code = start(&mut profile, 1);
        code.call(F);
        code.call(RUN_68K);
        let back = (code.lr, code.sp);
        (code.pc, code.lr, code.sp) = (G, END, 0x8000);
        code.nops(4);
        code.ret(END);
        (code.pc, code.sp) = back;
        code.nops(1);
        code.ret(MAIN + 4);
        code.ret(END);
        let costs = profile.finish();
        assert_eq!(costs.edges()[&(F, F, G)], edge(1, 5));
        assert_eq!(costs.functions()[&F], function(1, 8));
        assert_eq!(costs.functions()[&MAIN], function(1, 10));
        assert_eq!(costs.functions().len(), 3);
    }

    /// `b` in place of `bl` and `blr`: the library function returns for it.
    #[test]
    fn a_jump_to_a_library_function_ends_the_function_it_is_in() {
        let mut profile = Profile::default();
        let mut code = start(&mut profile, 1);
        code.call(F);
        code.step(B, RUN_68K);
        code.pc = code.lr;
        code.nops(5);
        code.ret(END);
        let costs = profile.finish();
        assert_eq!(costs.functions()[&F], function(1, 1));
        assert_eq!(costs.functions()[&MAIN], function(1, 8));
        assert_eq!(costs.functions().len(), 2);
    }

    #[test]
    fn calls_left_by_a_longjmp_are_over_at_the_next_call_or_return() {
        let mut profile = Profile::default();
        let mut code = start(&mut profile, 1);
        for _ in 0..3 {
            code.pc = MAIN;
            code.call(F);
            code.sp -= 64;
            code.call(G);
            // Back in `MAIN`.
            code.sp += 64;
            code.step(NOP, MAIN);
        }
        assert_eq!(code.profile.tasks[&1].calls.len(), 3);
        code.ret(END);
        let costs = profile.finish();
        assert_eq!(costs.functions()[&MAIN], function(1, 10));
        assert_eq!(costs.functions()[&G].calls, 3);
        assert_eq!(costs.edges()[&(MAIN, MAIN, F)].calls, 3);
    }

    /// As after `ChangeStack`: the calls return with another `r1`.
    #[test]
    fn calls_return_on_another_stack() {
        for sp in [0x5000, 0xF000] {
            let mut profile = Profile::default();
            let mut code = start(&mut profile, 1);
            code.call(F);
            code.sp = sp;
            code.call(G);
            code.ret(F + 4);
            code.ret(MAIN + 4);
            code.nops(3);
            code.ret(END);
            let costs = profile.finish();
            assert_eq!(costs.functions()[&F], function(1, 3), "{sp:#x}");
            assert_eq!(costs.functions()[&MAIN], function(1, 8), "{sp:#x}");
        }
    }

    #[test]
    fn the_turns_of_other_tasks_are_not_in_a_functions_cost() {
        let mut profile = Profile::default();
        let mut one = start(&mut profile, 1);
        one.call(F);
        let (pc, lr) = (one.pc, one.lr);
        let mut two = start(&mut profile, 2);
        two.call(F);
        two.nops(100);
        two.ret(MAIN + 4);
        let mut one = start(&mut profile, 1);
        (one.pc, one.lr) = (pc, lr);
        one.ret(MAIN + 4);
        let costs = profile.finish();
        assert_eq!(costs.edges()[&(MAIN, MAIN, F)], edge(2, 1 + 101));
        assert_eq!(costs.functions()[&MAIN], function(2, 2 + 102));
        assert_eq!(costs.total(), function(0, 104).inclusive);
    }
}
