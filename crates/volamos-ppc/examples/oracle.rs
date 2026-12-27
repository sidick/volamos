//! The interpreter's side of `tools/compare_ppc_qemu.py`, over standard input
//! and output.
//!
//! `oracle run`: cases in, results out, in the form that script describes.
//! `oracle names`: big-endian instruction words in, a mnemonic a line out, `?`
//! for what is no instruction.

use std::io::{Read, Write};

use volamos_ppc::{Bus, Insn, Ppc, Stop, decode};

/// As in the script: a case, and a result, is 104 words and 256 bytes of data;
/// the instruction is the ninth of a block of 16, all others being places it
/// can branch to.
const REGISTERS: usize = 104;
const DATA_SIZE: usize = 256;
const RECORD: usize = 4 * REGISTERS + DATA_SIZE;
const BLOCK: u32 = 0x4000;
const TESTED: u32 = BLOCK + 32;
const DATA: u32 = 0x5000;

struct Memory<'a> {
    insn: u32,
    data: &'a mut [u8],
}

impl Memory<'_> {
    fn read<const N: usize>(&self, addr: u32) -> Option<[u8; N]> {
        let at = addr.checked_sub(DATA)? as usize;
        self.data.get(at..at + N)?.try_into().ok()
    }

    fn write<const N: usize>(&mut self, addr: u32, bytes: [u8; N]) -> Option<()> {
        let at = addr.checked_sub(DATA)? as usize;
        self.data.get_mut(at..at + N)?.copy_from_slice(&bytes);
        Some(())
    }
}

impl Bus for Memory<'_> {
    fn fetch(&mut self, addr: u32) -> Option<u32> {
        (addr == TESTED).then_some(self.insn)
    }

    fn read8(&mut self, addr: u32) -> Option<u8> {
        self.read(addr).map(u8::from_be_bytes)
    }
    fn read16(&mut self, addr: u32) -> Option<u16> {
        self.read(addr).map(u16::from_be_bytes)
    }
    fn read32(&mut self, addr: u32) -> Option<u32> {
        self.read(addr).map(u32::from_be_bytes)
    }
    fn write8(&mut self, addr: u32, value: u8) -> Option<()> {
        self.write(addr, value.to_be_bytes())
    }
    fn write16(&mut self, addr: u32, value: u16) -> Option<()> {
        self.write(addr, value.to_be_bytes())
    }
    fn write32(&mut self, addr: u32, value: u32) -> Option<()> {
        self.write(addr, value.to_be_bytes())
    }
    fn time_base(&mut self) -> u64 {
        0
    }
}

fn words(bytes: &[u8]) -> Vec<u32> {
    let (words, _) = bytes.as_chunks();
    words.iter().copied().map(u32::from_be_bytes).collect()
}

/// Turns a case into its result.
fn run_case(case: &mut [u8]) {
    let (registers, data) = case.split_at_mut(4 * REGISTERS);
    let case = words(registers);
    let mut ppc = Ppc::default();
    let state = &mut ppc.state;
    state.gpr.copy_from_slice(&case[1..33]);
    [state.cr, state.xer, state.lr, state.ctr] = case[33..37].try_into().expect("four words");
    state.reservation = (case[37] != 0).then_some(case[37]);
    state.fpscr = case[38];
    for (fpr, words) in state.fpr.iter_mut().zip(case[40..].as_chunks().0) {
        let [high, low] = *words;
        *fpr = u64::from(high) << 32 | u64::from(low);
    }
    state.pc = TESTED;
    let mut memory = Memory {
        insn: case[0],
        data,
    };
    let (stop, _) = ppc.run(&mut memory, 1);

    let state = &ppc.state;
    let to = match stop {
        Stop::Limit => state.pc.wrapping_sub(BLOCK) / 4,
        Stop::Alignment { .. } => 253,
        Stop::SystemCall => 252,
        Stop::Trap(_) | Stop::Illegal(_) => 255,
        _ => 254,
    };
    let mut result = state.gpr.to_vec();
    result.extend([state.cr, state.xer, state.lr, state.ctr, to]);
    result.extend([0, state.fpscr, 0]);
    let halves = |&fpr: &u64| [(fpr >> 32) as u32, fpr as u32];
    result.extend(state.fpr.iter().flat_map(halves));
    for (bytes, word) in registers.as_chunks_mut().0.iter_mut().zip(result) {
        *bytes = word.to_be_bytes();
    }
}

fn main() {
    let mut input = Vec::new();
    std::io::stdin().read_to_end(&mut input).expect("read");
    let mut output = Vec::new();
    match std::env::args().nth(1).as_deref() {
        Some("run") => {
            input.chunks_mut(RECORD).for_each(run_case);
            output = input;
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
