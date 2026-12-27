//! Tests of asynchronous calls (`PPF_ASYNC`): see the module doc of
//! [`super`]. Which side runs first is the scheduler's business and the host's,
//! so each waits for what it needs of the other.

use super::functions::tests::{high, until};
use super::tests::*;
use super::*;
use crate::backend::M68kCpu;
use crate::dispatch::{DOS_LIBRARY_BASE, Runtime};

/// More `struct PowerPC`s, for the results, and longs the two sides set.
const RESULT: u32 = DATA + 0x400;
const RESULT_68K: u32 = DATA + 0x500;
const FLAG_PPC: u32 = DATA;
const FLAG_68K: u32 = DATA + 4;
/// Where the 68k code leaves what calls return.
const STATUS: u32 = DATA + 0x10;

const WAIT_FOR_68K: i32 = -306;
const FORBID: i32 = -132;
const DISABLE: i32 = -120;
const SIGNAL: i32 = -324;
const WAIT: i32 = -318;

/// `move.l #value,address`.
pub(super) fn put(address: u32, value: u32) -> Vec<u16> {
    [&[0x23FC][..], &high(value), &high(address)].concat()
}

/// `WaitForPPC(args)`.
pub(super) fn wait_for_ppc(args: u32) -> Vec<u16> {
    [&set_a(0, args)[..], &call(-36)].concat()
}

/// Leaves `d0` in the `n`th [`STATUS`].
fn status(n: u32) -> Vec<u16> {
    store_d0(STATUS + 4 * n).to_vec()
}

/// A call of exec's, with `powerpc.library`'s base back in `a6` after it.
pub(super) fn exec(lvo: i32) -> Vec<u16> {
    [&[0x2F0E, 0x2C78, 4][..], &call(lvo), &[0x2C5F]].concat()
}

/// `Delay(ticks)`, likewise.
pub(super) fn delay(ticks: u32) -> Vec<u16> {
    [
        &[0x2F0E][..],
        &set_a(6, DOS_LIBRARY_BASE),
        &set_d(1, ticks),
        &call(-198),
        &[0x2C5F],
    ]
    .concat()
}

/// Until `GetPPCState` has `PPCSTATEF_POWERSAVE`: no PowerPC code runs.
fn until_idle() -> Vec<u16> {
    // jsr; btst #0,d0; beq.s to the jsr
    [&call(-90)[..], &[0x0800, 0, 0x67F6]].concat()
}

/// PowerPC code that sets the long at `address`.
pub(super) fn put_ppc(address: u32, value: i32) -> Vec<u32> {
    [&load(5, address)[..], &[addi(6, 0, value), stw(6, 0, 5)]].concat()
}

/// PowerPC code that spins until the long at `address` is not 0.
pub(super) fn until_ppc(address: u32) -> Vec<u32> {
    // lwz r6,0(r5); cmpwi r6,0; beq to the lwz
    [
        &load(5, address)[..],
        &[lwz(6, 0, 5), 0x2C06_0000, 0x4182_FFF8],
    ]
    .concat()
}

/// A call from PowerPC code with one argument, its result left at `result`.
pub(super) fn call_with(lvo: i32, argument: u32, result: u32) -> Vec<u32> {
    [
        &load(4, argument)[..],
        &call_ppc(lvo),
        &load(5, result),
        &[stw(3, 0, 5)],
    ]
    .concat()
}

/// `WaitTime(0, microseconds)`.
pub(super) fn wait_time(microseconds: u32, result: u32) -> Vec<u32> {
    [
        &load(4, 0)[..],
        &load(5, microseconds),
        &call_ppc(-552),
        &load(5, result),
        &[stw(3, 0, 5)],
    ]
    .concat()
}

pub(super) fn function(code: &[Vec<u32>]) -> Vec<u32> {
    [&PROLOGUE()[..], &code.concat(), &EPILOGUE()].concat()
}

/// Runs the 68k code `words` with an asynchronous `RunPPC` of `code` at
/// [`ARGS`].
fn program(
    words: &[Vec<u16>],
    code: &[Vec<u32>],
    setup: impl FnOnce(&mut crate::memory::FlatMemory),
) -> Runtime<M68kCpu> {
    let words = [words.concat(), vec![RTS]].concat();
    runtime(&words, |mem| {
        longs(mem, CODE_PPC, &function(code));
        longs(mem, ARGS, &[CODE_PPC, 0, pp::ASYNC]);
        setup(mem);
    })
}

/// `movea.l` of `powerpc.library`'s base to `a6`, for another process.
pub(super) fn library() -> Vec<u16> {
    let base = high(SECOND_ARGS + pp::REGS + 4 * 14);
    [&[0x2C79][..], &base].concat()
}

pub(super) fn long(rt: &Runtime<M68kCpu>, at: u32) -> u32 {
    rt.memory().read_u32(at)
}

fn statuses<const N: usize>(rt: &Runtime<M68kCpu>) -> [u32; N] {
    std::array::from_fn(|n| long(rt, STATUS + 4 * n as u32))
}

/// Under the sanitizer, which has nothing to say.
pub(super) fn run_clean(rt: &mut Runtime<M68kCpu>) {
    rt.memory_mut().enable_sanitizer();
    rt.enable_heap_sanitizer();
    run(rt);
    let violations = rt.memory().shadow().unwrap().violations();
    assert!(violations.is_empty(), "{violations:?}");
}

/// Each side spins until the other has done something, so neither waits for
/// the other's call to end; and the results go to the structure `WaitForPPC`
/// gets, not to `RunPPC`'s.
///
/// The 68k does it inside `Forbid()` or `Disable()`, or with a priority that
/// no 68k task would get past: the PowerPC doesn't care.
#[test]
fn an_asynchronous_run_ppc_runs_beside_the_68k() {
    let set_priority = [vec![0x93C9], exec(-294), vec![0x2240], set_d(0, 5).to_vec()].concat();
    for before in [
        vec![],
        exec(FORBID),
        exec(DISABLE),
        [set_priority, exec(-300)].concat(),
    ] {
        let words = [
            set_saved(),
            before,
            run_ppc(ARGS),
            status(0),
            until(FLAG_PPC),
            put(FLAG_68K, 1),
            wait_for_ppc(RESULT),
            status(1),
            store_saved(RESULT_68K).to_vec(),
        ];
        let code = [
            put_ppc(FLAG_PPC, 1),
            until_ppc(FLAG_68K),
            vec![addi(3, 0, 77)],
        ];
        let mut rt = program(&words, &code, |mem| {
            mem.write_u32(STATUS, 99);
            mem.write_u32(ARGS + pp::REGS, 55);
        });
        run_clean(&mut rt);
        assert_eq!(statuses(&rt), [PPERR_SUCCESS; 2]);
        assert_eq!(reg(&rt, RESULT, 0), 77);
        assert_eq!(reg(&rt, ARGS, 0), 55);
        assert_eq!(saved(&rt, RESULT_68K), SAVED);
    }
}

/// The PowerPC code is long done when the 68k waits for it, and `PPF_LINEAR`
/// is the call's, not the uninitialized structure's.
#[test]
fn wait_for_ppc_returns_the_registers_of_code_that_is_done() {
    for (flags, index) in [(pp::ASYNC, 8), (pp::ASYNC | pp::LINEAR, 2)] {
        let words = [run_ppc(ARGS), until_idle(), wait_for_ppc(RESULT), status(0)];
        // r5, the third argument, and f1
        let mut rt = program(&words, &[vec![addi(5, 5, 1), 0xFC21_082A]], |mem| {
            mem.write_u32(ARGS + pp::FLAGS, flags);
            mem.write_u32(ARGS + pp::REGS + 4 * index, 41);
            write_fp_register(mem, ARGS, 0, 1.5f64.to_bits());
            mem.write_u32(RESULT + pp::FLAGS, 0xFFFF_FFFF);
            mem.write_u32(STATUS, 99);
        });
        run(&mut rt);
        assert_eq!(statuses(&rt), [PPERR_SUCCESS]);
        assert_eq!(reg(&rt, RESULT, index), 42);
        let f1 = peek_fp_register(rt.memory(), RESULT, 0);
        assert_eq!(f64::from_bits(f1), 3.0);
    }
}

/// `PPERR_ASYNCERR` and `PPERR_WAITERR`, while the code runs and once it is
/// done.
#[test]
fn run_ppc_and_wait_for_ppc_must_alternate() {
    for wait_until_done in [false, true] {
        let words = [
            wait_for_ppc(RESULT), // before any call
            status(0),
            run_ppc(SECOND_ARGS), // synchronous
            status(1),
            wait_for_ppc(RESULT),
            status(2),
            run_ppc(ARGS),
            status(3),
            if wait_until_done {
                until_idle()
            } else {
                vec![]
            },
            run_ppc(SECOND_ARGS),
            status(4),
            run_ppc(ARGS),
            status(5),
            wait_for_ppc(RESULT),
            status(6),
            wait_for_ppc(RESULT),
            status(7),
            run_ppc(SECOND_ARGS),
            status(8),
        ];
        // Counts its calls.
        let count = [
            &load(5, DATA + 8)[..],
            &[lwz(6, 0, 5), addi(6, 6, 1), stw(6, 0, 5)],
        ];
        let mut rt = program(&words, &[count.concat()], |mem| {
            longs(mem, SECOND_ARGS, &[CODE_PPC]);
        });
        run(&mut rt);
        assert_eq!(statuses(&rt), [2, 0, 2, 0, 1, 1, 0, 2, 0]);
        assert_eq!(long(&rt, DATA + 8), 3);
    }
}

/// "If an asynchronely called PPC function performs a 68K call, the call is
/// only performed when WaitForPPC is called by the 68K process": by that, with
/// its registers, whether the call is asynchronous itself or not. And in it a
/// `RunPPC` is no error any more.
#[test]
fn a_run_68k_of_an_asynchronous_run_ppc_waits_for_wait_for_ppc() {
    for flags in [0, pp::ASYNC] {
        let words = [
            set_saved(),
            run_ppc(ARGS),
            until(FLAG_PPC),
            delay(2), // so that it has made the call
            vec![0x23F9],
            high(FLAG_68K).to_vec(),
            high(STATUS).to_vec(), // move.l FLAG_68K,STATUS
            wait_for_ppc(RESULT),
            status(1),
            store_saved(RESULT_68K).to_vec(),
        ];
        let mut code = vec![
            put_ppc(FLAG_PPC, 1),
            call_with(-300, SECOND_ARGS, STATUS + 8),
        ];
        if flags != 0 {
            code.push(call_with(WAIT_FOR_68K, SECOND_ARGS, STATUS + 12));
        }
        code.push([&load(5, SECOND_ARGS)[..], &[lwz(3, pp::REGS as i32, 5)]].concat());
        let mut rt = program(&words, &code, |mem| {
            mem.write_u32(STATUS, 99);
            // The 68k code in between: d0 is what the inner code returns.
            let between = [
                put(FLAG_68K, 1),
                run_ppc(THIRD_ARGS),
                status(4),
                vec![0x2039],
                high(THIRD_ARGS + pp::REGS).to_vec(),
                vec![RTS],
            ]
            .concat();
            words_68k(mem, SECOND_68K, &between);
            longs(mem, SECOND_ARGS, &[SECOND_68K, 0, flags]);
            longs(mem, SECOND_PPC, &[addi(3, 0, 123), BLR]);
            longs(mem, THIRD_ARGS, &[SECOND_PPC]);
            mem.write_u32(STATUS + 16, 99);
        });
        run(&mut rt);
        assert_eq!(statuses(&rt), [0, 0, 0, 0, 0], "flags {flags}");
        assert_eq!(reg(&rt, RESULT, 0), 123);
        assert_eq!(saved(&rt, RESULT_68K), SAVED);
    }
}

/// The mirror of the first test: a 68k function runs beside the PowerPC code
/// that called it. `PPERR_ASYNCERR` and `PPERR_WAITERR` are as for `RunPPC`.
#[test]
fn an_asynchronous_run_68k_runs_beside_the_powerpc_code() {
    let words = [set_saved(), run_ppc(ARGS), store_saved(RESULT_68K).to_vec()];
    let code = [
        call_with(WAIT_FOR_68K, RESULT, STATUS),
        call_with(-300, SECOND_ARGS, STATUS + 4),
        until_ppc(FLAG_68K),
        call_with(-300, SECOND_ARGS, STATUS + 8),
        put_ppc(FLAG_PPC, 1),
        call_with(WAIT_FOR_68K, RESULT, STATUS + 12),
        call_with(WAIT_FOR_68K, RESULT, STATUS + 16),
        call_with(-300, THIRD_ARGS, STATUS + 20),
        vec![addi(3, 0, 9)],
    ];
    let mut rt = program(&words, &code, |mem| {
        mem.write_u32(ARGS + pp::FLAGS, 0);
        let called = [
            put(FLAG_68K, 1),
            until(FLAG_PPC),
            vec![0x5280, 0x7400, RTS], // addq.l #1,d0; moveq #0,d2
        ]
        .concat();
        words_68k(mem, SECOND_68K, &called);
        longs(mem, SECOND_ARGS, &[SECOND_68K, 0, pp::ASYNC]);
        longs(mem, SECOND_ARGS + pp::REGS, &[41, 0, 7]);
        longs(mem, THIRD_ARGS, &[SECOND_68K]);
        longs(mem, THIRD_ARGS + pp::REGS, &[60]);
    });
    run_clean(&mut rt);
    assert_eq!(statuses(&rt), [2, 0, 1, 0, 2, 0]);
    assert_eq!([0, 2].map(|n| reg(&rt, RESULT, n)), [42, 0]);
    assert_eq!([0, 2].map(|n| reg(&rt, SECOND_ARGS, n)), [41, 7]);
    assert_eq!(reg(&rt, THIRD_ARGS, 0), 61);
    assert_eq!(reg(&rt, ARGS, 0), 9);
    assert_eq!(saved(&rt, RESULT_68K), SAVED);
}

/// The 68k function is done before the PowerPC code waits for it, which is in
/// a wait of its own at that moment and goes on with it.
#[test]
fn a_68k_function_that_is_done_leaves_the_powerpc_code_waiting() {
    let before = Instant::now();
    let code = [
        call_with(-300, SECOND_ARGS, STATUS + 4),
        put_ppc(FLAG_PPC, 1),
        wait_time(200_000, STATUS),
        call_with(WAIT_FOR_68K, RESULT, STATUS + 8),
    ];
    let mut rt = program(&[run_ppc(ARGS)], &code, |mem| {
        mem.write_u32(ARGS + pp::FLAGS, 0);
        longs(mem, STATUS, &[99, 99, 99]);
        let called = [until(FLAG_PPC), library(), delay(2), vec![0x7007, RTS]].concat();
        words_68k(mem, SECOND_68K, &called);
        longs(mem, SECOND_ARGS, &[SECOND_68K, 0, pp::ASYNC]);
    });
    run_clean(&mut rt);
    assert!(before.elapsed().as_millis() >= 200);
    for (&task, pair) in &rt.powerpc().tasks {
        for task in [task, pair.task_ppc] {
            assert!(
                !rt.timers().has_delay(task),
                "its time limit is over with it"
            );
        }
    }
    assert_eq!(statuses(&rt), [0, 0, 0]);
    assert_eq!(reg(&rt, RESULT, 0), 7);
}

/// "If an asynchronely called 68K function performs a PPC call, the call is
/// only performed when WaitFor68K is called by the PPC process."
#[test]
fn a_run_ppc_of_an_asynchronous_run_68k_waits_for_wait_for_68k() {
    for waits in [true, false] {
        let mut code = vec![
            call_with(-300, SECOND_ARGS, STATUS),
            until_ppc(FLAG_68K),
            wait_time(20_000, STATUS + 4),
            [&load(5, DATA + 8)[..], &[lwz(6, 0, 5), stw(6, 4, 5)]].concat(),
        ];
        // Without it, the end of the PowerPC code waits.
        if waits {
            code.push(call_with(WAIT_FOR_68K, RESULT, STATUS + 8));
        }
        code.push(vec![addi(3, 0, 5)]);
        let mut rt = program(&[run_ppc(ARGS)], &code, |mem| {
            mem.write_u32(ARGS + pp::FLAGS, 0);
            let called = [
                put(FLAG_68K, 1),
                run_ppc(THIRD_ARGS),
                status(3),
                put(DATA + 0x100, 1),
                vec![RTS],
            ]
            .concat();
            words_68k(mem, SECOND_68K, &called);
            longs(mem, SECOND_ARGS, &[SECOND_68K, 0, pp::ASYNC]);
            let inner = [put_ppc(DATA + 8, 1), vec![BLR]].concat();
            longs(mem, SECOND_PPC, &inner);
            longs(mem, THIRD_ARGS, &[SECOND_PPC]);
            mem.write_u32(DATA + 12, 99);
            mem.write_u32(STATUS + 12, 99);
        });
        run(&mut rt);
        assert_eq!(statuses(&rt), [0, 0, 0, 0]);
        assert_eq!(long(&rt, DATA + 12), 0, "not before WaitFor68K");
        assert_eq!(long(&rt, DATA + 8), 1);
        assert_eq!(reg(&rt, ARGS, 0), 5);
        assert_eq!(long(&rt, DATA + 0x100), 1, "the 68k code got to its end");
    }
}

/// The 68k code can't wait for PowerPC code that is on the stack of the code
/// it returns to.
#[test]
fn returning_to_powerpc_code_without_wait_for_ppc_is_reported() {
    let mut rt = program(
        &[run_ppc(ARGS)],
        &[call_with(-300, SECOND_ARGS, STATUS)],
        |mem| {
            mem.write_u32(ARGS + pp::FLAGS, 0);
            let called = [run_ppc(THIRD_ARGS), vec![RTS]].concat();
            words_68k(mem, SECOND_68K, &called);
            longs(mem, SECOND_ARGS, &[SECOND_68K]);
            longs(mem, SECOND_PPC, &[0x4800_0000]); // b .
            longs(mem, THIRD_ARGS, &[SECOND_PPC, 0, pp::ASYNC]);
        },
    );
    let error = error(&mut rt);
    assert!(error.contains("without a WaitForPPC"), "{error}");
}

/// A side that has called back is never waited for.
#[test]
fn a_call_back_that_can_never_be_made_is_reported() {
    let words = [run_ppc(ARGS), set_d(0, 1 << 20).to_vec(), exec(WAIT)];
    let mut rt = program(&words, &[call_with(-300, SECOND_ARGS, STATUS)], |_| {});
    let error = error(&mut rt);
    assert!(
        error.contains("deadlock") || error.contains("never waits"),
        "{error}"
    );
}

/// Signals: during the call each side has its own, whoever they are sent to;
/// from `WaitForPPC` on the shared ones go to the PowerPC side, which here is
/// already waiting. One pending before the call goes with it.
#[test]
fn signals_reach_the_side_they_are_sent_to_until_wait_for_ppc() {
    const CTRL_C: u32 = 1 << 12;
    const CTRL_D: u32 = 1 << 13;
    let signal = |mask| {
        let this = [vec![0x93C9], exec(-294), vec![0x2240]].concat();
        [this, set_d(0, mask).to_vec(), exec(SIGNAL)].concat()
    };
    let look = [set_d(0, 0).to_vec(), set_d(1, 0).to_vec(), exec(-306)].concat();
    let words = [
        signal(CTRL_C),
        run_ppc(ARGS),
        until(FLAG_PPC),
        signal(CTRL_D),
        delay(2),
        look,
        status(0),
        wait_for_ppc(RESULT),
        status(1),
    ];
    let code = [
        call_with(-492, CTRL_C, STATUS + 8), // WaitPPC
        put_ppc(FLAG_PPC, 1),
        call_with(-492, CTRL_D, STATUS + 12),
    ];
    let mut rt = program(&words, &code, |_| {});
    run(&mut rt);
    let [seen, status, first, second] = statuses(&rt);
    assert_eq!(seen & (CTRL_C | CTRL_D), CTRL_D);
    assert_eq!([status, first, second], [0, CTRL_C, CTRL_D]);
}

/// "A signal allocated on the 68K side is not free anymore for the mirror PPC
/// task and vice versa", during the call too.
#[test]
fn both_sides_allocate_signals_from_one_set() {
    let allocate = |n| [vec![0x70FF], exec(-330), status(n)].concat();
    let words = [
        allocate(0),
        run_ppc(ARGS),
        until(FLAG_PPC),
        allocate(1),
        put(FLAG_68K, 1),
        wait_for_ppc(RESULT),
        allocate(2),
    ];
    let code = [
        call_with(-468, u32::MAX, STATUS + 12),
        put_ppc(FLAG_PPC, 1),
        until_ppc(FLAG_68K),
        call_with(-468, u32::MAX, STATUS + 16),
    ];
    let mut rt = program(&words, &code, |_| {});
    run(&mut rt);
    let mut signals: [u32; 5] = statuses(&rt);
    signals.sort_unstable();
    assert!(signals.windows(2).all(|s| s[0] < s[1]), "{signals:?}");
    assert!(signals[4] < 32, "{signals:?}");
}

/// The process takes the PowerPC side back while that waits for a semaphore,
/// which the 68k side then can't release: another process's PowerPC code does.
#[test]
fn a_semaphore_is_the_powerpc_sides_before_and_after_wait_for_ppc() {
    use super::functions::tests::beside_with;
    const SEM: u32 = DATA + 0x300;
    let first = [
        call_with(-354, SEM, STATUS), // InitSemaphorePPC
        call_with(-378, SEM, STATUS), // ObtainSemaphorePPC
        put_ppc(FLAG_PPC, 1),
        until_ppc(FLAG_68K),
        call_with(-390, SEM, STATUS), // ReleaseSemaphorePPC
    ];
    // The process this is about.
    let second = [
        library(),
        until(FLAG_PPC),
        run_ppc(SECOND_ARGS),
        delay(2),
        put(FLAG_68K, 1),
        wait_for_ppc(RESULT),
        status(1),
        vec![RTS],
    ];
    let second_ppc = [
        call_with(-378, SEM, STATUS + 8),
        call_with(-390, SEM, STATUS + 12),
        vec![addi(3, 0, 5)],
    ];
    let mut rt = beside_with(
        &function(&first),
        &second.concat(),
        &function(&second_ppc),
        |mem| {
            mem.write_u32(SECOND_ARGS + pp::FLAGS, pp::ASYNC);
            mem.write_u32(STATUS + 4, 99);
        },
    );
    run(&mut rt);
    assert_eq!(long(&rt, STATUS + 4), PPERR_SUCCESS);
    assert_eq!(reg(&rt, RESULT, 0), 5);
    assert!(is_free(rt.memory(), SEM));
}

/// A process that ends during the call takes its PowerPC side with it.
#[test]
fn a_process_that_ends_during_the_call_ends_its_powerpc_side() {
    use super::functions::tests::beside_with;
    let first = [until_ppc(FLAG_68K)];
    let second = [
        library(),
        run_ppc(SECOND_ARGS),
        until(FLAG_PPC),
        put(FLAG_68K, 1),
        vec![RTS],
    ];
    let second_ppc = [put_ppc(FLAG_PPC, 1), vec![0x4800_0000]]; // b .
    let mut rt = beside_with(
        &function(&first),
        &second.concat(),
        &function(&second_ppc),
        |mem| {
            mem.write_u32(SECOND_ARGS + pp::FLAGS, pp::ASYNC);
        },
    );
    run(&mut rt);
    assert_eq!(rt.powerpc().tasks.len(), 1);
    assert!(!rt.powerpc().tasks.values().any(PpcTask::runs));
}

/// Software interrupts are the 68k's, but run while only the PowerPC side can:
/// here it causes one, by a message to a `PA_SOFTINT` port, that signals the
/// 68k side. Inside `Disable()` it waits for the `Enable()`.
#[test]
fn a_software_interrupt_runs_while_only_the_powerpc_side_does() {
    const PORT: u32 = DATA + 0x200;
    const MESSAGE: u32 = DATA + 0x240;
    const INTERRUPT: u32 = DATA + 0x280;
    const TASK: u32 = DATA + 0x2A0;
    let find = [vec![0x93C9], exec(-294), store_d0(TASK).to_vec()].concat();
    for disabled in [false, true] {
        let wait = [set_d(0, 1 << 20).to_vec(), exec(WAIT), status(1)].concat();
        let words = if disabled {
            vec![
                find.clone(),
                exec(DISABLE),
                run_ppc(ARGS),
                until(FLAG_PPC),
                vec![0x23F9],
                high(FLAG_68K).to_vec(),
                high(STATUS).to_vec(),
                exec(-126), // Enable
                wait,
                wait_for_ppc(RESULT),
            ]
        } else {
            vec![find.clone(), run_ppc(ARGS), wait, wait_for_ppc(RESULT)]
        };
        // PutMsgPPC
        let send = [&load(4, PORT)[..], &load(5, MESSAGE), &call_ppc(-636)].concat();
        let code = [send, wait_time(20_000, STATUS + 8), put_ppc(FLAG_PPC, 1)];
        let mut rt = program(&words, &code, |mem| {
            mem.write_u8(PORT + 14, 1); // PA_SOFTINT
            mem.write_u32(PORT + 16, INTERRUPT);
            init_list_header(mem, PORT + 20);
            mem.write_u32(INTERRUPT + 18, SECOND_68K);
            let interrupt = [
                put(FLAG_68K, 1),
                vec![0x2279],
                high(TASK).to_vec(),
                set_d(0, 1 << 20).to_vec(),
                exec(SIGNAL),
                vec![RTS],
            ]
            .concat();
            words_68k(mem, SECOND_68K, &interrupt);
        });
        run_clean(&mut rt);
        assert_eq!(statuses(&rt), [0, 1 << 20], "disabled {disabled}");
        assert_eq!(long(&rt, FLAG_68K), 1);
    }
}

/// A semaphore its PowerPC side has been handed, but hasn't woken to take, is
/// free again after the process: [`end_task`].
#[test]
fn a_semaphore_handed_to_a_powerpc_side_that_ends_is_released() {
    use super::functions::tests::beside_with;
    const SEM: u32 = DATA + 0x300;
    const MARK: u32 = DATA + 0x320;
    /// `ReleaseSemaphorePPC`, with the end of the one that gets it before that
    /// has run again.
    fn release_and_end_the_next(
        ctx: &mut HandlerContext<'_, M68kCpu>,
    ) -> Result<(), DispatchError> {
        let task_ppc = ctx.ppc.caller(ctx.current_task);
        release_and_hand_over(ctx.mem, ctx.heap, ctx.tasks, SEM, task_ppc).unwrap();
        let next = ctx.mem.read_u32(SEM + 40); // ss_Owner
        let side = ctx.ppc.tasks.get(&next).expect("a side on its own");
        let process = side.task_68k;
        end_task(ctx, process);
        Ok(())
    }
    let first = [
        call_with(-354, SEM, STATUS), // InitSemaphorePPC
        call_with(-378, SEM, STATUS), // ObtainSemaphorePPC
        put_ppc(FLAG_PPC, 1),
        until_ppc(FLAG_68K),
        wait_time(200_000, STATUS),   // the other blocks on the semaphore
        call_with(-390, SEM, STATUS), // ReleaseSemaphorePPC
        put_ppc(MARK, 1),
    ];
    let second = [
        library(),
        until(FLAG_PPC),
        run_ppc(SECOND_ARGS),
        until(MARK),
        vec![RTS],
    ];
    let second_ppc = [put_ppc(FLAG_68K, 1), call_with(-378, SEM, STATUS + 8)];
    let mut rt = beside_with(
        &function(&first),
        &second.concat(),
        &function(&second_ppc),
        |mem| mem.write_u32(SECOND_ARGS + pp::FLAGS, pp::ASYNC),
    );
    let calls = rt.ppc_calls_mut();
    let call = calls
        .iter_mut()
        .find(|call| call.name == "ReleaseSemaphorePPC")
        .unwrap();
    call.handler = Some(super::functions::Function::Own(release_and_end_the_next));
    run(&mut rt);
    assert!(is_free(rt.memory(), SEM));
}

/// To the end, as a debugger has it run that sets no breakpoints.
pub(super) fn run_debugged(rt: &mut Runtime<M68kCpu>) {
    use crate::dispatch::{DebugLimits, DebugStop};
    let started = Instant::now();
    loop {
        assert!(
            started.elapsed().as_secs() < 60,
            "something never ran again"
        );
        let mut limits = DebugLimits {
            breakpoints: &[],
            budget: u64::MAX,
            deadline: Some(Instant::now() + std::time::Duration::from_millis(5)),
        };
        match rt.run_debug(&mut Vec::new(), None, &mut limits).unwrap() {
            DebugStop::BudgetExhausted => {}
            stop => {
                assert!(matches!(stop, DebugStop::Exited(_)), "{stop:?}");
                break;
            }
        }
    }
}

/// A debugger doesn't have tasks preempted, but the 68k still gets its turn
/// beside PowerPC code that waits for it in a loop.
#[test]
fn under_a_debugger_powerpc_code_that_spins_lets_the_68k_go_on() {
    let words = [
        run_ppc(ARGS),
        delay(1),
        put(FLAG_68K, 1),
        wait_for_ppc(RESULT),
    ];
    let code = [until_ppc(FLAG_68K), vec![addi(3, 0, 4)]];
    let mut rt = program(&words, &code, |_| {});
    run_debugged(&mut rt);
    assert_eq!(reg(&rt, RESULT, 0), 4);
}

/// Inside `Forbid()` the 68k keeps its processor on a real machine, so its
/// `tc_Switch` and `tc_Launch` are not called for the PowerPC code's turns.
#[test]
fn the_switch_hooks_are_not_called_for_a_turn_inside_forbid() {
    use crate::exectask::{TC_FLAGS, TC_LAUNCH_OFFSET, TC_SWITCH_OFFSET, TF_LAUNCH, TF_SWITCH};
    let mut task = 0;
    // The words depend on where the task is, which is the same in every run.
    for _ in 0..2 {
        // move.b #flags,tc_Flags
        let flags = |value: u8| {
            let at = high(task + TC_FLAGS);
            vec![0x13FC, value.into(), at[0], at[1]]
        };
        let words = [
            exec(FORBID),
            flags(TF_SWITCH | TF_LAUNCH),
            run_ppc(ARGS),
            until(FLAG_PPC),
            put(FLAG_68K, 1),
            until(FLAG_PPC + 8),
            flags(0),
            exec(-138), // Permit
            wait_for_ppc(RESULT),
            status(0),
        ];
        let code = [
            put_ppc(FLAG_PPC, 1),
            until_ppc(FLAG_68K),
            put_ppc(FLAG_PPC + 8, 1),
        ];
        let mut rt = program(&words, &code, |mem| {
            mem.write_u32(STATUS, 99);
            mem.write_u16(DATA + 0x300, 0x4AFC); // ILLEGAL, if one is called
        });
        if task == 0 {
            task = rt.current_task();
            continue;
        }
        assert_eq!(rt.current_task(), task);
        let mem = rt.memory_mut();
        mem.write_u32(task + TC_SWITCH_OFFSET, DATA + 0x300);
        mem.write_u32(task + TC_LAUNCH_OFFSET, DATA + 0x300);
        // Not the launch that comes with time alone.
        rt.set_launch_tick(std::time::Duration::from_secs(1000));
        run(&mut rt);
        assert_eq!(statuses(&rt), [PPERR_SUCCESS]);
    }
}
