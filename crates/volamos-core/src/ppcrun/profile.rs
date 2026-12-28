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
//! their calls, so those whose `r1` was below that of a new call are over too,
//! if they are the innermost and on the same stack: a coroutine that waits on
//! its own goes on later. So is a call from the same place with the same `r1`:
//! a function that calls itself has to keep its return address somewhere.
//!
//! A coroutine may be changed to with a call that returns on its stack. That
//! ends calls there only, and what its code calls is called by the innermost
//! function there. All stacks the program has made itself count as one.
//!
//! `blrl` to the innermost call's return address is a return: position-
//! independent code calls one to learn an address. That it has jumped over data
//! with a `bl`, for the same reason, is not noticed: what comes after the data
//! is taken for a function that was called.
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
//! How many calls the runtime has open itself, its `Frame`s, tells which of
//! those here were left when the 68k code went elsewhere: a function that is
//! started at a depth ends all others that were there. Until the runtime
//! notices, they count as open.
//!
//! It can also start one between any two instructions, for a software interrupt.
//! That is no function's call, but its cost is in those of the functions that
//! were running.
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
    /// The start of the stack that is on: see [`Place::stack`].
    stack: Option<u32>,
    /// See [`Place::depth`].
    depth: usize,
    /// What the task had executed.
    start: Cost,
}

/// A library call that hasn't returned.
struct LibraryCall {
    /// `None` for an interrupt, which isn't one.
    site: Option<u32>,
    return_address: u32,
    /// See [`Place::depth`].
    depth: usize,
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
    /// Where that one went, and [`Place::depth`] at the time.
    next_pc: u32,
    depth: usize,
}

/// Whose code is running.
pub(super) struct Place {
    /// The task's `tp_Id`.
    pub(super) task: u32,
    /// How many calls the runtime has open for it.
    pub(super) depth: usize,
    /// Its stacks, but for those the program has made itself.
    pub(super) stacks: Vec<Range<u32>>,
    /// Where library functions are, and the return addresses of functions the
    /// runtime starts.
    pub(super) stubs: Range<u32>,
}

impl Place {
    /// The start of the stack that `sp` is on. `None` for one that the program
    /// has made.
    fn stack(&self, sp: u32) -> Option<u32> {
        let mut stacks = self.stacks.iter();
        let on = |stack: &&Range<u32>| (stack.start..=stack.end).contains(&sp);
        stacks.find(on).map(|stack| stack.start)
    }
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
    /// An instruction was executed at `place`.
    pub(super) fn executed(&mut self, place: &Place, now: &Executed) {
        let costs = &mut self.costs;
        let task = self.tasks.entry(place.task).or_insert_with(|| Task {
            outside: true,
            ..Task::default()
        });
        let interrupted = !task.outside && place.depth > task.depth;
        if interrupted {
            task.library_calls.push(LibraryCall {
                site: None,
                return_address: task.next_pc,
                depth: task.depth,
            });
        }
        if std::mem::take(&mut task.outside) || interrupted {
            task.enter(costs, place, now);
        }
        let cost = Cost {
            instructions: 1,
            cycles: now.cycles,
        };
        costs.executed(now.pc, cost);
        task.executed.add(cost);

        let after = now.pc.wrapping_add(4);
        let next_pc = now.next_pc & !3;
        (task.next_pc, task.depth) = (next_pc, place.depth);
        if next_pc == after {
            return;
        }
        let to_stub = place.stubs.contains(&next_pc);
        let kind = match kind(now.insn) {
            Kind::Call if task.is_return(now.insn, next_pc) => Kind::Return,
            kind => kind,
        };
        match kind {
            Kind::Call if to_stub => {
                task.drop_left(costs, place, now.pc, now.sp);
                task.library_calls.push(LibraryCall {
                    site: Some(now.pc),
                    return_address: after,
                    depth: place.depth,
                });
            }
            Kind::Call => {
                task.drop_left(costs, place, now.pc, now.sp);
                let caller = task.innermost(place.stack(now.sp));
                let from = caller.map(|call| (call.entry, now.pc));
                task.call(costs, place, from, next_pc, after, now.sp);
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
                        site: Some(now.pc),
                        return_address,
                        depth: place.depth,
                    });
                }
            }
            Kind::Other => {}
        }
        task.outside = to_stub;
    }

    /// `ChangeStack` has moved the part of `task`'s stack in use to the one
    /// that starts at `stack`.
    pub(super) fn moved(&mut self, task: u32, stack: u32, moved: impl Fn(u32) -> u32) {
        let calls = self.tasks.get_mut(&task).map(|task| &mut task.calls);
        for call in calls.into_iter().flatten() {
            let sp = moved(call.sp);
            if sp != call.sp {
                (call.sp, call.stack) = (sp, Some(stack));
            }
        }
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
    fn enter(&mut self, costs: &mut Costs, place: &Place, now: &Executed) {
        // Left by the 68k, or by a callback.
        let left = |depth: usize| depth > place.depth;
        self.library_calls.retain(|call| !left(call.depth));
        let kept = self.calls.iter().take_while(|call| !left(call.depth));
        self.close_from(costs, kept.count());
        let back = |call: &LibraryCall| call.return_address == now.pc && call.depth == place.depth;
        if let Some(n) = self.library_calls.iter().rposition(back) {
            self.library_calls.truncate(n);
            return;
        }
        // Whatever else was started at this depth is over as well.
        self.library_calls.retain(|call| call.depth < place.depth);
        let kept = self
            .calls
            .iter()
            .take_while(|call| call.depth < place.depth);
        self.close_from(costs, kept.count());
        let from = match (self.calls.last(), self.library_calls.last()) {
            (Some(call), Some(library_call)) => library_call.site.map(|site| (call.entry, site)),
            _ => None,
        };
        self.call(costs, place, from, now.pc, now.lr & !3, now.sp);
    }

    /// The innermost call on `stack`, or of all if there is none.
    fn innermost(&self, stack: Option<u32>) -> Option<&Call> {
        let mut calls = self.calls.iter().rev();
        let here = calls.find(|call| call.stack == stack);
        here.or(self.calls.last())
    }

    /// Whether the instruction `insn`, which sets `lr` and has gone to
    /// `address`, is a return: see the module doc.
    fn is_return(&self, insn: u32, address: u32) -> bool {
        let blrl = insn >> 26 == 19 && insn >> 1 & 0x3FF == 16;
        let innermost = self.calls.last();
        blrl && innermost.is_some_and(|call| call.return_address == address)
    }

    fn call(
        &mut self,
        costs: &mut Costs,
        place: &Place,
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
            stack: place.stack(sp),
            depth: place.depth,
            start: self.executed,
        });
    }

    /// Ends the calls that were left without a return: see the module doc.
    fn drop_left(&mut self, costs: &mut Costs, place: &Place, site: u32, sp: u32) {
        let stack = place.stack(sp);
        let innermost = self.calls.iter().enumerate().rev();
        let here = innermost.take_while(|(_, call)| {
            // One the runtime has started is still running.
            call.stack == stack && call.sp <= sp && call.depth == place.depth
        });
        let again = |call: &Call| call.sp == sp && call.from.is_some_and(|(_, from)| from == site);
        // How the program's own stacks are used isn't known.
        let below = |call: &Call| stack.is_some() && call.sp < sp;
        let left = here.filter(|(_, call)| below(call) || again(call));
        if let Some((n, _)) = left.last() {
            self.close_from(costs, n);
        }
    }

    /// A `blr` has gone to `address`.
    fn returned(&mut self, costs: &mut Costs, address: u32, sp: u32) {
        let to = |call: &Call| call.return_address == address;
        let over = self
            .calls
            .iter()
            .rposition(|call| to(call) && call.sp == sp);
        let innermost = self.calls.len().checked_sub(1);
        let Some(n) = over.or(innermost.filter(|&n| to(&self.calls[n]))) else {
            return;
        };
        let stack = self.calls[n].stack;
        for index in (n..self.calls.len()).rev() {
            if self.calls[index].stack == stack {
                self.close(costs, index);
            }
        }
    }

    /// Ends the calls from the one with this index on.
    fn close_from(&mut self, costs: &mut Costs, index: usize) {
        for index in (index..self.calls.len()).rev() {
            self.close(costs, index);
        }
    }

    fn close(&mut self, costs: &mut Costs, index: usize) {
        let call = self.calls.remove(index);
        let open = self.open.entry(call.entry).or_default();
        *open -= 1;
        let outermost = *open == 0;
        let inclusive = self.executed.since(call.start);
        costs.returned(call.from, call.entry, inclusive, outermost);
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
        depth: usize,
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
            let place = Place {
                task: self.task,
                depth: self.depth,
                stacks: vec![0x7000..0x9000, 0xE000..0xF000],
                stubs: STUBS,
            };
            self.profile.executed(&place, &now);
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
            depth: 1,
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
        code.depth = 3;
        code.nops(4);
        code.ret(END);
        (code.pc, code.sp) = back;
        code.depth = 1;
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

    /// `Run68K` is called with those left, by `MAIN`.
    #[test]
    fn a_library_call_after_a_longjmp_is_not_the_left_functions() {
        let mut profile = Profile::default();
        let mut code = start(&mut profile, 1);
        code.call(F);
        code.sp -= 64;
        code.call(G);
        code.sp += 64;
        code.step(NOP, MAIN);
        // From the same place, or else `F` could be waiting for it.
        code.call(RUN_68K);
        (code.pc, code.lr, code.depth) = (0x4000, END, 3);
        code.nops(1);
        code.ret(END);
        let costs = profile.finish();
        assert_eq!(costs.edges()[&(MAIN, MAIN, 0x4000)], edge(1, 2));
        // With the `bl` that shows it is over.
        assert_eq!(costs.functions()[&F], function(1, 3));
    }

    /// The 68k code that `F` called with `Run68K` has gone elsewhere, as the
    /// runtime has noticed.
    #[test]
    fn what_the_68k_left_is_over_when_it_starts_another_function() {
        let mut profile = Profile::default();
        let mut code = start(&mut profile, 1);
        code.call(F);
        code.call(RUN_68K);
        for _ in 0..3 {
            (code.pc, code.lr, code.sp, code.depth) = (G, END, 0x9000, 1);
            code.call(RUN_68K);
            assert_eq!(code.profile.tasks[&1].calls.len(), 1);
            assert_eq!(code.profile.tasks[&1].library_calls.len(), 1);
        }
        let costs = profile.finish();
        assert_eq!(costs.functions()[&G], function(3, 3));
        assert_eq!(costs.functions()[&MAIN], function(1, 2));
        assert_eq!(costs.edges().len(), 1);
    }

    #[test]
    fn a_coroutine_on_its_own_stack_goes_on_after_other_calls() {
        let mut profile = Profile::default();
        let mut code = start(&mut profile, 1);
        code.step(NOP, MAIN);
        code.sp = 0x5000;
        code.call(F);
        // Back to `MAIN`, by a jump.
        code.sp = 0x9000;
        code.step(NOP, MAIN + 0x40);
        code.call(G);
        code.ret(MAIN + 0x44);
        // And again to `F`.
        code.sp = 0x5000;
        code.step(NOP, F + 0x40);
        code.nops(2);
        code.ret(MAIN + 4);
        let costs = profile.finish();
        assert_eq!(costs.functions()[&G], function(1, 1));
        assert_eq!(costs.functions()[&F], function(1, 7));
    }

    #[test]
    fn after_change_stack_calls_are_where_they_were_moved() {
        let mut profile = Profile::default();
        let mut code = start(&mut profile, 1);
        code.call(F);
        code.sp -= 0x100;
        code.profile.moved(1, 0xE000, |sp| sp + 0x6000);
        code.sp += 0x6000;
        for _ in 0..3 {
            code.pc = F;
            code.call(G);
            code.sp -= 64;
            code.call(0x4000);
            code.sp += 64;
            code.step(NOP, F);
        }
        assert_eq!(code.profile.tasks[&1].calls.len(), 4);
        // Not the innermost, but with the `r1` it has now.
        code.sp += 0x100;
        code.ret(MAIN + 4);
        assert_eq!(code.profile.tasks[&1].calls.len(), 1);
        drop(profile.finish());
    }

    /// `bl` to a `blrl`, which goes back.
    #[test]
    fn a_blrl_that_goes_back_is_a_return() {
        let mut profile = Profile::default();
        let mut code = start(&mut profile, 1);
        code.call(F);
        code.step(BLR | 1, MAIN + 4);
        code.nops(3);
        let costs = profile.finish();
        assert_eq!(costs.functions().len(), 2);
        assert_eq!(costs.functions()[&F], function(1, 1));
        assert_eq!(costs.functions()[&MAIN], function(1, 5));
    }

    /// `MAIN` starts a coroutine, which calls `SWAP` to go back; then `G` does,
    /// to go on with it, and it goes back to `G` in the same way.
    #[test]
    fn a_coroutine_is_changed_to_by_a_call_that_returns_there() {
        const SWAP: u32 = 0x4000;
        const LATER: u32 = 0x6000;
        let mut profile = Profile::default();
        let mut code = start(&mut profile, 1);
        code.step(NOP, MAIN);
        code.sp = 0x5000;
        code.call(F);
        code.nops(1);
        code.call(SWAP); // at F + 4
        code.sp = 0x9000;
        code.step(NOP, MAIN + 0x40);
        code.call(G);
        code.sp -= 64;
        code.call(SWAP); // at G
        code.sp = 0x5000;
        code.ret(F + 8);
        code.call(LATER);
        code.ret(F + 12);
        code.call(SWAP); // at F + 12
        code.sp = 0x9000 - 64;
        code.ret(G + 4);
        code.call(LATER);
        code.ret(G + 8);
        code.sp += 64;
        code.ret(MAIN + 0x44);
        let main = code.profile.tasks[&1].innermost(Some(0x7000));
        assert_eq!(main.map(|call| call.entry), Some(MAIN));
        let costs = profile.finish();
        assert_eq!(costs.edges()[&(F, F + 8, LATER)], edge(1, 1));
        assert_eq!(costs.edges()[&(G, G + 4, LATER)], edge(1, 1));
        // From its call to its return, with the coroutine's turn.
        assert_eq!(costs.functions()[&G], function(1, 9));
    }

    /// The code of a `PA_SOFTINT` port's interrupt calls `RunPPC`.
    #[test]
    fn a_function_started_by_an_interrupt_is_not_the_interrupted_ones() {
        let mut profile = Profile::default();
        let mut code = start(&mut profile, 1);
        code.call(F);
        code.nops(2);
        let (pc, lr) = (code.pc, code.lr);
        (code.pc, code.lr, code.sp, code.depth) = (G, END, 0x8000, 3);
        code.nops(1);
        code.ret(END);
        (code.pc, code.lr, code.sp, code.depth) = (pc, lr, 0x9000, 1);
        code.nops(1);
        code.ret(MAIN + 4);
        code.ret(END);
        let costs = profile.finish();
        assert_eq!(costs.functions()[&G], function(1, 2));
        assert_eq!(costs.functions()[&F], function(1, 6));
        assert_eq!(costs.functions()[&MAIN], function(1, 8));
        assert_eq!(costs.functions().len(), 3);
        assert_eq!(costs.edges().len(), 1);
    }
}
