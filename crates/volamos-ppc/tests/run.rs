//! [`Ppc::run`]: how it stops, and that nothing has happened at the
//! instruction it stops at.

use volamos_ppc::{Bus, Insn, Op, Ppc, PpcState, Stop};

/// A program at 0x1000.
struct Program(Vec<u32>);

impl Bus for Program {
    fn fetch(&mut self, addr: u32) -> Option<u32> {
        let index = addr.checked_sub(0x1000)? / 4;
        self.0.get(index as usize).copied()
    }

    // The program is its only memory, in words.
    fn read8(&mut self, _: u32) -> Option<u8> {
        None
    }
    fn read16(&mut self, _: u32) -> Option<u16> {
        None
    }
    fn read32(&mut self, addr: u32) -> Option<u32> {
        self.fetch(addr)
    }
    fn write8(&mut self, _: u32, _: u8) -> Option<()> {
        None
    }
    fn write16(&mut self, _: u32, _: u16) -> Option<()> {
        None
    }
    fn write32(&mut self, addr: u32, value: u32) -> Option<()> {
        let index = addr.checked_sub(0x1000)? / 4;
        *self.0.get_mut(index as usize)? = value;
        Some(())
    }

    fn time_base(&mut self) -> u64 {
        0x1122_3344_5566_7788
    }
}

fn at(pc: u32) -> Ppc {
    let mut ppc = Ppc::default();
    ppc.state.pc = pc;
    ppc
}

const NOP: u32 = 0x6000_0000;
const BLR: u32 = 0x4E80_0020;
const BLRL: u32 = 0x4E80_0021;

/// 10! by a loop, as a compiler would write it.
#[test]
fn runs_a_loop_to_its_return() {
    let mut program = Program(vec![
        0x3860_0001, // li r3,1
        0x3880_000A, // li r4,10
        0x7C89_03A6, // mtctr r4
        0x7C63_21D6, // loop: mullw r3,r3,r4
        0x3884_FFFF, // addi r4,r4,-1
        0x4200_FFF8, // bdnz loop
        BLR,
    ]);
    let mut ppc = at(0x1000);
    ppc.state.lr = 0x8000;
    ppc.set_stubs(0x8000..0x8010);
    assert_eq!(ppc.run(&mut program, u64::MAX), (Stop::Stub, 3 + 30 + 1));
    assert_eq!(ppc.state.gpr[3], 3_628_800);
    assert_eq!(ppc.state.pc, 0x8000);
}

#[test]
fn a_call_to_a_stub_can_be_returned_from() {
    let mut program = Program(vec![BLRL, NOP]);
    let mut ppc = at(0x1000);
    ppc.state.lr = 0x8004;
    ppc.set_stubs(0x8000..0x8010);
    assert_eq!(ppc.run(&mut program, 100), (Stop::Stub, 1));
    assert_eq!((ppc.state.pc, ppc.state.lr), (0x8004, 0x1004));
    ppc.state.pc = ppc.state.lr;
    assert_eq!(ppc.run(&mut program, 1), (Stop::Limit, 1));
    assert_eq!(ppc.state.pc, 0x1008);
}

#[test]
fn a_limit_can_be_gone_on_from() {
    let mut program = Program(vec![NOP; 5]);
    let mut ppc = at(0x1000);
    assert_eq!(ppc.run(&mut program, 0), (Stop::Limit, 0));
    assert_eq!(ppc.state.pc, 0x1000);
    assert_eq!(ppc.run(&mut program, 3), (Stop::Limit, 3));
    assert_eq!(ppc.state.pc, 0x100C);
    assert_eq!(ppc.run(&mut program, 100), (Stop::NoMemory, 2));
    assert_eq!(ppc.state.pc, 0x1014);
}

/// The last call of a limit is reported as one, not as the limit.
#[test]
fn a_stub_comes_before_the_limit() {
    let mut ppc = at(0x1000);
    ppc.state.lr = 0x8000;
    ppc.set_stubs(0x8000..0x8010);
    assert_eq!(ppc.run(&mut Program(vec![BLR]), 1), (Stop::Stub, 1));
}

fn bad(addr: u32, write: bool) -> Stop {
    Stop::BadAccess { addr, write }
}

#[test]
fn stops_at_what_it_cannot_execute_and_changes_nothing() {
    let cases = [
        (0, Stop::Illegal(Insn(0))),
        // mfmsr r1
        (0x7C20_00A6, Stop::Privileged(Op::Mfmsr, Insn(0x7C20_00A6))),
        // mfspr r3,272 (SPRG0) and mtspr 272,r3
        (0x7C70_42A6, Stop::Privileged(Op::Mfspr, Insn(0x7C70_42A6))),
        (0x7C70_43A6, Stop::Privileged(Op::Mtspr, Insn(0x7C70_43A6))),
        // mfspr r3,1009 (HID1); mfspr r3,22 (DEC); mfspr r3,0 (the 601's MQ)
        (0x7C71_FAA6, Stop::Privileged(Op::Mfspr, Insn(0x7C71_FAA6))),
        (0x7C76_02A6, Stop::Privileged(Op::Mfspr, Insn(0x7C76_02A6))),
        (0x7C60_02A6, Stop::Unsupported(Op::Mfspr, Insn(0x7C60_02A6))),
        // bcctrl counting CTR down, an invalid form
        (0x4E00_0421, Stop::Illegal(Insn(0x4E00_0421))),
        // lwzu r3,4(r3) and stwu r3,4(0), invalid forms
        (0x8463_0004, Stop::Illegal(Insn(0x8463_0004))),
        (0x9460_0004, Stop::Illegal(Insn(0x9460_0004))),
        (0x4400_0002, Stop::SystemCall),
        // twi 31,r0,0
        (0x0FE0_0000, Stop::Trap(Insn(0x0FE0_0000))),
        // lfdu f3,4(0), an invalid form
        (0xCC60_0004, Stop::Illegal(Insn(0xCC60_0004))),
        // lfd f3,0x1000(0), whose second word is after the program's end
        (0xC860_1000, bad(0x1004, false)),
        // lwz r3,0x2000(0), stb r3,0x2000(0)
        (0x8060_2000, bad(0x2000, false)),
        (0x9860_2000, bad(0x2000, true)),
        // lmw r3,0x1000(0), whose second word is after the program's end
        (0xB860_1000, bad(0x1004, false)),
        // stwcx. r3,0,r5 with r5=5
        (0x7C60_292D, Stop::Alignment { addr: 5 }),
    ];
    for (word, stop) in cases {
        let mut ppc = at(0x1000);
        ppc.state = PpcState {
            gpr: std::array::from_fn(|n| n as u32),
            fpr: std::array::from_fn(|n| n as u64),
            fpscr: 5,
            cr: 1,
            xer: 2,
            lr: 3,
            ctr: 4,
            pc: 0x1000,
            reservation: Some(0x1000),
            pvr: 6,
            supervisor: false,
        };
        let before = ppc.state.clone();
        assert_eq!(ppc.run(&mut Program(vec![word]), 9), (stop, 0));
        assert_eq!(ppc.state, before, "{stop:?}");
    }
}

#[test]
fn reserved_bits_do_not_make_an_instruction_illegal() {
    // cmpw r3,r4 with its last bit set, and mtxer of all ones.
    let mut ppc = at(0x1000);
    ppc.state.gpr[5] = u32::MAX;
    let mut program = Program(vec![0x7C03_2001, 0x7CA1_03A6]);
    assert_eq!(ppc.run(&mut program, 2), (Stop::Limit, 2));
    assert_eq!(ppc.state.xer, 0xE000_007F);
}

#[test]
fn reads_the_time_base_and_the_version() {
    let mut program = Program(vec![
        0x7C6D_42E6, // mftbu r3
        0x7C8C_42E6, // mftb r4
        0x7CAD_42A6, // mfspr r5,269
        0x7CCC_42A6, // mfspr r6,268
        0x7CFF_42A6, // mfpvr r7
    ]);
    let mut ppc = at(0x1000);
    ppc.state.pvr = 0x0008_0301;
    assert_eq!(ppc.run(&mut program, 5), (Stop::Limit, 5));
    let (high, low) = (0x1122_3344, 0x5566_7788);
    assert_eq!(ppc.state.gpr[3..8], [high, low, high, low, 0x0008_0301]);
}

/// The loop every atomic operation is, and what an operating system must be
/// able to do between its two halves.
#[test]
fn a_reservation_lasts_until_a_store_or_the_caller_takes_it() {
    let program = [
        0x7C60_2828, // lwarx r3,0,r5
        0x3863_0001, // addi r3,r3,1
        0x7C60_292D, // stwcx. r3,0,r5
        0x7C60_292D, // stwcx. r3,0,r5
        41,
    ];
    let mut memory = Program(program.to_vec());
    let mut ppc = at(0x1000);
    ppc.state.gpr[5] = 0x1010;
    assert_eq!(ppc.run(&mut memory, 3), (Stop::Limit, 3));
    assert_eq!((memory.0[4], ppc.state.cr), (42, 0x2000_0000));
    // The second has none left.
    assert_eq!(ppc.run(&mut memory, 1), (Stop::Limit, 1));
    assert_eq!((memory.0[4], ppc.state.cr), (42, 0));

    let mut memory = Program(program.to_vec());
    let mut ppc = at(0x1000);
    ppc.state.gpr[5] = 0x1010;
    ppc.run(&mut memory, 2);
    ppc.state.reservation = None;
    ppc.run(&mut memory, 1);
    assert_eq!((memory.0[4], ppc.state.cr), (41, 0));
}

#[test]
fn supervisor_mode_has_a_few_more_instructions() {
    // mfmsr r3; mfspr r4,1009 (HID1); mfspr r5,1008 (HID0)
    let program = vec![0x7C60_00A6, 0x7C91_FAA6, 0x7CB0_FAA6];
    let mut ppc = at(0x1000);
    ppc.state.supervisor = true;
    ppc.state.gpr = [7; 32];
    assert_eq!(ppc.run(&mut Program(program), 3), (Stop::Limit, 3));
    assert_eq!(ppc.state.gpr[3] & 0x4000, 0, "the problem state bit");
    assert_ne!(ppc.state.gpr[3] & 0x2000, 0, "floating point is available");
    assert_eq!(ppc.state.gpr[4..6], [0, 0]);

    // mtmsr r3; mtspr 1008,r3; mfspr r3,272
    for (word, op) in [
        (0x7C60_0124, Op::Mtmsr),
        (0x7C70_FBA6, Op::Mtspr),
        (0x7C70_42A6, Op::Mfspr),
    ] {
        let mut ppc = at(0x1000);
        ppc.state.supervisor = true;
        let stop = Stop::Unsupported(op, Insn(word));
        assert_eq!(ppc.run(&mut Program(vec![word]), 1), (stop, 0));
    }
}
