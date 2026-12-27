//! Tests of PowerPC tasks that belong to no 68k process: [`super::tasks`].

use super::async_tests::*;
use super::functions::tests::{high, until};
use super::tests::*;
use super::*;
use crate::backend::M68kCpu;
use crate::dispatch::{DOS_LIBRARY_BASE, EXEC_BASE_THISTASK_OFFSET, EXEC_LIBRARY_BASE, Runtime};
use crate::exectask::PR_WINDOW_PTR_OFFSET;
use crate::memory::FlatMemory;

/// Where the parts of these programs are, beside those of [`super::tests`]:
/// the code of a second task or a callback, tag lists, names, and results.
pub(super) const THIRD_PPC: u32 = SECOND_PPC + 0x200;
pub(super) const TAGS: u32 = DATA + 0x600;
const SECOND_TAGS: u32 = DATA + 0x680;
const NAME: u32 = DATA + 0x700;
const SECOND_NAME: u32 = DATA + 0x710;
const FLAG: u32 = DATA;
const SECOND_FLAG: u32 = DATA + 4;
/// What the calls of the first task return.
const MADE: u32 = DATA + 0x10;
/// What the tests' tasks leave.
const LEFT: u32 = DATA + 0x100;
/// For a message, a port or a semaphore.
const OBJECT: u32 = DATA + 0x200;

const CREATE_TASK_PPC: i32 = -336;
const DELETE_TASK_PPC: i32 = -342;
const FIND_TASK_PPC: i32 = -348;
const FIND_TASK_BY_ID: i32 = -738;

const TASKATTR: u32 = 0x8010_0000;
const CODE: u32 = TASKATTR;
const EXITCODE: u32 = TASKATTR + 1;
const NAMED: u32 = TASKATTR + 2;
const PRI: u32 = TASKATTR + 3;
const STACKSIZE: u32 = TASKATTR + 4;
const R2: u32 = TASKATTR + 5;
const SNOOP: u32 = 0x8010_3000;

fn lvo(name: &str) -> i32 {
    let mut entries = POWERPC_LVOS.iter();
    entries.find(|entry| entry.name == name).unwrap().lvo
}

/// A program whose main task's PowerPC code is `main`, which can create one
/// with [`TAGS`]: "worker", whose code is `task`. When `main` has returned, the
/// 68k waits a little for the ends of processes.
pub(super) fn program(
    main: &[Vec<u32>],
    task: &[Vec<u32>],
    setup: impl FnOnce(&mut FlatMemory),
) -> Runtime<M68kCpu> {
    let words = [run_ppc(ARGS), delay(2), vec![RTS]].concat();
    runtime(&words, |mem| {
        put_code(mem, CODE_PPC, main);
        put_code(mem, SECOND_PPC, task);
        longs(mem, ARGS, &[CODE_PPC]);
        longs(mem, TAGS, &[CODE, SECOND_PPC, NAMED, NAME, 0]);
        longs(mem, SECOND_TAGS, &[CODE, THIRD_PPC, NAMED, SECOND_NAME, 0]);
        write_c_string(mem, NAME, b"worker");
        write_c_string(mem, SECOND_NAME, b"other");
        setup(mem);
    })
}

/// A function of its own, which has the library's base in `r31`.
pub(super) fn put_code(mem: &mut FlatMemory, at: u32, code: &[Vec<u32>]) {
    let base = load(31, SECOND_ARGS + pp::REGS + 4 * 14);
    let base = [&base[..], &[lwz(31, 0, 31)]].concat();
    let code = function(&[&[base], code].concat());
    let room = if at == CODE_PPC { 256 } else { 128 };
    assert!(code.len() < room);
    longs(mem, at, &code);
}

pub(super) fn create(tags: u32) -> Vec<u32> {
    call_with(CREATE_TASK_PPC, tags, MADE)
}

/// A call whose argument is the long at `at`, and the second this value.
fn call_on(lvo: i32, at: u32, second: u32, result: u32) -> Vec<u32> {
    [
        &load(4, at)[..],
        &[lwz(4, 0, 4)],
        &load(5, second),
        &call_ppc(lvo),
        &load(5, result),
        &[stw(3, 0, 5)],
    ]
    .concat()
}

/// Spins until there is no task with this number. The main task's is 1.
pub(super) fn until_gone(id: u32) -> Vec<u32> {
    // cmpwi r3,0; bne to the first
    [
        &load(4, id)[..],
        &call_ppc(FIND_TASK_BY_ID),
        &[0x2C03_0000, 0x4082_FFE4],
    ]
    .concat()
}

/// Leaves a register at `at`.
fn leave(register: u32, at: u32) -> Vec<u32> {
    [&load(12, at)[..], &[stw(register, 0, 12)]].concat()
}

/// The program's 68k memory in use, once it has ended.
fn blocks_left(rt: &mut Runtime<M68kCpu>) -> usize {
    rt.heap_mut().live_alloc_count()
}

/// Only the main task is left, and with it as much memory as if there had
/// never been another.
fn assert_only_main_left(rt: &mut Runtime<M68kCpu>) {
    assert_eq!(rt.powerpc().tasks.len(), 1);
    let mut alone = program(&[], &[], |_| {});
    run(&mut alone);
    assert_eq!(blocks_left(rt), blocks_left(&mut alone));
}

#[test]
fn a_new_task_has_its_registers_name_and_exit_code() {
    let main = [create(TAGS), until_gone(2)];
    let mut task: Vec<_> = (0..9).map(|n| leave(2 + n, LEFT + 4 * n)).collect();
    task.push(call_with(FIND_TASK_PPC, 0, LEFT + 0x24));
    task.push(call_with(FIND_TASK_PPC, NAME, LEFT + 0x28));
    task.push(vec![addi(2, 0, 1)]);
    // The exit code gets `r2` as it was, and returns too.
    let exit = [leave(2, LEFT + 0x2C)];
    let mut rt = program(&main, &task, |mem| {
        put_code(mem, THIRD_PPC, &exit);
        longs(mem, TAGS + 16, &[EXITCODE, THIRD_PPC, PRI, -3i32 as u32]);
        for n in 0..9 {
            longs(mem, TAGS + 32 + 8 * n, &[R2 + n, 1000 + n]);
        }
    });
    run_clean(&mut rt);
    let registers: Vec<u32> = (0..9).map(|n| long(&rt, LEFT + 4 * n)).collect();
    assert_eq!(registers, (1000..1009).collect::<Vec<_>>());
    let made = long(&rt, MADE);
    assert_ne!(made, 0);
    assert_eq!(long(&rt, LEFT + 0x24), made);
    assert_eq!(long(&rt, LEFT + 0x28), made);
    assert_eq!(long(&rt, LEFT + 0x2C), 1000);
    assert_only_main_left(&mut rt);
}

/// Both "MUST be specified".
#[test]
fn there_is_no_task_without_code_or_a_name() {
    for wrong in [[NAMED, NAME], [CODE, SECOND_PPC]] {
        let mut rt = program(&[create(TAGS)], &[], |mem| {
            mem.write_u32(MADE, 99);
            longs(mem, TAGS, &[wrong[0], wrong[1], 0]);
        });
        run(&mut rt);
        assert_eq!(long(&rt, MADE), 0);
        assert_only_main_left(&mut rt);
    }
}

/// Its 68k calls are made by a process of its own, which can wait while the
/// main task goes on; and the two tasks run beside each other.
#[test]
fn a_new_task_calls_the_68k_as_a_process_of_its_own() {
    let main = [
        create(TAGS),
        until_ppc(FLAG),
        put_ppc(SECOND_FLAG, 1),
        until_gone(2),
    ];
    let run_68k = [&load(4, SECOND_ARGS)[..], &call_ppc(-300)].concat();
    let task = [put_ppc(FLAG, 1), until_ppc(SECOND_FLAG), run_68k];
    let mut rt = program(&main, &task, |mem| {
        let find_task = [
            &[0x2F0E, 0x93C9][..], // move.l a6,-(sp); suba.l a1,a1
            &set_a(6, EXEC_LIBRARY_BASE),
            &call(-294),
            &store_d0(LEFT),
            &[0x2040, 0x23E8, LN_NAME as u16], // movea.l d0,a0; move.l ln_Name(a0),...
            &high(LEFT + 4),
            &[0x2C5F],
            &delay(1),
            &[RTS],
        ]
        .concat();
        words_68k(mem, SECOND_68K, &find_task);
        longs(mem, SECOND_ARGS, &[SECOND_68K]);
    });
    let main_task = rt.current_task();
    run_clean(&mut rt);
    let process = long(&rt, LEFT);
    assert!(process != 0 && process != main_task);
    assert_only_main_left(&mut rt);
}

/// The process is called after the task, as PiStorm's library has it.
#[test]
fn the_process_of_a_new_task_has_its_name() {
    let mut rt = program(&[create(TAGS)], &[vec![0x4800_0000]], |_| {});
    run(&mut rt);
    let made = long(&rt, MADE);
    let tasks = &rt.powerpc().tasks;
    let pair = tasks.values().find(|pair| pair.task_ppc == made).unwrap();
    let mem = rt.memory();
    let name = |task: u32| read_c_string(mem, mem.read_u32(task + LN_NAME));
    assert_eq!(name(made), b"worker");
    assert_eq!(name(pair.task_68k), b"worker_68K");
    assert_eq!(mem.read_u32(made + task_ppc::ID), 2);
}

/// `DeleteTaskPPC(NULL)`, also from PowerPC code that 68k code has called for
/// it: the calls that wait are over.
#[test]
fn a_task_can_delete_itself_in_a_nested_call() {
    let delete = call_with(DELETE_TASK_PPC, 0, LEFT);
    let nested = [&load(4, SECOND_ARGS)[..], &call_ppc(-300)].concat();
    for (task, inner) in [(delete.clone(), vec![]), (nested, delete)] {
        let main = [create(TAGS), until_gone(2)];
        let mut rt = program(&main, &[task, put_ppc(LEFT, 1)], |mem| {
            put_code(mem, THIRD_PPC, &[inner, put_ppc(LEFT, 2)]);
            let words = [&library()[..], &run_ppc(THIRD_ARGS), &put(LEFT, 3), &[RTS]].concat();
            words_68k(mem, SECOND_68K, &words);
            longs(mem, SECOND_ARGS, &[SECOND_68K]);
            longs(mem, THIRD_ARGS, &[THIRD_PPC]);
        });
        run_clean(&mut rt);
        assert_eq!(long(&rt, LEFT), 0, "nothing after it has run");
        assert_only_main_left(&mut rt);
    }
}

/// Whatever the other is doing: waiting for a signal, the time or a semaphore,
/// in 68k code, there in `Forbid()`, waiting in it, or running.
#[test]
fn a_task_can_delete_another() {
    let run_68k = [&load(4, SECOND_ARGS)[..], &call_ppc(-300)].concat();
    let forbid = [&set_a(6, EXEC_LIBRARY_BASE)[..], &call(-132), &[0x60FE]].concat();
    for (what, words) in [
        (call_with(lvo("WaitPPC"), 0x2000, LEFT), vec![]),
        (wait_time(50_000_000, LEFT), vec![]),
        (call_with(-378, OBJECT, LEFT), vec![]), // ObtainSemaphorePPC
        (run_68k.clone(), delay(5000)),
        (run_68k.clone(), forbid),
        (run_68k, vec![0x60FE]), // bra.s to itself
        (vec![0x4800_0000], vec![]),
    ] {
        let main = [
            call_with(-354, OBJECT, LEFT), // InitSemaphorePPC
            call_with(-378, OBJECT, LEFT),
            create(TAGS),
            until_ppc(FLAG),
            wait_time(3000, LEFT),
            call_on(DELETE_TASK_PPC, MADE, 0, LEFT),
            // It is gone at once.
            call_with(FIND_TASK_PPC, NAME, MADE + 4),
            call_with(-390, OBJECT, LEFT), // ReleaseSemaphorePPC
        ];
        let mut rt = program(&main, &[put_ppc(FLAG, 1), what, put_ppc(FLAG, 2)], |mem| {
            mem.write_u32(MADE + 4, 99);
            words_68k(mem, SECOND_68K, &[words, vec![RTS]].concat());
            longs(mem, SECOND_ARGS, &[SECOND_68K]);
        });
        let started = Instant::now();
        run_clean(&mut rt);
        assert!(started.elapsed().as_secs() < 40);
        assert_eq!(rt.timers().earliest_deadline(), None);
        assert_eq!(long(&rt, FLAG), 1);
        assert_eq!(long(&rt, MADE + 4), 0);
        assert!(is_free(rt.memory(), OBJECT));
        assert_only_main_left(&mut rt);
    }
}

#[test]
fn delete_task_ppc_is_for_tasks_that_create_task_ppc_made() {
    let mut rt = program(&[call_with(DELETE_TASK_PPC, 0, LEFT)], &[], |_| {});
    let message = error(&mut rt);
    assert!(
        message.contains("the PowerPC side of a process"),
        "{message}"
    );
    let mut rt = program(&[call_with(DELETE_TASK_PPC, DATA, LEFT)], &[], |_| {});
    let message = error(&mut rt);
    assert!(message.contains("is no PowerPC task"), "{message}");
}

/// `TASKATTR_NOTIFYMSG`: the message comes to its reply port when the task is
/// gone.
#[test]
fn the_end_of_a_task_is_notified() {
    let port = MADE + 8;
    let main = [
        call_with(-600, 0, port), // CreateMsgPortPPC
        // move it to mn_ReplyPort
        [
            &load(4, port)[..],
            &[lwz(6, 0, 4)],
            &load(4, OBJECT),
            &[stw(6, 14, 4)],
        ]
        .concat(),
        create(TAGS),
        call_on(lvo("WaitPortPPC"), port, 0, LEFT),
        call_with(FIND_TASK_PPC, NAME, LEFT + 4),
        call_on(lvo("GetMsgPPC"), port, 0, LEFT + 8),
        call_on(lvo("DeleteMsgPortPPC"), port, 0, LEFT + 12),
    ];
    let mut rt = program(&main, &[wait_time(2000, LEFT + 16)], |mem| {
        mem.write_u32(LEFT + 4, 99);
        longs(mem, TAGS + 16, &[TASKATTR + 21, OBJECT, 0]);
    });
    run_clean(&mut rt);
    assert_eq!(long(&rt, LEFT), OBJECT);
    assert_eq!(long(&rt, LEFT + 4), 0);
    assert_eq!(long(&rt, LEFT + 8), OBJECT);
    assert_only_main_left(&mut rt);
}

/// Callbacks get what the autodoc says, the newest first, until they end.
#[test]
fn snoop_task_calls_back_at_the_start_and_the_end() {
    // Appends r2 to r6 to the longs from LEFT on, whose end FLAG has.
    let mut callback: Vec<Vec<u32>> = vec![[&load(12, FLAG)[..], &[lwz(11, 0, 12)]].concat()];
    callback.push((0..5).map(|n| stw(2 + n, 4 * n as i32, 11)).collect());
    callback.push(vec![addi(11, 11, 20), stw(11, 0, 12)]);
    // It may make calls.
    callback.push(call_with(FIND_TASK_PPC, 0, MADE + 0x20));
    let snoop = |tags: u32, id: u32| call_with(lvo("SnoopTask"), tags, id);
    let main = [
        snoop(OBJECT, MADE + 4),
        snoop(OBJECT + 0x20, MADE + 8),
        snoop(OBJECT + 0x40, MADE + 12),
        snoop(OBJECT + 0x60, MADE + 16),
        create(TAGS),
        until_gone(2),
        call_on(lvo("EndSnoopTask"), MADE + 4, 0, LEFT - 4),
        call_on(lvo("EndSnoopTask"), MADE + 8, 0, LEFT - 4),
        call_on(lvo("EndSnoopTask"), MADE + 12, 0, LEFT - 4),
        call_with(lvo("EndSnoopTask"), 0, LEFT - 4),
        create(TAGS),
        until_gone(3),
    ];
    let mut rt = program(&main, &[], |mem| {
        put_code(mem, THIRD_PPC, &callback);
        mem.write_u32(FLAG, LEFT);
        mem.write_u32(MADE + 16, 99);
        for (n, kind) in [(0, 1), (1, 1), (2, 2), (3, 3)] {
            let tags = [SNOOP, THIRD_PPC, SNOOP + 1, 100 + n, SNOOP + 2, kind, 0];
            longs(mem, OBJECT + 0x20 * n, &tags);
        }
    });
    run_clean(&mut rt);
    let side = |rt: &Runtime<M68kCpu>| rt.powerpc().tasks.values().next().unwrap().task_ppc;
    let main_ppc = side(&rt);
    assert_eq!(long(&rt, MADE + 16), 0, "no such type");
    assert_eq!(long(&rt, FLAG), LEFT + 3 * 20, "none for the second task");
    let call =
        |n: u32| -> [u32; 5] { std::array::from_fn(|i| long(&rt, LEFT + 20 * n + 4 * i as u32)) };
    let made = call(0)[1];
    assert_eq!(call(0), [101, made, SECOND_PPC, main_ppc, 1]);
    assert_eq!(call(1), [100, made, SECOND_PPC, main_ppc, 1]);
    assert_eq!(call(2)[..2], [102, made]);
    assert_only_main_left(&mut rt);
}

/// A process's first `RunPPC` is a new task too, whose creator is the 68k; and
/// one that deletes another calls back for it, before it is gone.
#[test]
fn snoop_task_sees_run_ppc_and_tasks_that_are_deleted() {
    let callback = [
        leave(4, LEFT),
        leave(5, LEFT + 4),
        leave(6, LEFT + 8),
        leave(3, LEFT + 12),
    ];
    let words = [&until(FLAG)[..], &library(), &run_ppc(SECOND_ARGS), &[RTS]].concat();
    let start = &[SNOOP, THIRD_PPC, SNOOP + 2, 1, 0];
    let main = [
        call_with(lvo("SnoopTask"), OBJECT, MADE),
        put_ppc(FLAG, 1),
        until_ppc(LEFT + 12),
        until_ppc(SECOND_FLAG),
    ];
    let mut rt = program(&main, &[put_ppc(SECOND_FLAG, 1)], |mem| {
        put_code(mem, THIRD_PPC, &callback);
        longs(mem, OBJECT, start);
        longs(mem, SECOND_ARGS, &[SECOND_PPC]);
        words_68k(mem, SECOND_68K, &words);
        // The other process.
        longs(mem, SECOND_TAGS, &[0x8000_03EB, SECOND_68K, 0]);
        let main = [
            &[0x2F0E][..],
            &set_a(6, DOS_LIBRARY_BASE),
            &set_d(1, SECOND_TAGS),
            &call(-498),
            &store_d0(MADE + 4),
            &[0x2C5F],
            &run_ppc(ARGS),
            &delay(2),
            &[RTS],
        ]
        .concat();
        words_68k(mem, SECOND_68K + 0x200, &main);
        words_68k(mem, SECOND_68K + 0x3F0, &[RTS]);
    });
    // The program's own words are too short for it.
    let jump = [&[0x4EF9][..], &high(SECOND_68K + 0x200)].concat();
    let at = find_run_ppc(rt.memory());
    words_68k(rt.memory_mut(), at, &jump);
    run_clean(&mut rt);
    assert_eq!(long(&rt, LEFT), SECOND_PPC);
    assert_eq!(long(&rt, LEFT + 4), long(&rt, MADE + 4));
    assert_eq!(long(&rt, LEFT + 8), 2);

    let main = [
        call_with(lvo("SnoopTask"), OBJECT, MADE + 4),
        create(TAGS),
        call_on(DELETE_TASK_PPC, MADE, 0, LEFT + 16),
        call_with(FIND_TASK_PPC, NAME, LEFT + 16),
    ];
    let callback = [leave(3, LEFT), call_with(FIND_TASK_PPC, NAME, LEFT + 4)];
    let mut rt = program(&main, &[vec![0x4800_0000]], |mem| {
        put_code(mem, THIRD_PPC, &callback);
        longs(mem, OBJECT, &[SNOOP, THIRD_PPC, SNOOP + 2, 2, 0]);
        mem.write_u32(LEFT + 16, 99);
    });
    run_clean(&mut rt);
    let made = long(&rt, MADE);
    assert_eq!([0, 4, 16].map(|n| long(&rt, LEFT + n)), [made, made, 0]);
    assert_only_main_left(&mut rt);
}

/// Where the program calls `RunPPC` for [`ARGS`].
fn find_run_ppc(mem: &FlatMemory) -> u32 {
    let words = run_ppc(ARGS);
    let start = crate::backend::TRAP_TABLE_END;
    let is_there = |at: &u32| {
        (*at..)
            .step_by(2)
            .zip(&words)
            .all(|(a, &w)| mem.read_u16(a) == w)
    };
    (start..start + 0x400).step_by(2).find(is_there).unwrap()
}

/// `CreatePPCTask`, from a process that had no PowerPC side.
#[test]
fn the_68k_can_create_a_task() {
    let words = [
        set_saved(),
        set_a(0, TAGS).to_vec(),
        call(-102).to_vec(),
        store_d0(MADE).to_vec(),
        store_a6(MADE + 4).to_vec(),
        store_saved(RESULTS).to_vec(),
        until(LEFT),
        delay(2),
        vec![RTS],
    ]
    .concat();
    const RESULTS: u32 = DATA + 0x40;
    let mut rt = runtime(&words, |mem| {
        put_code(mem, SECOND_PPC, &[leave(3, LEFT)]);
        longs(mem, TAGS, &[CODE, SECOND_PPC, NAMED, NAME, R2 + 1, 42, 0]);
        write_c_string(mem, NAME, b"worker");
    });
    run_clean(&mut rt);
    assert_ne!(long(&rt, MADE), 0);
    assert_eq!(long(&rt, MADE + 4), long(&rt, ARGS + pp::REGS + 4 * 14));
    assert_eq!(long(&rt, LEFT), 42);
    assert_eq!(saved(&rt, RESULTS), SAVED);
    assert_only_main_left(&mut rt);
}

/// The NICE value has limits, and `TASKATTR_MOTHERPRI` is for both.
#[test]
fn priorities_and_nice_values_are_kept() {
    let main = [
        call_with(FIND_TASK_PPC, 0, MADE + 4),
        call_on(lvo("SetNiceValue"), MADE + 4, -100i32 as u32, LEFT),
        call_on(lvo("SetTaskPriPPC"), MADE + 4, -7i32 as u32, LEFT + 4),
        create(TAGS),
        call_on(lvo("SetNiceValue"), MADE, 3, LEFT + 8),
        call_on(lvo("SetTaskPriPPC"), MADE, 9, LEFT + 12),
        call_on(lvo("SetNiceValue"), MADE, 0, LEFT + 16),
        call_on(lvo("SetTaskPriPPC"), MADE, 0, LEFT + 20),
        call_with(lvo("SetNiceValue"), 0, LEFT + 24),
        call_with(FIND_TASK_BY_ID, 2, LEFT + 28),
    ];
    let mother = [TASKATTR + 15, 1, PRI, 5, TASKATTR + 18, 5, 0];
    let own = [PRI, 5, TASKATTR + 18, 50, 0];
    for (tags, nice, priority) in [(&mother[..], -20i32, -7i32), (&own[..], 20, 5)] {
        let mut rt = program(&main, &[vec![0x4800_0000]], |mem| {
            longs(mem, TAGS + 16, tags);
        });
        run(&mut rt);
        let left: Vec<i32> = (0..7).map(|n| long(&rt, LEFT + 4 * n) as i32).collect();
        assert_eq!(left, [0, 0, nice, priority, 3, 9, 0]);
        assert_eq!(long(&rt, LEFT + 28), long(&rt, MADE));
    }
}

/// PowerPC code that runs beside its process, in an asynchronous call, creates
/// one; and the end of a task waits for 68k code it runs asynchronously.
#[test]
fn asynchronous_calls_and_tasks_go_together() {
    let main = [create(TAGS), until_gone(2), put_ppc(SECOND_FLAG, 1)];
    let run_68k = [&load(4, SECOND_ARGS)[..], &call_ppc(-300)].concat();
    // movea.l ThisTask,a0; move.l pr_WindowPtr(a0),...
    let window = [
        &[0x2079][..],
        &high(EXEC_LIBRARY_BASE + EXEC_BASE_THISTASK_OFFSET),
        &[0x23E8, PR_WINDOW_PTR_OFFSET as u16],
        &high(LEFT + 4),
    ]
    .concat();
    let mut rt = program(&[], &[run_68k], |mem| {
        put_code(mem, CODE_PPC, &main);
        mem.write_u32(ARGS + pp::FLAGS, pp::ASYNC);
        longs(mem, SECOND_ARGS, &[SECOND_68K, 0, pp::ASYNC]);
        words_68k(
            mem,
            SECOND_68K,
            &[delay(1), window, put(LEFT, 1), vec![RTS]].concat(),
        );
        let words = [
            run_ppc(ARGS),
            until(SECOND_FLAG),
            wait_for_ppc(THIRD_ARGS),
            delay(2),
        ];
        words_68k(
            mem,
            SECOND_68K + 0x200,
            &[words.concat(), vec![RTS]].concat(),
        );
    });
    let at = find_run_ppc(rt.memory());
    let jump = [&[0x4EF9][..], &high(SECOND_68K + 0x200)].concat();
    words_68k(rt.memory_mut(), at, &jump);
    let process = rt.current_task();
    rt.memory_mut()
        .write_u32(process + PR_WINDOW_PTR_OFFSET, 0x1234);
    run_clean(&mut rt);
    assert_eq!(long(&rt, LEFT), 1);
    assert_eq!(long(&rt, LEFT + 4), 0x1234, "its parent is the process");
    assert_eq!(rt.powerpc().tasks.len(), 1);
}

/// "No new tasks are created" while another has the list locked.
#[test]
fn create_task_ppc_waits_for_the_task_list() {
    let main = [
        create(TAGS),
        until_ppc(FLAG),
        create(SECOND_TAGS), // blocks
        [&load(4, SECOND_FLAG)[..], &[lwz(6, 0, 4)], &leave(6, LEFT)].concat(),
        until_gone(3),
    ];
    let task = [
        call_with(lvo("LockTaskList"), 0, LEFT + 4),
        put_ppc(FLAG, 1),
        wait_time(20_000, LEFT + 8),
        put_ppc(SECOND_FLAG, 1),
        call_with(lvo("UnLockTaskList"), 0, LEFT + 4),
    ];
    let mut rt = program(&main, &task, |mem| put_code(mem, THIRD_PPC, &[]));
    run_clean(&mut rt);
    assert_eq!(long(&rt, LEFT), 1);
    assert_only_main_left(&mut rt);
}

/// The WarpOS demonstration's: many tasks, each waiting for a signal, with a
/// larger stack than the least.
#[test]
fn many_tasks_run_and_are_signalled() {
    const TASKS: u32 = 9;
    // SIGBREAKF_CTRL_C: one it needs not allocate, for that would clear it.
    const SIGNAL: u32 = 1 << 12;
    let made = |n: u32| MADE + 4 * n;
    let mut main: Vec<_> = (0..TASKS)
        .map(|n| call_with(CREATE_TASK_PPC, TAGS, made(n)))
        .collect();
    main.extend((0..TASKS).map(|n| call_on(lvo("SignalPPC"), made(n), SIGNAL, LEFT)));
    let main = [main.concat(), until_gone(1 + TASKS)];
    // All leave the same.
    let task = [call_with(lvo("WaitPPC"), SIGNAL, LEFT + 8)];
    let mut rt = program(&main, &task, |mem| {
        longs(mem, TAGS + 16, &[STACKSIZE, 0x2_0001, 0]);
    });
    run_clean(&mut rt);
    assert_eq!(long(&rt, LEFT + 8), SIGNAL);
    let mut all: Vec<_> = (0..TASKS).map(|n| long(&rt, made(n))).collect();
    all.dedup();
    assert_eq!(all.len() as u32, TASKS);
    assert_only_main_left(&mut rt);
}

/// Whatever a callback for its start does, the new task runs after that: its
/// structure is there for all of them, and it can't end before it has started.
#[test]
fn a_new_task_starts_after_the_callbacks() {
    let callback = [
        wait_time(20_000, LEFT + 12),
        [&load(4, FLAG)[..], &[lwz(6, 0, 4)], &leave(6, LEFT)].concat(),
        call_with(FIND_TASK_PPC, NAME, LEFT + 4),
    ];
    let main = [
        call_with(lvo("SnoopTask"), OBJECT, MADE + 4),
        create(TAGS),
        until_gone(2),
    ];
    let mut rt = program(&main, &[put_ppc(FLAG, 1)], |mem| {
        put_code(mem, THIRD_PPC, &callback);
        longs(mem, OBJECT, &[SNOOP, THIRD_PPC, SNOOP + 2, 1, 0]);
        mem.write_u32(LEFT, 99);
    });
    run_clean(&mut rt);
    assert_eq!(long(&rt, LEFT), 0);
    assert_eq!(long(&rt, LEFT + 4), long(&rt, MADE));
    assert_eq!(long(&rt, FLAG), 1);
    assert_only_main_left(&mut rt);
}

/// A task to be deleted does nothing more while the callbacks for that run: it
/// can't end by itself, which would call them again.
#[test]
fn a_task_to_be_deleted_is_held_during_the_callbacks() {
    let callback = [
        put_ppc(FLAG, 1),
        wait_time(20_000, LEFT + 12),
        [
            &load(4, LEFT)[..],
            &[lwz(6, 0, 4), addi(6, 6, 1), stw(6, 0, 4)],
        ]
        .concat(),
    ];
    let main = [
        call_with(lvo("SnoopTask"), OBJECT, MADE + 4),
        create(TAGS),
        call_on(DELETE_TASK_PPC, MADE, 0, LEFT + 16),
        call_with(FIND_TASK_BY_ID, 2, LEFT + 4),
    ];
    let mut rt = program(&main, &[until_ppc(FLAG), put_ppc(SECOND_FLAG, 1)], |mem| {
        put_code(mem, THIRD_PPC, &callback);
        longs(mem, OBJECT, &[SNOOP, THIRD_PPC, SNOOP + 2, 2, 0]);
        mem.write_u32(LEFT + 4, 99);
    });
    run_clean(&mut rt);
    assert_eq!(long(&rt, LEFT), 1);
    assert_eq!(long(&rt, LEFT + 4), 0);
    assert_eq!(long(&rt, SECOND_FLAG), 0);
    assert_only_main_left(&mut rt);
}

/// The newer of two callbacks ends the older, which isn't called any more.
#[test]
fn end_snoop_task_is_for_the_event_under_way_too() {
    let callback = [
        call_on(lvo("EndSnoopTask"), MADE + 4, 0, LEFT + 4),
        [
            &load(4, LEFT)[..],
            &[lwz(6, 0, 4), addi(6, 6, 1), stw(6, 0, 4)],
        ]
        .concat(),
    ];
    let main = [
        call_with(lvo("SnoopTask"), OBJECT, MADE + 4),
        call_with(lvo("SnoopTask"), OBJECT, MADE + 8),
        create(TAGS),
        until_gone(2),
    ];
    let mut rt = program(&main, &[], |mem| {
        put_code(mem, THIRD_PPC, &callback);
        longs(mem, OBJECT, &[SNOOP, THIRD_PPC, SNOOP + 2, 1, 0]);
    });
    run_clean(&mut rt);
    assert_eq!(long(&rt, LEFT), 1);
    assert_only_main_left(&mut rt);
}

/// Its code has returned, but its process can't end while the 68k is in
/// `Forbid()`: to be deleted then is nothing new for it.
#[test]
fn a_task_that_is_just_ending_can_be_deleted() {
    let main = [
        until_ppc(FLAG),
        create(TAGS),
        wait_time(50_000, LEFT),
        call_on(DELETE_TASK_PPC, MADE, 0, LEFT),
        put_ppc(SECOND_FLAG, 1),
    ];
    let mut rt = program(&[], &[put_ppc(LEFT + 4, 1)], |mem| {
        put_code(mem, CODE_PPC, &main);
        mem.write_u32(ARGS + pp::FLAGS, pp::ASYNC);
        let words = [
            run_ppc(ARGS),
            exec(-132), // Forbid
            put(FLAG, 1),
            until(SECOND_FLAG),
            exec(-138), // Permit
            wait_for_ppc(THIRD_ARGS),
            delay(2),
            vec![RTS],
        ];
        words_68k(mem, SECOND_68K + 0x200, &words.concat());
    });
    let at = find_run_ppc(rt.memory());
    let jump = [&[0x4EF9][..], &high(SECOND_68K + 0x200)].concat();
    words_68k(rt.memory_mut(), at, &jump);
    run_clean(&mut rt);
    assert_eq!(long(&rt, LEFT + 4), 1);
    assert_eq!(rt.powerpc().tasks.len(), 1);
}

/// A debugger doesn't have tasks preempted, but these get their turns.
#[test]
fn under_a_debugger_tasks_that_spin_let_each_other_go_on() {
    let main = [
        create(TAGS),
        until_ppc(FLAG),
        put_ppc(SECOND_FLAG, 1),
        until_gone(2),
    ];
    let mut rt = program(&main, &[put_ppc(FLAG, 1), until_ppc(SECOND_FLAG)], |_| {});
    run_debugged(&mut rt);
    assert_only_main_left(&mut rt);
}

/// A software interrupt runs on the stack of whichever task there is. When that
/// is deleted in the middle of one, others still run.
#[test]
fn software_interrupts_go_on_after_the_task_they_ran_on() {
    const PORT: u32 = OBJECT;
    const INTERRUPT: u32 = OBJECT + 0x40;
    let send = |message: u32| [&load(4, PORT)[..], &load(5, message), &call_ppc(-636)].concat();
    let main = [
        create(TAGS),
        until_ppc(FLAG),
        call_on(DELETE_TASK_PPC, MADE, 0, LEFT + 4),
        put_ppc(SECOND_FLAG, 1),
        send(OBJECT + 0x80),
        until_ppc(LEFT),
    ];
    let mut rt = program(&main, &[send(OBJECT + 0x60)], |mem| {
        mem.write_u8(PORT + 14, 1); // PA_SOFTINT
        mem.write_u32(PORT + 16, INTERRUPT);
        crate::execlist::init_list_header(mem, PORT + 20);
        mem.write_u32(INTERRUPT + 18, SECOND_68K);
        let interrupt = [put(FLAG, 1), until(SECOND_FLAG), put(LEFT, 1), vec![RTS]];
        words_68k(mem, SECOND_68K, &interrupt.concat());
    });
    run_clean(&mut rt);
    assert_eq!(long(&rt, LEFT), 1);
    assert_only_main_left(&mut rt);
}
