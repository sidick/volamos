//! The interpreter's side of `tools/compare_ppc_qemu.py`, over standard input
//! and output.
//!
//! `oracle run`: cases in, results out, in the form that script describes.
//! `oracle names`: big-endian instruction words in, a mnemonic a line out, `?`
//! for what is no instruction.

use std::io::{Read, Write};

use volamos_ppc::{Bus, Insn, Ppc, Stop, decode};

/// As in the script: a case, and a result, is 40 words; the instruction is
/// the ninth of a block of 16, all others being places it can branch to.
const RECORD: usize = 160;
const BLOCK: u32 = 0x4000;
const TESTED: u32 = BLOCK + 32;

struct OneInsn(u32);

impl Bus for OneInsn {
    fn fetch(&mut self, addr: u32) -> Option<u32> {
        (addr == TESTED).then_some(self.0)
    }
}

fn words(bytes: &[u8]) -> Vec<u32> {
    let (words, _) = bytes.as_chunks();
    words.iter().copied().map(u32::from_be_bytes).collect()
}

fn run_case(case: &[u32]) -> [u32; RECORD / 4] {
    let mut ppc = Ppc::default();
    let state = &mut ppc.state;
    state.gpr.copy_from_slice(&case[1..33]);
    [state.cr, state.xer, state.lr, state.ctr] = case[33..37].try_into().expect("four words");
    state.pc = TESTED;
    let (stop, _) = ppc.run(&mut OneInsn(case[0]), 1);

    let state = &ppc.state;
    let mut result = [0; RECORD / 4];
    result[..32].copy_from_slice(&state.gpr);
    result[32..36].copy_from_slice(&[state.cr, state.xer, state.lr, state.ctr]);
    result[36] = match stop {
        Stop::Limit => state.pc.wrapping_sub(BLOCK) / 4,
        _ => 255,
    };
    result
}

fn main() {
    let mut input = Vec::new();
    std::io::stdin().read_to_end(&mut input).expect("read");
    let mut output = Vec::new();
    match std::env::args().nth(1).as_deref() {
        Some("run") => {
            for case in input.as_chunks::<RECORD>().0 {
                for word in run_case(&words(case)) {
                    output.extend(word.to_be_bytes());
                }
            }
        }
        Some("names") => {
            for word in words(&input) {
                let name = decode(Insn(word)).map_or("?", |op| op.name());
                output.extend(format!("{name}\n").as_bytes());
            }
        }
        _ => {
            eprintln!("usage: oracle run|names");
            std::process::exit(2);
        }
    }
    std::io::stdout().write_all(&output).expect("write");
}
