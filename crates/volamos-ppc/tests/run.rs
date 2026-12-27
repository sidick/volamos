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

#[test]
fn stops_at_what_it_cannot_execute_and_changes_nothing() {
    let cases = [
        (0, Stop::Illegal(Insn(0))),
        // lwz r3,0(r4)
        (0x8064_0000, Stop::Unsupported(Op::Lwz, Insn(0x8064_0000))),
        // mfspr r3,287 (PVR) and mtspr 272 (SPRG0),r3
        (0x7C7F_42A6, Stop::Unsupported(Op::Mfspr, Insn(0x7C7F_42A6))),
        (0x7C70_43A6, Stop::Unsupported(Op::Mtspr, Insn(0x7C70_43A6))),
        // bcctrl counting CTR down, an invalid form
        (0x4E00_0421, Stop::Illegal(Insn(0x4E00_0421))),
    ];
    for (word, stop) in cases {
        let mut ppc = at(0x1000);
        ppc.state = PpcState {
            gpr: std::array::from_fn(|n| n as u32),
            cr: 1,
            xer: 2,
            lr: 3,
            ctr: 4,
            pc: 0x1000,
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
