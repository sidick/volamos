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
///         dc.l 0
/// name:   dc.b "powerpc.library",0
/// args:   dc.l $12345678  ; PP_Code
///         ds.b 140
/// ```
fn program_bytes() -> Vec<u8> {
    let words: [u16; 18] = [
        0x2C78, 0x0004, 0x43FA, 0x0022, 0x700F, 0x4EAE, 0xFDD8, 0x4A80, 0x670A, 0x2C40, 0x41FA,
        0x0022, 0x4EAE, 0xFFE2, 0x7005, 0x4E75, 0x4E71, 0x4E71,
    ];
    let mut code: Vec<u8> = words.iter().flat_map(|word| word.to_be_bytes()).collect();
    // args(pc) and name(pc) above are relative to their extension words
    assert_eq!(code.len(), 36);
    code.extend([0; 4]);
    code.extend(b"powerpc.library\0");
    code.extend(0x1234_5678u32.to_be_bytes());
    code.extend([0; 140]);
    executable(&code)
}

/// A program of one code hunk.
fn executable(code: &[u8]) -> Vec<u8> {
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

/// The program above runs code from an address with no memory.
#[test]
fn ppc_code_that_fails_stops_the_program_and_says_where() {
    for flags in [
        &["--cpu", "68040", "--ppc"][..],
        &["--cpu", "68040", "--ppc=warpos"],
        &["--cpu", "68040", "--ppc", "--sanitize"],
    ] {
        let out = run("on", flags);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_ne!(out.status.code(), Some(5), "{flags:?}: {stderr}");
        assert!(
            stderr.contains("0x12345678: in PowerPC code"),
            "{flags:?}: {stderr}"
        );
        assert!(
            stderr.contains("PowerPC registers:\n  pc    12345678\n  lr    "),
            "{flags:?}: {stderr}"
        );
    }
}

/// ```text
/// movea.l 4.w,a6
/// lea     name(pc),a1
/// moveq   #15,d0
/// jsr     -552(a6)        ; OpenLibrary
/// movea.l d0,a6
/// lea     args(pc),a0
/// lea     code(pc),a1
/// move.l  a1,(a0)         ; PP_Code
/// jsr     -30(a6)         ; RunPPC
/// lea     args(pc),a0
/// move.l  20(a0),d0       ; PP_REGS[0]: r3
/// rts
/// nop
/// code:   li r3,7
///         blr
/// name:   dc.b "powerpc.library",0
/// args:   ds.b 144
/// ```
#[test]
fn ppc_code_runs_and_returns_to_the_68k() {
    let words: [u16; 24] = [
        0x2C78, 0x0004, 0x43FA, 0x0032, 0x700F, 0x4EAE, 0xFDD8, 0x2C40, 0x41FA, 0x0036, 0x43FA,
        0x001A, 0x2089, 0x4EAE, 0xFFE2, 0x41FA, 0x0028, 0x2028, 0x0014, 0x4E75, 0x4E71, 0x4E71,
        0x4E71, 0x4E71,
    ];
    let mut code: Vec<u8> = words.iter().flat_map(|word| word.to_be_bytes()).collect();
    code.extend(0x3860_0007u32.to_be_bytes());
    code.extend(0x4E80_0020u32.to_be_bytes());
    code.extend(b"powerpc.library\0");
    code.extend([0; 144]);
    let program = executable(&code);
    let path = std::env::temp_dir().join(format!("volamos-ppc-runs-{}", std::process::id()));
    fs::write(&path, program).unwrap();
    for flags in [
        &["--ppc"][..],
        &["--ppc=warpos"],
        &["--ppc", "--no-jit"],
        &["--ppc", "--sanitize", "--sanitize-uninit"],
        &["--ppc", "--timeout", "60"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_volamos"))
            .args(["--no-config", "--cpu", "68040"])
            .args(flags)
            .arg(&path)
            .output()
            .expect("failed to run the volamos binary");
        assert_eq!(out.status.code(), Some(7), "{flags:?}: {out:?}");
        assert!(out.stderr.is_empty(), "{flags:?}: {out:?}");
    }
    let _ = fs::remove_file(&path);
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

/// The call is made, though what it runs fails: the report is there after an
/// error too.
#[test]
fn ppc_report_counts_the_calls_and_says_where_they_are() {
    let out = run("report", &["--cpu", "68040", "--ppc", "--ppc-report"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(98), "{stderr}");
    assert!(
        stderr.contains("volamos: calls between the processors: RunPPC x1, Run68K x0\n"),
        "{stderr}"
    );
    // The offset of the `jsr -30(a6)`.
    assert!(stderr.contains("hunk 0+0x18): 0x12345678\n"), "{stderr}");
}

#[test]
fn ppc_report_without_ppc_is_refused() {
    let out = run("report-off", &["--cpu", "68040", "--ppc-report"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(98), "{stderr}");
    assert!(stderr.contains("--ppc-report needs --ppc"), "{stderr}");
}

/// ```text
/// movea.l 4.w,a6
/// lea     name(pc),a1
/// moveq   #15,d0
/// jsr     -552(a6)        ; OpenLibrary
/// movea.l d0,a6
/// lea     args(pc),a0
/// lea     ppc(pc),a1
/// move.l  a1,(a0)         ; PP_Code
/// jsr     -30(a6)         ; RunPPC
/// moveq   #5,d0
/// rts
/// name:   dc.b "powerpc.library",0
/// args:   ds.b 144
/// ppc:    nop; li r4,1000; mtctr r4; loop: addi r3,r3,1; bdnz loop; blr
/// ```
fn counting_program() -> Vec<u8> {
    let words: [u16; 18] = [
        0x2C78, 0x0004, 0x43FA, 0x001E, 0x700F, 0x4EAE, 0xFDD8, 0x2C40, 0x41FA, 0x0022, 0x43FA,
        0x00AE, 0x2089, 0x4EAE, 0xFFE2, 0x7005, 0x4E75, 0x4E71,
    ];
    let ppc: [u32; 6] = [
        0x6000_0000,
        0x3880_03E8,
        0x7C89_03A6,
        0x3863_0001,
        0x4200_FFFC,
        0x4E80_0020,
    ];
    let mut code: Vec<u8> = words.iter().flat_map(|word| word.to_be_bytes()).collect();
    code.extend(b"powerpc.library\0");
    code.extend([0; 144]);
    code.extend(ppc.iter().flat_map(|word| word.to_be_bytes()));
    executable(&code)
}

/// Runs [`counting_program`], and returns the line about the PowerPC and the
/// `clock` section of the JSON report.
fn run_counting(test: &str, flags: &[&str]) -> (String, String) {
    let stem = std::env::temp_dir().join(format!("volamos-ppc-{test}-{}", std::process::id()));
    let report = stem.with_extension("json");
    fs::write(&stem, counting_program()).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .args(["--no-config", "--cpu", "68040", "--ppc", "--report-json"])
        .arg(&report)
        .args(flags)
        .arg(&stem)
        .output()
        .expect("failed to run the volamos binary");
    let json = fs::read_to_string(&report).unwrap_or_default();
    let _ = fs::remove_file(&stem);
    let _ = fs::remove_file(&report);
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(5), "{stderr}");
    let line = stderr
        .lines()
        .find(|line| line.starts_with("volamos: PowerPC: "));
    (line.unwrap_or_default().to_string(), json)
}

/// The number before `unit` in `line`.
fn number_before(line: &str, unit: &str) -> u64 {
    let end = line.find(unit).unwrap_or_else(|| panic!("{line}"));
    line[..end]
        .rsplit(' ')
        .next()
        .and_then(|number| number.parse().ok())
        .unwrap_or_else(|| panic!("{line}"))
}

/// Issue #753. The loop has two instructions and takes a cycle a turn. (Without
/// the `nop` it would start in the last word of a cache block, and take two.)
#[test]
fn clock_mhz_counts_powerpc_cycles() {
    let (line, json) = run_counting("clock", &["--clock-mhz", "25"]);
    assert_eq!(number_before(&line, " instructions"), 2004);
    let cycles = number_before(&line, " cycles,");
    assert!((1000..1050).contains(&cycles), "{line}");
    assert!(line.contains(" at 400 MHz"), "{line}");
    assert!(json.contains("\"clock_hz\": 400000000.0"), "{json}");

    // At another rate the same cycles, and each run is the same.
    let flags = ["--clock-mhz", "25", "--ppc-clock-mhz", "200"];
    let (slower, _) = run_counting("clock-200", &flags);
    assert!(slower.contains(" at 200 MHz"), "{slower}");
    assert_eq!(number_before(&slower, " cycles,"), cycles);
    assert_eq!(run_counting("clock-200b", &flags).0, slower);

    let (none, json) = run_counting("clock-off", &[]);
    assert_eq!(none, "");
    assert!(json.contains("\"clock\": null"), "{json}");
}

/// Issue #755. The PowerPC's costs are in columns and a table of their own,
/// and looking at each instruction changes none of them.
#[test]
fn a_profile_has_powerpc_code_beside_the_68ks() {
    let stem = std::env::temp_dir().join(format!("volamos-ppc-profiled-{}", std::process::id()));
    let file = stem.with_extension("cg");
    let clock = ["--clock-mhz", "25"];
    let profiled = |test: &str, clock: &[&str]| {
        let flags = [clock, &["--profile", file.to_str().unwrap()]].concat();
        let (line, _) = run_counting(test, &flags);
        let profile = fs::read_to_string(&file).unwrap_or_default();
        let _ = fs::remove_file(&file);
        (line, profile)
    };
    let (line, profile) = profiled("profiled", &[]);
    assert_eq!(line, "");
    assert!(
        profile.contains("\nevents: Instructions PPCInstructions\nsummary: 11 2004\n"),
        "{profile}"
    );
    let (_, powerpc) = profile.split_once("\nob=PowerPC\n").expect(&profile);
    assert_eq!(powerpc, "\nfl=???\nfn=hunk0+0xc4\n0 0 2004\n");

    let (line, profile) = profiled("profiled-clock", &clock);
    assert_eq!(line, run_counting("profiled-not", &clock).0);
    let cycles = number_before(&line, " cycles,");
    let events = "\nevents: Instructions Cycles PPCInstructions PPCCycles\n";
    assert!(profile.contains(events), "{profile}");
    let costs = format!("\nfn=hunk0+0xc4\n0 0 0 2004 {cycles}\n");
    assert!(profile.contains(&costs), "{profile}");
}

/// Issue #742. One `RunPPC`: the run is longer by its cost, and the PowerPC's
/// own cycles are not.
#[test]
fn a_switch_takes_its_time_under_clock_mhz() {
    let clock = ["--clock-mhz", "25", "--ppc-clock-mhz", "400"];
    let seconds = |json: &str| {
        let (_, clock) = json.split_once("\"clock\": {").expect(json);
        let (_, rest) = clock.split_once("\"cycles\": ").expect(json);
        let end = rest.find(',').expect(json);
        rest[..end].parse::<u64>().expect(json)
    };
    let (free, without) = run_counting("switch-free", &clock);
    let costly = [&clock[..], &["--ppc-switch-cost", "1000"]].concat();
    let (line, with) = run_counting("switch-cost", &costly);
    assert_eq!(line, free);
    // 1 ms at 25 MHz, but for what is rounded.
    let more = seconds(&with) - seconds(&without);
    assert!((24_999..=25_001).contains(&more), "{more}");
    assert!(without.contains("\"switches\": null"), "{without}");
    assert!(with.contains("\"us_each\": 1000.0"), "{with}");
    assert!(with.contains("\"seconds\": 0.001"), "{with}");
}

#[test]
fn ppc_report_says_what_the_switches_would_take() {
    let flags = ["--cpu", "68040", "--ppc", "--ppc-report"];
    let out = run(
        "report-cost",
        &[&flags[..], &["--ppc-switch-cost", "bppc"]].concat(),
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    let line = "volamos: switches between the processors: 1 at 750 us, 0.000750 s (an estimate)\n";
    assert!(stderr.contains(line), "{stderr}");
}

/// Issue #756. Lines of the 68k's code and of the PowerPC's, with the first
/// instruction of each: `lea`, the name (never run), `nop`, `addi`, `blr`.
#[test]
fn coverage_has_the_lines_of_powerpc_code() {
    let lines: [(u32, u32); 5] = [(1, 4), (2, 36), (10, 196), (11, 208), (12, 216)];
    let mut debug: Vec<u8> = [0u32, 0x4C49_4E45, 1] // base, "LINE", the name's longwords
        .iter()
        .flat_map(|long| long.to_be_bytes())
        .collect();
    debug.extend(b"wo.s");
    for (line, offset) in lines {
        debug.extend([line, offset].iter().flat_map(|long| long.to_be_bytes()));
    }
    let mut program = counting_program();
    let end = program.len() - 4;
    let header = [0x3F1, (debug.len() / 4) as u32];
    let header = header.iter().flat_map(|long: &u32| long.to_be_bytes());
    program.splice(end..end, header.chain(debug));

    let stem = std::env::temp_dir().join(format!("volamos-ppc-cover-{}", std::process::id()));
    let info = stem.with_extension("info");
    fs::write(&stem, program).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .args(["--no-config", "--cpu", "68040", "--ppc", "--coverage"])
        .arg(&info)
        .arg(&stem)
        .output()
        .expect("failed to run the volamos binary");
    let text = fs::read_to_string(&info).unwrap_or_default();
    let _ = fs::remove_file(&stem);
    let _ = fs::remove_file(&info);
    assert_eq!(out.status.code(), Some(5), "{out:?}");
    assert_eq!(
        text,
        "TN:\nSF:wo.s\nDA:1,1\nDA:2,0\nDA:10,1\nDA:11,1000\nDA:12,1\nLF:5\nLH:4\nend_of_record\n"
    );
}
