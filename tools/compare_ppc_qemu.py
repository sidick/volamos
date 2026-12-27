#!/usr/bin/env python3
"""Compares the PowerPC interpreter (`crates/volamos-ppc`, issue #709) with
QEMU's 750, one instruction at a time.

Local only, not in CI: it needs `qemu-system-ppc`, and LLVM's `llvm-mc` and
`llvm-objcopy`. QEMU is GPL: it is run here as a program and nothing of it is
used in volamos.

First the cases of `crates/volamos-ppc/tests/vectors/`, which `cargo test`
runs too: LLVM must assemble each to the word given, and QEMU must give the
result given. Then `--random` cases, with random registers that are mostly
edge values, whose results must be the same from both. The interpreter's
decoder must also have the assembler's name for each.

How: a small PowerPC program, `PAYLOAD`, runs on a bare QEMU machine with no
firmware. For each case it writes the instruction into a block of branches out
of it, fills 256 bytes for loads and stores, loads all registers, runs it, and
stores all registers, those bytes and which branch it came to. Cases and
results pass through guest memory.

A case is 104 big-endian words and those bytes. The words are the instruction,
r0-r31, CR, XER, LR, CTR, the address an `lwarx` has reserved or 0, FPSCR, one
unused, and f0-f31 in two each. A result is r0-r31, CR, XER, LR, CTR, the index
of the word in the block it went to or the number of an exception
(`EXCEPTIONS`), one unused, FPSCR, another unused, f0-f31 and the bytes. The
time base and the processor version are not compared, nor what the manual leaves
undefined (`undefined`).

QEMU's 750 has no `fsqrt` and `fsqrts`, as the real one, and QEMU never sets
FPSCR[FR]: `crates/volamos-ppc/tests/fpu.rs` checks those.

## Usage

    python3 tools/compare_ppc_qemu.py [--random N] [--seed N] [--only MNEMONIC]
    python3 tools/compare_ppc_qemu.py --fill FILE   # write in a vector file's words

`--llvm DIR` (or `$LLVM_BIN`) is where LLVM's programs are, if not on `PATH`.
"""

from __future__ import annotations

import argparse
import json
import os
import random
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
VECTORS = ROOT / "crates" / "volamos-ppc" / "tests" / "vectors"
WORDS = 104
DATA_SIZE = 256
RECORD = 4 * WORDS + DATA_SIZE
BLOCK = 0x4000  # within reach of a conditional branch to an address
TESTED = BLOCK + 32
DATA = 0x5000  # so within reach of a displacement alone
CASES = 0x100000
# As `stop=` in the vectors has them.
EXCEPTIONS = {"program": 255, "other": 254, "align": 253, "sc": 252}

PAYLOAD = """
        b       start
        .org    0x300
        mtsprg  1, 31
        li      31, 254
        b       save
        .org    0x600
        mtsprg  1, 31
        li      31, 253
        b       save
        .org    0x700
        mtsprg  1, 31
        li      31, 255
        b       save
        .org    0xc00
        mtsprg  1, 31
        li      31, 252
        b       save
        .org    0x4000
        .irp    k, 0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15
        b       stubs + 16*\\k
        .endr
stubs:  .irp    k, 0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15
        mtsprg  1, 31
        li      31, \\k
        b       save
        nop
        .endr
        .org    0x10000
start:  li      0, 0            # vectors at 0, no translation
        ori     0, 0, 0x2000    # but floating point
        mtmsr   0
        isync
        lis     31, CASES@h
        mtsprg  0, 31
        lis     31, RESULTS@h
        ori     31, 31, RESULTS@l
        mtsprg  3, 31
next:   mfsprg  31, 0
        lwz     0, 0(31)
        cmpwi   0, 0            # a case of 0 ends them
        beq     done
        li      1, 0x4000       # BLOCK
        stw     0, 32(1)
        addi    2, 1, 32
        dcbst   0, 2
        sync
        icbi    0, 2
        sync
        isync
        li      0, 64
        mtctr   0
        addi    1, 31, 412
        li      2, 0x4ffc       # DATA - 4
1:      lwzu    0, 4(1)
        stwu    0, 4(2)
        bdnz    1b
        lwz     1, 148(31)      # make the reservation, or see that there is none
        cmpwi   1, 0
        beq     2f
        lwarx   0, 0, 1
        b       3f
2:      lis     1, 0xe
        stwcx.  0, 0, 1
3:      lfd     0, 148(31)      # its low word is FPSCR
        mtfsf   0xff, 0
        .irp    n, 0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31
        lfd     \\n, 160+8*\\n(31)
        .endr
        lwz     0, 132(31)
        mtcrf   0xff, 0
        lwz     0, 136(31)
        mtxer   0
        lwz     0, 140(31)
        mtlr    0
        lwz     0, 144(31)
        mtctr   0
        .irp    n, 0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30
        lwz     \\n, 4+4*\\n(31)
        .endr
        lwz     31, 128(31)
        ba      0x4020
save:   mtsprg  2, 31
        mfsprg  31, 3
        .irp    n, 0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30
        stw     \\n, 4*\\n(31)
        .endr
        mfsprg  0, 1
        stw     0, 124(31)
        li      0, 0x2000       # an exception has turned floating point off
        mtmsr   0
        isync
        .irp    n, 0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31
        stfd    \\n, 160+8*\\n(31)
        .endr
        mffs    0
        stfd    0, 148(31)
        mfcr    0
        stw     0, 128(31)
        mfxer   0
        stw     0, 132(31)
        mflr    0
        stw     0, 136(31)
        mfctr   0
        stw     0, 140(31)
        mfsprg  0, 2
        stw     0, 144(31)
        li      0, 64
        mtctr   0
        li      1, 0x4ffc
        addi    2, 31, 412
1:      lwzu    0, 4(1)
        stwu    0, 4(2)
        bdnz    1b
        addi    31, 31, 672     # RECORD
        mtsprg  3, 31
        mfsprg  31, 0
        addi    31, 31, 672
        mtsprg  0, 31
        b       next
done:   lis     1, 0xf
        li      0, 1
        stw     0, 0(1)
        b       .
"""

EDGES = [0, 1, 2, 3, 0x1F, 0x20, 0x21, 0x3F, 0x40, 0x7F, 0x80, 0xFF, 0x7FFF, 0x8000, 0xFFFF,
         0x10000, 0x7FFFFFFF, 0x80000000, 0x80000001, 0xFFFF8000, 0xFFFFFF80, 0xFFFFFFFE, 0xFFFFFFFF]

# Operand forms: d, a, b registers; i signed and u unsigned immediates; s, m
# five-bit fields; f a CR field; c a CR bit; x a CRM.
RANDOM_FORMS = {
    "d,a,b": "add addc adde subf subfc subfe mullw divw divwu".split(),
    "d,a": "addme addze subfme subfze neg".split(),
    "d,a,b nooe": "mulhw mulhwu and andc or orc xor eqv nand nor slw srw sraw".split(),
    "d,a nooe": "extsb extsh cntlzw".split(),
    "d,a,s": ["srawi"],
    "d,a,s,m,m": ["rlwinm", "rlwimi"],
    "d,a,b,m,m": ["rlwnm"],
    "d,a,i": "addi addis addic addic. subfic mulli".split(),
    "d,a,u": "ori oris xori xoris andi. andis.".split(),
    "f,a,i": ["cmpwi"],
    "f,a,u": ["cmplwi"],
    "f,a,b": ["cmpw", "cmplw"],
    "c,c,c": "crand crandc creqv crnand crnor cror crorc crxor".split(),
    "f,f": ["mcrf"],
    "f": ["mcrxr"],
    "x,d": ["mtcrf"],
    "d": "mfcr mfxer mflr mfctr mtxer mtlr mtctr".split(),
    "f nothing": ["sync", "isync", "eieio"],
    "s,d,b": ["tw"],
    "s,d,i": ["twi"],
    "sc": ["sc"],
    "memory": [n + form for n in ("lwz", "lbz", "lhz", "lha", "stw", "stb", "sth") for form in ("", "u", "x", "ux")]
    + "lwbrx lhbrx stwbrx sthbrx lmw stmw lswi stswi lswx stswx lwarx stwcx.".split()
    + [n + form for n in ("lfs", "lfd", "stfs", "stfd") for form in ("", "u", "x", "ux")] + ["stfiwx"]
    + "dcbz dcbst dcbf dcbt dcbtst icbi".split(),
    "fd,fa,fb": "fadd fsub fdiv fadds fsubs fdivs".split(),
    "fd,fa,fc": ["fmul", "fmuls"],
    "fd,fa,fc,fb": [n + s for n in ("fmadd", "fmsub", "fnmadd", "fnmsub") for s in ("", "s")] + ["fsel"],
    "fd,fb": "frsp fctiw fctiwz fres frsqrte fmr fneg fabs fnabs".split(),
    "f,fa,fb": ["fcmpu", "fcmpo"],
    "x,fb": ["mtfsf"],
    "f,k": ["mtfsfi"],
    "f,f fpscr": ["mcrfs"],
    "c": ["mtfsb0", "mtfsb1"],
    "fd": ["mffs"],
    "branch": "b bl ba bla bc bcl bca bcla bclr bclrl bcctr bcctrl".split(),
}

# The interpreter's name for an instruction the assembler has another for.
NAMES = {"cmpwi": "cmpi", "cmplwi": "cmpli", "cmpw": "cmp", "cmplw": "cmpl",
         "mfxer": "mfspr", "mflr": "mfspr", "mfctr": "mfspr",
         "mtxer": "mtspr", "mtlr": "mtspr", "mtctr": "mtspr",
         "blr": "bclr", "blrl": "bclr", "bctr": "bcctr", "bctrl": "bcctr"}


# Doubles and single-precision numbers near what the instructions treat apart.
FP_EDGES = [0, 1, 2, 0xFFFFFFFFFFFFF, 0x10000000000000, 0x10000000000001, 0x7FE0000000000000,
            0x7FEFFFFFFFFFFFFF, 0x7FF0000000000000, 0x7FF0000000000001, 0x7FF4000020000000,
            0x7FF8000000000000, 0x7FFFFFFFFFFFFFFF, 0x3FE0000000000000, 0x3FF0000000000000,
            0x3FF0000000000001, 0x3FEFFFFFFFFFFFFF, 0x3FF8000000000000, 0x4000000000000000,
            0x4004000000000000, 0x4008000000000000, 0x3CA0000000000000, 0x3CB0000000000000,
            0x3FF0000010000000, 0x3FF0000030000000, 0x41DFFFFFFFC00000, 0x41DFFFFFFFE00000,
            0x41E0000000000000, 0x41E0000000100000, 0x47EFFFFFE0000000, 0x47EFFFFFF0000000,
            0x47F0000000000000, 0x3810000000000000, 0x380FFFFFE0000000, 0x36A0000000000000,
            0x3690000000000000, 0x3680000000000000, 0x36B8000000000000]

FPSCR_INVALID = 0x01F80700
FPSCR_VX = 0x20000000


def double(value: float) -> int:
    return struct.unpack(">Q", struct.pack(">d", value))[0]


def fpscr_of(value: int) -> int:
    """`value` with the summary bits it must have, and neither the reserved bit
    nor NI, which QEMU obeys and a 750 may."""
    value &= ~0x60000804
    if value & FPSCR_INVALID:
        value |= FPSCR_VX
    return value | (0x40000000 if value & value << 22 & 0x3E000000 else 0)


def to_single(bits: int) -> int:
    """A single-precision number, as a register has it, out of a double."""
    exponent, fraction = bits >> 52 & 0x7FF, bits & 0xFFFFFFFFFFFFF
    if exponent == 0x7FF:
        return bits & ~0x1FFFFFFF | (1 << 29 if fraction and not fraction >> 29 else 0)
    if exponent <= 0x7FE - 1023 + 127 and exponent >= 897:
        return bits & ~0x1FFFFFFF
    if 874 <= exponent < 897:
        return bits & ~((1 << 29 + 897 - exponent) - 1)
    if exponent == 0:
        return bits & 1 << 63
    exponent = 897 + exponent % 254
    return bits & 1 << 63 | exponent << 52 | fraction & ~0x1FFFFFFF


def op_name(asm: str) -> str:
    name = asm.split()[0]
    if name in ("andi.", "andis.", "addic.", "stwcx.", "eieio", "fcmpo"):
        return name
    if name.startswith(("bl", "ba", "bc")) or name == "b":
        return NAMES.get(name) or re.sub(r"^(bclr|bcctr|bc|b)(l|a|la)?$", r"\1", name)
    name = name.rstrip(".")
    if name.endswith("o") and name != "o":
        name = name[:-1]
    return NAMES.get(name, name)


class Llvm:
    def __init__(self, directory: str | None):
        self.programs = {}
        for name in ("llvm-mc", "llvm-objcopy"):
            path = shutil.which(name, path=directory) if directory else shutil.which(name)
            if path is None:
                sys.exit(f"{name} not found: give LLVM's directory with --llvm")
            self.programs[name] = path

    def assemble(self, source: str) -> bytes:
        with tempfile.TemporaryDirectory(prefix="ppc-asm-") as tmp:
            asm, obj, out = (Path(tmp) / n for n in ("a.s", "a.o", "a.bin"))
            asm.write_text(source)
            subprocess.run([self.programs["llvm-mc"], "-triple=powerpc", "-mcpu=750",
                            "-filetype=obj", str(asm), "-o", str(obj)], check=True)
            subprocess.run([self.programs["llvm-objcopy"], "-O", "binary",
                            "--only-section=.text", str(obj), str(out)], check=True)
            return out.read_bytes()

    def words(self, lines: list[str]) -> list[int]:
        # LLVM has no mcrxr, lswx and stswx for 32-bit processors.
        def missing(line: str) -> str:
            name, _, operands = line.partition(" ")
            if name == "mcrxr":
                return f".long {0x7C000400 | int(operands) << 23}"
            if name.startswith("fsqrt"):  # nor these for a 750
                d, b = map(int, operands.split(","))
                return f".long {(0xFC00002C if name.startswith('fsqrt.') or name == 'fsqrt' else 0xEC00002C) | name.endswith('.') | d << 21 | b << 11}"
            if name in ("lswx", "stswx"):
                d, a, b = map(int, operands.split(","))
                return f".long {0x7C00042A | (name == 'stswx') << 8 | d << 21 | a << 16 | b << 11}"
            return line

        source = "\n".join(map(missing, lines))
        data = self.assemble(source + "\n")
        assert len(data) == 4 * len(lines), "not one word a line"
        return list(struct.unpack(f">{len(lines)}I", data))


def pack(cases: list[tuple[int, dict]]) -> bytes:
    out = bytearray()
    for word, state in cases:
        out += struct.pack(">40I32Q", word, *(state[f"r{n}"] for n in range(32)),
                           state["cr"], state["xer"], state["lr"], state["ctr"], state["reserved"], state["fpscr"], 0,
                           *(state[f"f{n}"] for n in range(32)))
        out += state["memory"]
    return bytes(out)


def unpack(data: bytes) -> list[dict]:
    results = []
    for at in range(0, len(data), RECORD):
        words = struct.unpack_from(">37I", data, at)
        state = {f"r{n}": words[n] for n in range(32)}
        state.update(zip(("cr", "xer", "lr", "ctr", "to"), words[32:]))
        state["fpscr"], = struct.unpack_from(">I", data, at + 4 * 38)
        state.update((f"f{n}", v) for n, v in enumerate(struct.unpack_from(">32Q", data, at + 160)))
        state["memory"] = data[at + 4 * WORDS:at + RECORD]
        results.append(state)
    return results


def run_qemu(llvm: Llvm, cases: bytes) -> bytes:
    results_at = (CASES + len(cases) + RECORD + 0xFFF) & ~0xFFF
    ram = (results_at + len(cases) >> 20) + 2
    with tempfile.TemporaryDirectory(prefix="ppc-qemu-") as tmp:
        code, data, out = (Path(tmp) / n for n in ("code", "cases", "results"))
        code.write_bytes(llvm.assemble(f".set CASES, {CASES}\n.set RESULTS, {results_at}\n" + PAYLOAD))
        data.write_bytes(cases + bytes(RECORD))
        qemu = subprocess.Popen(
            ["qemu-system-ppc", "-M", "none", "-cpu", "750", "-m", f"{max(ram, 16)}M",
             "-display", "none", "-serial", "none", "-monitor", "none", "-qmp", "stdio",
             "-device", f"loader,file={code},addr=0,cpu-num=0,force-raw=on",
             "-device", f"loader,file={data},addr={CASES},force-raw=on"],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)

        def command(name: str, **arguments):
            qemu.stdin.write(json.dumps({"execute": name, "arguments": arguments}) + "\n")
            qemu.stdin.flush()
            while True:
                line = qemu.stdout.readline()
                if not line:
                    sys.exit("QEMU ended early")
                reply = json.loads(line)
                if "error" in reply:
                    sys.exit(f"QEMU: {reply['error']}")
                if "return" in reply:
                    return reply["return"]

        try:
            qemu.stdout.readline()  # its greeting
            command("qmp_capabilities")
            deadline = time.monotonic() + 30 + len(cases) / RECORD / 1000
            while True:
                flag = command("human-monitor-command", **{"command-line": "xp /1xw 0xf0000"})
                if "0x00000001" in flag:
                    break
                if time.monotonic() > deadline:
                    sys.exit("QEMU did not finish: " + command(
                        "human-monitor-command", **{"command-line": "info registers"}))
                time.sleep(0.05)
            command("pmemsave", val=results_at, size=len(cases), filename=str(out))
        finally:
            qemu.kill()
            qemu.wait()
        return out.read_bytes()


def run_ours(cases: bytes) -> bytes:
    return subprocess.run(ORACLE + ["run"], input=cases, stdout=subprocess.PIPE, check=True).stdout


ORACLE = ["cargo", "run", "-q", "--release", "--manifest-path", str(ROOT / "Cargo.toml"),
          "-p", "volamos-ppc", "--example", "oracle", "--"]


def assign(state: dict, text: str) -> None:
    """Applies a vector's `r3=ff m5004=1234 stop=sc ...`."""
    for name, value in (a.split("=") for a in text.split()):
        if name == "stop":
            state["to"] = EXCEPTIONS[value]
        elif name == "pc":
            state["to"] = (int(value, 16) - BLOCK) // 4
        elif name[0] == "m":
            at, data = int(name[1:], 16) - DATA, bytes.fromhex(value)
            state["memory"] = state["memory"][:at] + data + state["memory"][at + len(data):]
        else:
            state[name] = int(value, 16)


def read_vectors(path: Path):
    for number, line in enumerate(path.read_text().splitlines(), 1):
        if line and not line.startswith("#"):
            asm, word, before, after = (part.strip() for part in line.split(";"))
            state = {f"r{n}": 0x01010101 * n for n in range(32)}
            state.update((f"f{n}", double(2 + n / 128)) for n in range(32))
            state.update(cr=0, xer=0, lr=0, ctr=0, reserved=0, fpscr=0, memory=bytes(range(256)))
            assign(state, before)
            expected = {**state, "to": 9}
            assign(expected, after)
            del expected["reserved"]  # can't be seen
            yield f"{path.name}:{number}: {line}", asm, int(word, 16), state, expected


def random_memory(rng: random.Random, op: str, state: dict) -> str:
    """A load, store or cache instruction, and `state` such that it addresses
    `DATA`. Not the forms the manual calls invalid."""
    def at_address(size: int) -> int:
        address = DATA + rng.randrange(DATA_SIZE - size + 1)
        return address & ~3 if aligned or rng.random() < 0.5 else address

    aligned = op in ("lwarx", "stwcx.") and rng.random() < 0.9
    d, a, b = (rng.randrange(32) for _ in range(3))
    if op in ("lmw", "stmw"):
        d = rng.randrange(1, 32)
        a = rng.randrange(d)
        address = at_address(4 * (32 - d))
    elif op in ("lswi", "stswi", "lswx", "stswx"):
        count = rng.randrange(1, 33) if op.endswith("i") else state["xer"] & 0x7F
        loaded = {(d + n) % 32 for n in range((count + 3) // 4)} | {d}
        free = [n for n in range(32) if n not in loaded] or [None]
        if op.startswith("l") and free == [None]:
            count = 4 if op == "lswi" else 0
            state["xer"] &= ~0x7F
            free = [n for n in range(32) if n != d]
        if op.startswith("l"):
            a, b = rng.choice(free), rng.choice(free)
        address = at_address(count)
        if op.endswith("i"):
            if a:
                state[f"r{a}"] = address
            else:  # address 0 on: there is the start of PAYLOAD
                a = rng.choice([n for n in free if n]) if op == "lswi" else 1
                state[f"r{a}"] = address
            return f"{op} {d},{a},{count % 32}"
    else:
        address = at_address(8 if op.startswith(("lfd", "stfd")) else 4)
        if op.endswith("u") or op.endswith("ux"):
            a = rng.choice([n for n in range(1, 32) if n != d])
    if op == "stwcx.":
        state["reserved"] = rng.choice([address & ~3, address & ~3, 0, DATA + 4 * rng.randrange(64)])
    if op.endswith("x") or op == "stwcx." or op[:3] in ("dcb", "icb"):
        if a == b and a:
            address &= ~1
            state[f"r{a}"] = address // 2 | rng.choice([0, 0x80000000])
        else:
            state[f"r{b}"] = (address - (state[f"r{a}"] if a else 0)) & 0xFFFFFFFF
        return f"{op} {a},{b}" if op[:3] in ("dcb", "icb") else f"{op} {d},{a},{b}"
    displacement = rng.choice([0, 4, -4, 0x7FFF, -0x8000, rng.randrange(-0x8000, 0x8000)]) if a else address
    if a:
        state[f"r{a}"] = (address - displacement) & 0xFFFFFFFF
    return f"{op} {d},{displacement}({a})"


def random_asm(rng: random.Random, only: str | None, state: dict) -> str:
    forms = [(form, op) for form, ops in RANDOM_FORMS.items() for op in ops
             if only is None or op == only]
    if not forms:
        sys.exit(f"no random cases for {only}")
    form, op = rng.choice(forms)
    if form == "memory":
        return random_memory(rng, op, state)
    if form in ("f nothing", "sc"):
        return op
    if form == "branch":
        # Within the block, but not to itself.
        to = rng.choice([n for n in range(16) if n != 8])
        where = f"{BLOCK + 4 * to:#x}" if op in ("ba", "bla", "bca", "bcla") else f".{4 * (to - 8):+d}"
        if op in ("b", "bl", "ba", "bla"):
            return f"{op} {where}"
        # The BO values there are (PEM table 4-20); bcctr can't count.
        bo = rng.choice([4, 12, 20] if "ctr" in op else [0, 2, 4, 8, 10, 12, 16, 18, 20])
        rest = "" if "lr" in op or "ctr" in op else f",{where}"
        return f"{op} {bo},{rng.randrange(32)}{rest}"
    form, _, nooe = form.partition(" ")
    if form in ("d,a,b", "d,a") and not nooe and rng.random() < 0.5:
        op += "o"
    if form.startswith("d,a") and form[-1] not in "iu" and rng.random() < 0.5:
        op += "."
    if form.startswith(("fd", "x,fb", "f,k")) and rng.random() < 0.5:
        op += "."
    if op.rstrip(".")[-1] == "s" and op[0] == "f" and op.rstrip(".") not in ("fabs", "fnabs") or op.startswith("fres"):
        # Their operands must be single-precision numbers.
        for n in range(32):
            state[f"f{n}"] = to_single(state[f"f{n}"])
    fpr = lambda: rng.randrange(32)
    operand = {"fd": fpr, "fa": fpr, "fb": fpr, "fc": fpr, "k": lambda: rng.randrange(16),
               "d": lambda: rng.randrange(32), "a": lambda: rng.randrange(32),
               "b": lambda: rng.randrange(32), "s": lambda: rng.randrange(32),
               "m": lambda: rng.randrange(32), "c": lambda: rng.randrange(32),
               "f": lambda: rng.randrange(8), "x": lambda: rng.randrange(256),
               "i": lambda: rng.choice([0, 1, -1, 0x7FFF, -0x8000, rng.randrange(-0x8000, 0x8000)]),
               "u": lambda: rng.choice([0, 1, 0x7FFF, 0x8000, 0xFFFF, rng.randrange(0x10000)])}
    return f"{op} {','.join(str(operand[c]()) for c in form.split(','))}"


def random_state(rng: random.Random) -> dict:
    def value() -> int:
        return rng.choice(EDGES) if rng.random() < 0.7 else rng.getrandbits(32)

    def in_block() -> int:
        return BLOCK + 4 * rng.choice([n for n in range(16) if n != 8]) + rng.randrange(4)

    state = {f"r{n}": value() for n in range(32)}
    def number() -> int:
        kind = rng.random()
        if kind < 0.4:
            return rng.choice(FP_EDGES) | rng.getrandbits(1) << 63
        if kind < 0.8:  # not far apart, so that a sum has something of both
            return double(rng.choice([-1, 1]) * rng.uniform(1, 2) * 2.0 ** rng.randrange(-60, 60))
        return rng.getrandbits(64)

    state.update((f"f{n}", number()) for n in range(32))
    fpscr = rng.getrandbits(2)
    if rng.random() < 0.5:
        fpscr |= rng.getrandbits(32) & 0xFFFFFF00
    if rng.random() < 0.3:
        fpscr |= rng.getrandbits(5) << 3
    state["fpscr"] = fpscr_of(fpscr)
    state.update(cr=rng.getrandbits(32), xer=rng.getrandbits(3) << 29 | rng.getrandbits(7),
                 lr=in_block(), ctr=in_block(), reserved=0, memory=rng.randbytes(DATA_SIZE))
    return state


def undefined(asm: str, state: dict) -> set[str]:
    """What the manual leaves undefined of a case's result."""
    match = re.match(r"stwcx\. \d+,(\d+),(\d+)", asm)
    if match:
        a, b = match.groups()
        if (state[f"r{a}"] * (a != "0") + state[f"r{b}"]) & 3:
            return {"all"}  # an alignment exception, or anything
    match = re.match(r"(divwu?)o?(\.?) (\d+),(\d+),(\d+)", asm)
    if match:
        op, dot, d, a, b = match.groups()
        dividend, divisor = state[f"r{a}"], state[f"r{b}"]
        if divisor == 0 or op == "divw" and (dividend, divisor) == (0x80000000, 0xFFFFFFFF):
            return {f"r{d}"} | ({"cr0"} if dot else set())
    return set()


FPSCR_FX, FPSCR_FEX, FPSCR_XX, FPSCR_FR, FPSCR_FI = 1 << 31, 1 << 30, 1 << 25, 1 << 18, 1 << 17
FPSCR_FPRF, FPSCR_C, FPSCR_NI = 0x1F000, 0x10000, 4
FPSCR_VE_ZE = 0x90
FPSCR_VXSNAN, FPSCR_VXVC = 1 << 24, 1 << 19
FPSCR_EXCEPTIONS = 0x1FF80700


def allow_for_fp(asm: str, state: dict, qemu: dict, ours: dict) -> None:
    """Makes equal in both results of a floating-point instruction what the
    manual leaves undefined or QEMU does differently from it (PEM 3.3.6 and the
    instruction's page). `crates/volamos-ppc/tests/` tests the latter."""
    match = re.match(r"(f\w+|mffs|mtfs\w+)\.? ?(\d*)", asm)
    if not match:
        return
    op, d = match[1], f"f{match[2]}"

    def ignore(name: str, mask: int) -> None:
        ours[name] = ours[name] & ~mask | qemu[name] & mask

    if d in ours and state["fpscr"] & FPSCR_VE_ZE and ours[d] == state[d] \
            and (qemu[d] >> 52 & 0x7FF == 0x7FF or op.startswith("fctiw")):
        # QEMU gives a result in spite of an enabled exception, unless MSR
        # enables them too, which the manual says does not matter.
        ignore(d, (1 << 64) - 1)
        ignore("fpscr", FPSCR_FPRF)
    # QEMU never sets it.
    ignore("fpscr", FPSCR_FR)
    if not (state["fpscr"] | ~ours["fpscr"]) & FPSCR_EXCEPTIONS ^ FPSCR_EXCEPTIONS:
        # QEMU sets FX with an exception that is set already, too.
        ignore("fpscr", FPSCR_FX)
        if asm.split()[0].endswith("."):
            ignore("cr", 0x08000000)
    if ours["fpscr"] & 1 << 20:
        # QEMU doesn't look for a signaling NaN beside infinity * 0.
        ignore("fpscr", FPSCR_VXSNAN)
    if op == "mtfsb1":
        # QEMU doesn't set FX with an exception, nor NI.
        ignore("fpscr", FPSCR_FX | FPSCR_NI)
    elif op.startswith("fcmp"):
        # These "are unchanged", but not in QEMU.
        ignore("fpscr", FPSCR_FI | FPSCR_C)
        if state["fpscr"] & 0x80 and ours["fpscr"] & FPSCR_VXSNAN:
            # Not set beside VXSNAN if that is enabled, but in QEMU.
            ignore("fpscr", FPSCR_VXVC)
    elif op == "frsp" and state["fpscr"] & 0x60 and not (ours[d] ^ qemu[d]) & ~(7 << 60):
        # With an exponent adjusted for an enabled exception, but still not a
        # single-precision number's, QEMU loses its first bits.
        ignore(d, 7 << 60)
    elif op in ("fctiw", "fctiwz", "mffs"):
        ignore(d, 0xFFFFFFFF << 32)
        if op != "mffs":
            ignore("fpscr", FPSCR_FPRF)
    elif op in ("fres", "frsqrte"):
        # An estimate, which QEMU also calls inexact. Its fres of 0 is 0.5.
        ignore("fpscr", FPSCR_FI | FPSCR_XX | FPSCR_FX | FPSCR_FEX)
        ignore("cr", 0x0C000000)
        source = state[f"f{asm.split(',')[1]}"]
        near = abs(ours[d] - qemu[d]) <= 1 << (47 if op == "frsqrte" else 44)
        if near or op == "fres" and not source & ~(1 << 63):
            ignore(d, (1 << 64) - 1)
            ignore("fpscr", FPSCR_FPRF)
    if op.endswith("s") and op not in ("mffs", "fabs", "fnabs") or op in ("frsp", "fres"):
        # QEMU calls a denormalized single-precision number a normalized one.
        if 0 < qemu[d] & ~(1 << 63) < 897 << 52:
            ignore("fpscr", FPSCR_C)


def differences(asm, state, expected, got, vector=False) -> list[str]:
    """How `got` differs from `expected`: with `vector`, QEMU's result from a
    vector's, or else the interpreter's from QEMU's."""
    skip = undefined(asm, state)
    if "all" in skip or asm.startswith("fsqrt"):
        return []
    expected, got = dict(expected), dict(got)
    allow_for_fp(asm, state, got if vector else expected, expected if vector else got)
    out = []
    for name in expected:
        want, have = expected[name], got[name]
        if name in skip:
            continue
        if name == "memory":
            if want != have:
                at = next(n for n in range(DATA_SIZE) if want[n] != have[n])
                out.append(f"memory at {DATA + at:x}={have[at:at + 8].hex()} not {want[at:at + 8].hex()}")
            continue
        if name == "cr" and "cr0" in skip:  # its SO is defined
            want, have = want & 0x1FFFFFFF, have & 0x1FFFFFFF
        if name == "xer" or name.startswith("r") and "mfxer" in asm:
            want, have = want & 0xE000007F, have & 0xE000007F  # the rest is reserved
        if want != have:
            out.append(f"{name}={have:x} not {want:x}")
    return out


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--random", type=int, default=100_000, metavar="N", help="random cases (default: 100000)")
    parser.add_argument("--seed", type=int, default=1, help="for the random cases (default: 1)")
    parser.add_argument("--only", metavar="MNEMONIC", help="random cases of one instruction")
    parser.add_argument("--llvm", default=os.environ.get("LLVM_BIN"), metavar="DIR", help="where llvm-mc is")
    parser.add_argument("--fill", type=Path, metavar="FILE", help="write the instruction words into a vector file")
    args = parser.parse_args()
    llvm = Llvm(args.llvm)

    if args.fill:
        lines = args.fill.read_text().splitlines()
        cases = [n for n, line in enumerate(lines) if line and not line.startswith("#")]
        for n, word in zip(cases, llvm.words([lines[n].split(";")[0].strip() for n in cases])):
            asm, *_, before, after = (part.strip() for part in lines[n].split(";"))
            lines[n] = f"{asm} ; {word:08x} ; {before} ; {after}".rstrip()
        args.fill.write_text("\n".join(lines) + "\n")
        return 0

    if shutil.which("qemu-system-ppc") is None:
        sys.exit("qemu-system-ppc not found")

    failures = []
    vectors = [v for path in sorted(VECTORS.glob("*.txt")) for v in read_vectors(path)]
    for (label, asm, word, _, _), assembled in zip(vectors, llvm.words([v[1] for v in vectors])):
        if word != assembled:
            failures.append(f"{label}\n    LLVM: {assembled:08x}")
    rng = random.Random(args.seed)
    states = [random_state(rng) for _ in range(args.random)]
    asms = [random_asm(rng, args.only, state) for state in states]
    randoms = list(zip(llvm.words(asms), states)) if asms else []

    cases = [(word, state) for _, _, word, state, _ in vectors] + randoms
    packed = pack(cases)
    qemu, ours = unpack(run_qemu(llvm, packed)), unpack(run_ours(packed))
    for (label, asm, _, state, expected), got in zip(vectors, qemu):
        if wrong := differences(asm, state, expected, got, vector=True):
            failures.append(f"{label}\n    QEMU: {', '.join(wrong)}")
    for asm, (word, state), theirs, got in zip(asms, randoms, qemu[len(vectors):], ours[len(vectors):]):
        if wrong := differences(asm, state, theirs, got):
            before = " ".join(f"{k}={v.hex() if k == 'memory' else format(v, 'x')}" for k, v in state.items())
            failures.append(f"{asm} ({word:08x}): {', '.join(wrong)}\n    from {before}")

    names = subprocess.run(ORACLE + ["names"], stdout=subprocess.PIPE, check=True,
                           input=b"".join(struct.pack(">I", word) for word, _ in cases)).stdout.decode().split()
    for asm, name in zip([v[1] for v in vectors] + asms, names):
        if op_name(asm) != name:
            failures.append(f"{asm}: decoded as {name}")

    for failure in failures[:20]:
        print(failure)
    print(f"{len(vectors)} vectors, {len(randoms)} random cases: {len(failures)} wrong")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
