//! Runs `tests/vectors/*.txt`: one instruction a line, what goes in and what
//! must have changed. `tools/compare_ppc_qemu.py` runs the same files on QEMU.

use std::fmt::Write;
use std::path::Path;

use volamos_ppc::{Bus, Ppc, PpcState, Stop};

/// Where the instruction is: `BLOCK` in `tools/compare_ppc_qemu.py`, 8 words in.
const PC: u32 = 0x4020;

struct OneInsn(u32);

impl Bus for OneInsn {
    fn fetch(&mut self, addr: u32) -> Option<u32> {
        (addr == PC).then_some(self.0)
    }
}

/// Applies `r3=ff cr=1 ...`, in hex.
fn assign(state: &mut PpcState, assignments: &str) {
    for assignment in assignments.split_whitespace() {
        let (name, value) = assignment.split_once('=').expect(assignment);
        let value = u32::from_str_radix(value, 16).expect(assignment);
        let register = match name {
            "cr" => &mut state.cr,
            "xer" => &mut state.xer,
            "lr" => &mut state.lr,
            "ctr" => &mut state.ctr,
            "pc" => &mut state.pc,
            _ => &mut state.gpr[name[1..].parse::<usize>().expect(assignment)],
        };
        *register = value;
    }
}

/// Runs a file, and returns how many cases it had and what was wrong.
fn run_file(text: &str) -> (usize, String) {
    let mut wrong = String::new();
    let mut count = 0;
    for line in text.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        count += 1;
        let [insn, word, before, after] = line.split(';').collect::<Vec<_>>()[..] else {
            panic!("not four parts: {line}");
        };
        let word = u32::from_str_radix(word.trim(), 16).expect(line);

        let mut ppc = Ppc::default();
        // Something of its own in each register, to show a wrong one.
        for (n, gpr) in ppc.state.gpr.iter_mut().enumerate() {
            *gpr = 0x0101_0101 * n as u32;
        }
        assign(&mut ppc.state, before);
        let mut expected = ppc.state.clone();
        expected.pc = PC + 4;
        assign(&mut expected, after);

        ppc.state.pc = PC;
        let stop = ppc.run(&mut OneInsn(word), 1);
        if stop != (Stop::Limit, 1) || ppc.state != expected {
            let _ = writeln!(
                wrong,
                "{insn}({before}): {stop:x?}\n  {:x?}\nnot\n  {expected:x?}",
                ppc.state
            );
        }
    }
    (count, wrong)
}

#[test]
fn every_vector_gives_what_the_manual_says() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/vectors");
    let mut total = 0;
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let (count, wrong) = run_file(&std::fs::read_to_string(&path).unwrap());
        assert!(wrong.is_empty(), "{}:\n{wrong}", path.display());
        total += count;
    }
    assert!(total > 100, "only {total} vectors found");
}
