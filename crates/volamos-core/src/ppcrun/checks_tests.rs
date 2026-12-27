//! Tests of what the sanitizer checks of PowerPC code: [`super::checks`].

use super::async_tests::*;
use super::task_tests::{TAGS, THIRD_PPC, create, program, put_code, until_gone};
use super::tests::*;
use super::*;
use crate::backend::M68kCpu;
use crate::dispatch::Runtime;
use crate::memory::FlatMemory;
use crate::sanitize::{PoisonReason, Violation, ViolationKind};

const LEFT: u32 = DATA + 0x100;

/// What the sanitizer has to say about the run, by default only of what is
/// sure to be a mistake.
fn violations_with(rt: &mut Runtime<M68kCpu>, uninit: bool) -> Vec<Violation> {
    rt.memory_mut().enable_sanitizer();
    rt.enable_heap_sanitizer();
    rt.memory_mut().shadow_mut().unwrap().report_uninit = uninit;
    run(rt);
    rt.memory().shadow().unwrap().violations()
}

fn violations(rt: &mut Runtime<M68kCpu>) -> Vec<Violation> {
    violations_with(rt, false)
}

fn code_at(address: u32) -> Vec<u32> {
    [&load(12, address)[..], &[mtctr(12), 0x4E80_0421]].concat() // bctrl
}

/// `stwux rS,rA,rB`
fn stwux(rs: u32, ra: u32, rb: u32) -> u32 {
    31 << 26 | rs << 21 | ra << 16 | rb << 11 | 183 << 1
}

/// Where the instruction is, of those from `at` on.
fn find(rt: &Runtime<M68kCpu>, at: u32, insn: u32) -> u32 {
    let mut places = (at..at + 0x400).step_by(4);
    places
        .find(|&place| rt.memory().read_u32(place) == insn)
        .unwrap()
}

/// A pointer into a frame that is no more, also after calls and while other
/// tasks have had their turn; but not one to the bytes just below `r1`.
#[test]
fn the_frame_of_a_function_that_has_returned_is_dead() {
    let (bad, bad_write) = (lwz(5, 0, 29), stw(5, 4, 29));
    // The callee's frame has 1024 bytes and r29 = where it starts, r28 = 200
    // bytes below its caller's.
    let callee = [
        stwu(1, -1024, 1),
        stw(1, 8, 1),
        stw(1, 1024 - 200, 1),
        addi(29, 1, 8),
        addi(28, 1, 1024 - 200),
        addi(1, 1, 1024),
        BLR,
    ];
    let between = [
        vec![],
        wait_time(3000, LEFT),
        [create(TAGS), until_gone(2)].concat(),
    ];
    for between in between {
        let main = [
            code_at(SECOND_PPC + 0x100),
            vec![lwz(5, 0, 28), stw(5, 0, 28)],
            between,
            vec![bad, bad_write],
        ];
        let mut rt = program(&main, &[], |mem| longs(mem, SECOND_PPC + 0x100, &callee));
        let found = violations(&mut rt);
        assert_eq!(found.len(), 2, "{found:?}");
        for (violation, (insn, kind)) in found.iter().zip([
            (bad, ViolationKind::InvalidRead),
            (bad_write, ViolationKind::InvalidWrite),
        ]) {
            assert_eq!(violation.pc, find(&rt, CODE_PPC, insn));
            assert_eq!(violation.kind, kind);
            assert_eq!(violation.reason, Some(PoisonReason::BelowStackPointer));
        }
    }
}

/// Large frames, however they are made, and what is saved below `r1` before one
/// is and loaded after it was left.
#[test]
fn frames_of_all_kinds_are_no_mistake() {
    let make: [Vec<u32>; 3] = [
        vec![stwu(1, -4096, 1)],
        vec![addi(11, 0, -4096), stwux(1, 1, 11)],
        vec![mr(11, 1), addi(1, 1, -4096), stw(11, 0, 1)],
    ];
    for make in make {
        let callee = [
            &[mflr(0), stw(0, 8, 1), stw(30, -8, 1), stw(29, -220, 1)][..],
            &make,
            // The ends of the frame.
            &[
                stw(1, 4, 1),
                stw(1, 4092 - 220, 1),
                lwz(5, 0, 1),
                lwz(5, 4, 1),
            ],
            &[addi(1, 1, 4096), lwz(30, -8, 1), lwz(29, -220, 1)],
            &[lwz(0, 8, 1), mtlr(0), BLR],
        ]
        .concat();
        let main = [code_at(SECOND_PPC + 0x100), code_at(SECOND_PPC + 0x100)];
        let mut rt = program(&main, &[], |mem| longs(mem, SECOND_PPC + 0x100, &callee));
        let found = violations_with(&mut rt, true);
        assert!(found.is_empty(), "{found:?}");
    }
}

/// What a new frame has beyond the red zone was never written, whatever an
/// earlier one had there.
#[test]
fn a_new_frame_is_uninitialized() {
    let read = lwz(5, 8, 1);
    let first = [stwu(1, -1024, 1), stw(1, 8, 1), addi(1, 1, 1024), BLR];
    let second = [stwu(1, -1024, 1), read, addi(1, 1, 1024), BLR];
    let main = [code_at(SECOND_PPC + 0x100), code_at(SECOND_PPC + 0x180)];
    let mut rt = program(&main, &[], |mem| {
        longs(mem, SECOND_PPC + 0x100, &first);
        longs(mem, SECOND_PPC + 0x180, &second);
    });
    let found = violations_with(&mut rt, true);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].kind, ViolationKind::UninitRead);
    assert_eq!(found[0].pc, SECOND_PPC + 0x184);
}

/// The runtime's own frames: more stack arguments than the red zone has room
/// for, twice, and the procedures it calls; and an ended task's stack is
/// ordinary memory again.
#[test]
fn frames_the_runtime_makes_are_no_mistake() {
    let nested = [&load(4, SECOND_ARGS)[..], &call_ppc(-300)].concat();
    let main = [
        nested.clone(),
        nested,
        create(TAGS),
        until_gone(2),
        create(TAGS),
        until_gone(3),
    ];
    let mut rt = program(&main, &[], |mem| {
        put_code(mem, THIRD_PPC, &[vec![lwz(5, 24, 1)]]);
        let words = [
            &library()[..],
            &run_ppc(THIRD_ARGS),
            &run_ppc(THIRD_ARGS),
            &[RTS],
        ]
        .concat();
        words_68k(mem, SECOND_68K, &words);
        longs(mem, SECOND_ARGS, &[SECOND_68K]);
        longs(mem, THIRD_ARGS, &[THIRD_PPC, 0, 0, DATA + 0x400, 0x200]);
    });
    let found = violations(&mut rt);
    assert!(found.is_empty(), "{found:?}");
}

/// The return address, saved in the caller's frame, is overwritten there, and
/// the function returns to somewhere else. Also if its stack has moved since.
#[test]
fn an_overwritten_return_address_is_reported() {
    let elsewhere = SECOND_PPC + 0x180;
    for (move_stack, frame) in [(false, 64), (false, 1024), (true, 64)] {
        let change = match move_stack {
            true => call_with(-558, 0x10_0000, LEFT),
            false => vec![],
        };
        let callee = [
            &[mflr(0), stw(0, 8, 1), stwu(1, -frame, 1)][..],
            &change,
            // A call that is left without a return, as is one in it.
            &code_at(SECOND_PPC + 0x1C0),
            &load(5, elsewhere),
            &[stw(5, frame + 8, 1), addi(29, 1, frame + 8)],
            &[addi(1, 1, frame), lwz(0, 8, 1), mtlr(0), BLR],
        ]
        .concat();
        let blr = SECOND_PPC + 0x100 + 4 * (callee.len() as u32 - 1);
        let main = [code_at(SECOND_PPC + 0x100), vec![0x6000_0000]]; // nop
        let mut rt = program(&main, &[], |mem| {
            longs(mem, SECOND_PPC + 0x100, &callee);
            // Leaves the slot's address, and goes back.
            let back = [
                &load(5, LEFT + 4)[..],
                &[stw(29, 0, 5)],
                &load(5, LEFT + 8),
                &[lwz(5, 0, 5), mtctr(5), 0x4E80_0420], // bctr
            ]
            .concat();
            longs(mem, elsewhere, &back);
            let leave = [
                mflr(9),
                stwu(1, -64, 1),
                0x4800_0009, // bl over the next
                0x6000_0000,
                mtctr(9),
                addi(1, 1, 64),
                0x4E80_0420,
            ];
            longs(mem, SECOND_PPC + 0x1C0, &leave);
        });
        let expected = find(&rt, CODE_PPC, 0x6000_0000);
        rt.memory_mut().write_u32(LEFT + 8, expected);
        let found = violations(&mut rt);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].kind, ViolationKind::ReturnAddressCorrupted);
        assert_eq!(found[0].pc, blr);
        if move_stack {
            assert_eq!(long(&rt, LEFT), u32::MAX);
        }
        assert_eq!(found[0].addr, long(&rt, LEFT + 4));
        assert_eq!(found[0].expected_return_addr, Some(expected));
        assert_eq!(found[0].actual_return_addr, Some(elsewhere));
    }
}

/// Calls that end otherwise than by their return.
#[test]
fn other_ways_out_of_a_call_are_no_mistake() {
    let callee = SECOND_PPC + 0x100;
    // From two functions deep back to the first, as `longjmp` does it: r1 and
    // the address, not that of either call, are in r28 and r29.
    let long_jump = [
        &[mflr(0), stw(0, 8, 1), stwu(1, -64, 1)][..],
        &code_at(callee + 0x80),
    ]
    .concat();
    let jump = vec![mr(1, 28), mtlr(29), BLR];
    // Straight from the function that is to go on: it has the same r1.
    let direct = [code_at(callee), put_ppc(LEFT + 4, 1), vec![0x6000_0000]].concat();
    // `bl` to the next instruction before `lr` is saved, and after.
    let next = 0x4800_0005;
    let address = vec![mflr(12), next, stw(12, 8, 1), stwu(1, -64, 1), next];
    let address = [address, EPILOGUE().to_vec()].concat();
    // Without a frame, `lr` kept in a register, and a `blr` that is a jump.
    let small = [&[mflr(11)][..], &code_at(callee + 0x80), &[mtlr(11), BLR]].concat();
    let small_jump = {
        let jump = [&[mflr(11)][..], &load(5, callee + 0x80), &[mtlr(5), BLR]].concat();
        (jump, vec![mtlr(11), BLR])
    };
    for (what, code, second) in [
        ("longjmp", long_jump, jump.clone()),
        ("longjmp at once", jump, vec![]),
        ("bl for an address", address, vec![]),
        ("no frame", small, vec![BLR]),
        ("computed jump", small_jump.0, small_jump.1),
    ] {
        let set = [&load(5, LEFT + 8)[..], &[lwz(29, 0, 5), mr(28, 1)]].concat();
        let main = [set, direct.clone(), put_ppc(LEFT, 1)];
        let mut rt = program(&main, &[], |mem| {
            longs(mem, callee, &code);
            longs(mem, callee + 0x80, &second);
        });
        let after = find(&rt, CODE_PPC, 0x6000_0000);
        rt.memory_mut().write_u32(LEFT + 8, after);
        let found = violations(&mut rt);
        assert!(found.is_empty(), "{what}: {found:?}");
        assert_eq!(long(&rt, LEFT), 1, "{what}");
        let returned = long(&rt, LEFT + 4) == 1;
        assert_eq!(returned, !what.starts_with("longjmp"), "{what}");
    }
}

/// More calls than are remembered.
#[test]
fn deep_recursion_is_no_mistake() {
    // f(n) = n == 0 ? 0 : f(n - 1), 16 bytes a time.
    let callee = SECOND_PPC + 0x100;
    let code = [
        0x2C05_0000, // cmpwi r5,0
        0x4D82_0020, // beqlr
        mflr(0),
        stw(0, 8, 1),
        stwu(1, -16, 1),
        addi(5, 5, -1),
        0x4BFF_FFE9, // bl to the first
        addi(1, 1, 16),
        lwz(0, 8, 1),
        mtlr(0),
        BLR,
    ];
    let main = [
        call_with(-558, 0x12_0000, LEFT), // ChangeStack
        load(5, 0x1_0010).to_vec(),
        code_at(callee),
        put_ppc(LEFT + 4, 1),
    ];
    let mut rt = program(&main, &[], |mem| longs(mem, callee, &code));
    let found = violations(&mut rt);
    assert!(found.is_empty(), "{found:?}");
    assert_eq!(long(&rt, LEFT), u32::MAX);
    assert_eq!(long(&rt, LEFT + 4), 1);
}

/// `--stack-report`: each PowerPC stack, as deep as the calls were made.
#[test]
fn the_stack_report_has_powerpc_stacks() {
    let deep = [
        &[mflr(0), stw(0, 8, 1), stwu(1, -4096, 1)][..],
        &wait_time(1, LEFT),
        &[addi(1, 1, 4096), lwz(0, 8, 1), mtlr(0), BLR],
    ]
    .concat();
    let main = [code_at(SECOND_PPC + 0x100), create(TAGS), until_gone(2)];
    let mut rt = program(&main, &[wait_time(1, LEFT)], |mem: &mut FlatMemory| {
        longs(mem, SECOND_PPC + 0x100, &deep);
    });
    rt.enable_stack_report();
    run(&mut rt);
    let report = rt.stack_usage_report().unwrap();
    let main_ppc = rt.powerpc().tasks.values().next().unwrap();
    let stack = &main_ppc.stacks[0].block;
    let stacks: Vec<_> = report.iter().filter(|entry| entry.powerpc).collect();
    assert_eq!(stacks.len(), 2, "{report:?}");
    let own = stacks.iter().find(|entry| entry.sp_lower == stack.start);
    let own = own.unwrap();
    assert_eq!((own.sp_upper, own.task), (stack.end, main_ppc.task_ppc));
    assert!((4096..4096 + 512).contains(&own.bytes_used()), "{own:?}");
    let other = stacks.iter().find(|entry| entry.sp_lower != stack.start);
    assert!((1..512).contains(&other.unwrap().bytes_used()));
    assert!(report.iter().any(|entry| !entry.powerpc));
}

/// `r1` set in two steps, higher in between than it ends, leaves the frames
/// above alone; and so does one that goes to an array in a frame, as a stack.
#[test]
fn a_higher_r1_that_leaves_no_frame_is_no_mistake() {
    let callee = SECOND_PPC + 0x100;
    let two_steps = vec![
        stwu(1, -0x8000, 1),
        d_form(15, 1, 1, 1), // addis r1,r1,1
        addi(1, 1, -0x8000),
        BLR,
    ];
    // r30: a variable below the array, which the other function reads.
    let own_stack = [
        &[
            mflr(0),
            stw(0, 8, 1),
            stwu(1, -0x4000, 1),
            addi(30, 1, 0x200),
        ][..],
        &[stw(30, 0, 30), mr(28, 1), addi(1, 1, 0x3F00)],
        &code_at(callee + 0x80),
        &[
            mr(1, 28),
            lwz(5, 0, 30),
            addi(1, 1, 0x4000),
            lwz(0, 8, 1),
            mtlr(0),
            BLR,
        ],
    ]
    .concat();
    let other = [
        stwu(1, -0x400, 1),
        lwz(5, 0, 30),
        stw(5, 8, 1),
        addi(1, 1, 0x400),
        BLR,
    ];
    for code in [two_steps, own_stack] {
        // What the caller has in its frame.
        let main = [
            vec![stwu(1, -0x2000, 1), stw(1, 0x1000, 1), stw(1, 0x1FF0, 1)],
            code_at(callee),
            code_at(callee),
            vec![lwz(5, 0x1000, 1), lwz(5, 0x1FF0, 1), addi(1, 1, 0x2000)],
        ];
        let mut rt = program(&main, &[], |mem| {
            longs(mem, callee, &code);
            longs(mem, callee + 0x80, &other);
        });
        let found = violations_with(&mut rt, true);
        assert!(found.is_empty(), "{found:?}");
    }
}

/// `RunPPC`'s function, that of a new task, its exit code, and a procedure of
/// `RawDoFmtPPC`'s have their return addresses from the runtime.
#[test]
fn functions_the_runtime_starts_are_checked_too() {
    // r5 = the address the function was to return to: the runtime's stub.
    let smash = |then: u32| {
        let slot = [mflr(0), stw(0, 8, 1), mr(5, 0), stwu(1, -64, 1)];
        [&slot[..], &load(6, then), &[stw(6, 72, 1)], &EPILOGUE()].concat()
    };
    let go_on = [&[mtctr(5), 0x4E80_0420][..]].concat(); // bctr
    let elsewhere = SECOND_PPC + 0x180;
    let format = DATA + 0x500;
    for at in [CODE_PPC, SECOND_PPC, THIRD_PPC] {
        let base = SECOND_ARGS + pp::REGS + 4 * 14;
        let print = [
            &load(31, base)[..],
            &[lwz(31, 0, 31)],
            &load(4, format),
            &load(5, format),
            &load(6, THIRD_PPC),
            &load(7, DATA),
            &call_ppc(-840),
        ]
        .concat();
        let main = [create(TAGS), until_gone(2), print];
        let mut rt = program(&main, &[], |mem| {
            longs(mem, THIRD_PPC, &[BLR]);
            longs(mem, at, &smash(elsewhere));
            longs(mem, elsewhere, &go_on);
            crate::guestmem::write_c_string(mem, format, b"x");
        });
        let found = violations(&mut rt);
        assert!(!found.is_empty(), "{at:#x}");
        for violation in &found {
            assert_eq!(violation.kind, ViolationKind::ReturnAddressCorrupted);
            assert!((at..at + 0x80).contains(&violation.pc), "{violation:?}");
            assert_eq!(violation.actual_return_addr, Some(elsewhere));
        }
    }
}

/// Calls of the library through a function that only jumps there don't pile up,
/// and push out those around them.
#[test]
fn calls_through_a_jump_are_over_when_the_library_returns() {
    let glue = SECOND_PPC + 0x1C0;
    // FindTaskPPC, which must have r3 and r4 each time.
    let jump = [
        mr(3, 31),
        addi(4, 0, 0),
        lwz(0, -348 + 2, 31),
        mtctr(0),
        0x4E80_0420,
    ];
    let call = [&load(12, glue)[..], &[mtctr(12), 0x4E80_0421]].concat();
    let mut rt = program(&[call.repeat(20)], &[], |mem| longs(mem, glue, &jump));
    // Stopped in the last: the task is still there, in its function.
    let end = find(&rt, CODE_PPC, addi(1, 1, 64));
    rt.memory_mut().write_u32(end, 0);
    rt.memory_mut().enable_sanitizer();
    error(&mut rt);
    let task = rt.powerpc().tasks.values().next().unwrap();
    assert_eq!(task.calls.len(), 1, "only the function itself");
}

/// Code that waits for a nested `RunPPC` stays where it is on the stack when
/// that one calls `ChangeStack`.
#[test]
fn change_stack_in_a_nested_run_ppc_leaves_the_others_calls() {
    let callee = SECOND_PPC + 0x100;
    let elsewhere = SECOND_PPC + 0x1C0;
    let code = [
        &[mflr(0), stw(0, 8, 1), stwu(1, -64, 1), mr(30, 0)][..],
        &load(4, SECOND_ARGS),
        &call_ppc(-300),
        &load(5, elsewhere),
        &[stw(5, 72, 1)],
        &EPILOGUE(),
    ]
    .concat();
    let mut rt = program(&[code_at(callee)], &[], |mem| {
        longs(mem, callee, &code);
        longs(mem, elsewhere, &[mtctr(30), 0x4E80_0420]);
        put_code(mem, THIRD_PPC, &[call_with(-558, 0x10_0000, LEFT)]);
        let words = [&library()[..], &run_ppc(THIRD_ARGS), &[RTS]].concat();
        words_68k(mem, SECOND_68K, &words);
        longs(mem, SECOND_ARGS, &[SECOND_68K]);
        longs(mem, THIRD_ARGS, &[THIRD_PPC]);
    });
    let found = violations(&mut rt);
    assert_eq!(long(&rt, LEFT), u32::MAX);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].kind, ViolationKind::ReturnAddressCorrupted);
}

/// A block that is one task's stack and then a larger one's counts for each;
/// and a stack that has overflowed shows as that, not as hardly used.
#[test]
fn the_stack_report_tells_stacks_apart_and_shows_an_overflow() {
    let deep = [
        &[mflr(0), stw(0, 8, 1), mr(30, 1)][..],
        &load(5, 0x1_1000),
        // subf r1,r5,r1
        &[31 << 26 | 1 << 21 | 5 << 16 | 1 << 11 | 40 << 1],
        &call_ppc(-348),
        &[mr(1, 30), lwz(0, 8, 1), mtlr(0), BLR],
    ]
    .concat();
    let main = [create(TAGS), until_gone(2)];
    let mut rt = program(&main, &[code_at(SECOND_PPC + 0x100)], |mem| {
        longs(mem, SECOND_PPC + 0x100, &deep);
    });
    rt.enable_stack_report();
    run(&mut rt);
    let report = rt.stack_usage_report().unwrap();
    let over = report.iter().filter(|e| e.bytes_used() > e.bytes_total());
    let over: Vec<_> = over.collect();
    assert_eq!(over.len(), 1, "{report:?}");
    assert!(over[0].powerpc);
}
