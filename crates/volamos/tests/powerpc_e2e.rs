//! End-to-end test of `--ppc` (issue #709) against the real `volamos`
//! binary, with a tiny hunk executable assembled by hand in the test.

use std::fs;
use std::process::{Command, Output};

/// ```text
/// movea.l 4.w,a6
/// lea     name(pc),a1
/// moveq   #15,d0          ; as vbcc's WarpOS startup asks for
/// jsr     -552(a6)        ; OpenLibrary
/// tst.l   d0
/// beq.s   none
/// movea.l d0,a6
/// lea     args(pc),a0
/// jsr     -30(a6)         ; RunPPC
/// none:   moveq #5,d0
/// rts
/// args:   dc.l $12345678  ; PP_Code
/// name:   dc.b "powerpc.library",0
/// ```
fn program_bytes() -> Vec<u8> {
    let words: [u16; 18] = [
        0x2C78, 0x0004, 0x43FA, 0x0022, 0x700F, 0x4EAE, 0xFDD8, 0x4A80, 0x670A, 0x2C40, 0x41FA,
        0x000E, 0x4EAE, 0xFFE2, 0x7005, 0x4E75, 0x4E71, 0x4E71,
    ];
    let mut code: Vec<u8> = words.iter().flat_map(|word| word.to_be_bytes()).collect();
    // args(pc) and name(pc) above are relative to their extension words
    assert_eq!(code.len(), 36);
    code.extend(0x1234_5678u32.to_be_bytes());
    code.extend(b"powerpc.library\0");
    let longs = (code.len() / 4) as u32;
    let mut out: Vec<u8> = [0x3F3, 0, 1, 0, 0, longs, 0x3E9, longs]
        .iter()
        .flat_map(|long: &u32| long.to_be_bytes())
        .collect();
    out.extend(code);
    out.extend(0x3F2u32.to_be_bytes()); // HUNK_END
    out
}

fn run(test: &str, flags: &[&str]) -> Output {
    let path = std::env::temp_dir().join(format!("volamos-ppc-{test}-{}", std::process::id()));
    fs::write(&path, program_bytes()).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .arg("--no-config")
        .args(flags)
        .arg(&path)
        .output()
        .expect("failed to run the volamos binary");
    let _ = fs::remove_file(&path);
    out
}

#[test]
fn the_library_does_not_open_without_ppc() {
    let out = run("off", &["--cpu", "68040"]);
    assert_eq!(out.status.code(), Some(5), "{out:?}");
    assert!(out.stderr.is_empty(), "{out:?}");
}

#[test]
fn run_ppc_stops_the_program_and_says_why() {
    for flags in [
        &["--cpu", "68040", "--ppc"][..],
        &["--cpu", "68040", "--ppc=warpos"],
        &["--cpu", "68040", "--ppc", "--sanitize"],
    ] {
        let out = run("on", flags);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_ne!(out.status.code(), Some(5), "{flags:?}: {stderr}");
        assert!(
            stderr.contains("RunPPC") && stderr.contains("can't run PowerPC code yet"),
            "{flags:?}: {stderr}"
        );
        assert!(stderr.contains("0x12345678"), "{flags:?}: {stderr}");
    }
}

#[test]
fn a_cpu_older_than_a_68020_is_refused() {
    let out = run("cpu", &["--ppc"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(stderr.contains("--cpu 68040"), "{stderr}");
}

/// The vectors are in the guest heap, not in the region the profiler knows:
/// a call to one is still volamos's work, not a guest function.
#[test]
fn a_profile_counts_the_calls_as_native() {
    // The program above with `GetCPU` twice in place of `RunPPC` and its
    // argument: jsr -42(a6); jsr -42(a6); nop.
    let mut program = program_bytes();
    let at = 32 + 20; // after the hunk headers and `movea.l d0,a6`
    for (i, word) in [0x4EAEu16, 0xFFD6, 0x4EAE, 0xFFD6].iter().enumerate() {
        program[at + 2 * i..at + 2 * i + 2].copy_from_slice(&word.to_be_bytes());
    }
    let stem = std::env::temp_dir().join(format!("volamos-ppc-profile-{}", std::process::id()));
    let report = stem.with_extension("callgrind");
    fs::write(&stem, program).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .args(["--no-config", "--cpu", "68040", "--ppc", "--profile"])
        .arg(&report)
        .arg(&stem)
        .output()
        .expect("failed to run the volamos binary");
    let profile = fs::read_to_string(&report).unwrap_or_default();
    let _ = fs::remove_file(&stem);
    let _ = fs::remove_file(&report);
    assert_eq!(out.status.code(), Some(5), "{out:?}");
    // Its 11 instructions, all in one function, which calls no other.
    assert_eq!(profile.matches("\nfn=").count(), 1, "{profile}");
    assert!(profile.contains("summary: 11\n"), "{profile}");
    assert!(!profile.contains("calls="), "{profile}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("powerpc.library/GetCPU x2"), "{stderr}");
}
