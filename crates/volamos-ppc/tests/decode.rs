//! What the vectors, which execute every instruction in them, don't cover of
//! the decoder.

use volamos_ppc::{Insn, decode};

/// One or two of each instruction the interpreter does not execute yet, as
/// LLVM assembles them for a 750, and at the end by the manual (PEM A.2) what
/// it has no or another word for. The floating-point ones are the ones to get
/// wrong: some have an operand where others have opcode bits.
const WORDS: &[(u32, &str)] = &[
    (0x8064_0008, "lwz"),
    (0x8464_0008, "lwzu"),
    (0x8864_0008, "lbz"),
    (0x8C64_0008, "lbzu"),
    (0x9064_0008, "stw"),
    (0x9464_0008, "stwu"),
    (0x9864_0008, "stb"),
    (0x9C64_0008, "stbu"),
    (0xA064_0008, "lhz"),
    (0xA464_0008, "lhzu"),
    (0xA864_0008, "lha"),
    (0xAC64_0008, "lhau"),
    (0xB064_0008, "sth"),
    (0xB464_0008, "sthu"),
    (0xB864_0008, "lmw"),
    (0xBC64_0008, "stmw"),
    (0x7C64_2828, "lwarx"),
    (0x7C64_282E, "lwzx"),
    (0x7C64_286E, "lwzux"),
    (0x7C64_28AE, "lbzx"),
    (0x7C64_28EE, "lbzux"),
    (0x7C64_292D, "stwcx."),
    (0x7C64_292E, "stwx"),
    (0x7C64_296E, "stwux"),
    (0x7C64_29AE, "stbx"),
    (0x7C64_29EE, "stbux"),
    (0x7C64_2A2E, "lhzx"),
    (0x7C64_2A6E, "lhzux"),
    (0x7C64_2AAE, "lhax"),
    (0x7C64_2AEE, "lhaux"),
    (0x7C64_2B2E, "sthx"),
    (0x7C64_2B6E, "sthux"),
    (0x7C64_2C2C, "lwbrx"),
    (0x7C64_2D2C, "stwbrx"),
    (0x7C64_2E2C, "lhbrx"),
    (0x7C64_2F2C, "sthbrx"),
    (0xC024_0008, "lfs"),
    (0xC424_0008, "lfsu"),
    (0xC824_0008, "lfd"),
    (0xCC24_0008, "lfdu"),
    (0xD024_0008, "stfs"),
    (0xD424_0008, "stfsu"),
    (0xD824_0008, "stfd"),
    (0xDC24_0008, "stfdu"),
    (0x7C24_2C2E, "lfsx"),
    (0x7C24_2C6E, "lfsux"),
    (0x7C24_2CAE, "lfdx"),
    (0x7C24_2CEE, "lfdux"),
    (0x7C24_2D2E, "stfsx"),
    (0x7C24_2D6E, "stfsux"),
    (0x7C24_2DAE, "stfdx"),
    (0x7C24_2DEE, "stfdux"),
    (0x7C24_2FAE, "stfiwx"),
    (0x7C64_44AA, "lswi"),
    (0x7C64_45AA, "stswi"),
    (0xFC22_182A, "fadd"),
    (0xFC22_182B, "fadd"),
    (0xEC22_182A, "fadds"),
    (0xEC22_182B, "fadds"),
    (0xFC22_1828, "fsub"),
    (0xFC22_1829, "fsub"),
    (0xEC22_1828, "fsubs"),
    (0xEC22_1829, "fsubs"),
    (0xFC22_00F2, "fmul"),
    (0xFC22_00F3, "fmul"),
    (0xEC22_00F2, "fmuls"),
    (0xEC22_00F3, "fmuls"),
    (0xFC22_1824, "fdiv"),
    (0xFC22_1825, "fdiv"),
    (0xEC22_1824, "fdivs"),
    (0xEC22_1825, "fdivs"),
    (0xFC22_27FA, "fmadd"),
    (0xEC22_27FA, "fmadds"),
    (0xFC22_27F8, "fmsub"),
    (0xEC22_27F8, "fmsubs"),
    (0xFC22_27FE, "fnmadd"),
    (0xEC22_27FE, "fnmadds"),
    (0xFC22_27FC, "fnmsub"),
    (0xEC22_27FC, "fnmsubs"),
    (0xFC22_27EE, "fsel"),
    (0xFC20_102C, "fsqrt"),
    (0xEC20_102C, "fsqrts"),
    (0xEC20_1030, "fres"),
    (0xFC20_1034, "frsqrte"),
    (0xFC20_1018, "frsp"),
    (0xFC20_101C, "fctiw"),
    (0xFC20_101E, "fctiwz"),
    (0xFC20_1050, "fneg"),
    (0xFC20_1090, "fmr"),
    (0xFC20_1110, "fnabs"),
    (0xFC20_1210, "fabs"),
    (0xFC82_1800, "fcmpu"),
    (0xFC82_1840, "fcmpo"),
    (0xFCA0_008C, "mtfsb0"),
    (0xFCA0_004C, "mtfsb1"),
    (0xFC88_0080, "mcrfs"),
    (0xFC80_210C, "mtfsfi"),
    (0xFC20_048E, "mffs"),
    (0xFDFE_0D8E, "mtfsf"),
    (0x7C03_206C, "dcbst"),
    (0x7C03_20AC, "dcbf"),
    (0x7C03_222C, "dcbt"),
    (0x7C03_21EC, "dcbtst"),
    (0x7C03_23AC, "dcbi"),
    (0x7C03_27EC, "dcbz"),
    (0x7C03_25EC, "dcba"),
    (0x7C03_27AC, "icbi"),
    (0x7C00_04AC, "sync"),
    (0x7C20_04AC, "sync"),
    (0x4C00_012C, "isync"),
    (0x7C00_06AC, "eieio"),
    (0x4400_0002, "sc"),
    (0x4C00_0064, "rfi"),
    (0x7C60_00A6, "mfmsr"),
    (0x7C60_0124, "mtmsr"),
    (0x7FE0_0008, "tw"),
    (0x0C83_0005, "twi"),
    (0x7C6C_42E6, "mftb"),
    (0x7C64_2C2A, "lswx"),
    (0x7C64_2D2A, "stswx"),
    (0x7C64_2A6C, "eciwx"),
    (0x7C64_2B6C, "ecowx"),
];

#[test]
fn names_the_instructions_it_does_not_execute() {
    for &(word, name) in WORDS {
        assert_eq!(
            decode(Insn(word)).map(|op| op.name()),
            Some(name),
            "{word:x}"
        );
    }
}

#[test]
fn what_is_no_instruction_is_none() {
    for word in [
        0,
        0xFC00_0002, // opcode 63, extended opcode 1
        0x4E75_4E75, // 68k: rts, rts
        0x7C00_012C, // stwcx. without its last bit
        0x7800_0000, // rldicl, of 64-bit processors
        0xE800_0000, // ld, likewise
    ] {
        assert_eq!(decode(Insn(word)), None, "{word:x}");
    }
}
