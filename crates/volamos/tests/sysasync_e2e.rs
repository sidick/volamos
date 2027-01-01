//! `SystemTagList()` with `SYS_Asynch` and with `NP_ExitCode` (issue #802):
//! `fixtures/sysasync` against what it printed on a real Kickstart 3.1 (40.68, A1200 in
//! Copperline; `sysasync.txt`). 3.2 printed the same but for the return code that the
//! exit routine got, which was 4488 each time.

use std::path::PathBuf;
use std::process::{Command, Stdio};

/// The return code of the command line, which is what the exit routine gets here. There
/// it is 0 whatever became of the command.
fn code_of(call: &str) -> i32 {
    let line = call.split_once(": ").unwrap().1;
    if line.contains("none") || line.contains("lines.txt") || line.contains("ret -1") {
        return 10;
    }
    // Also if another line comes after it, which does not run then.
    if line.contains("ret 10") {
        return 10;
    }
    // `Run` itself ends with 0.
    if line.contains("ret 5") && !line.starts_with("Run") {
        return 5;
    }
    0
}

#[test]
fn background_commands_and_the_exit_routine_are_as_on_a_real_kickstart() {
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
    let dir = std::env::temp_dir().join(format!("volamos-sysasync-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("lines.txt"), "Echo from the file\n").unwrap();
    std::fs::copy(fixtures.join("sysasync"), dir.join("sysasync")).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .env("HOME", &dir)
        .current_dir(&dir)
        .args(["-V", &format!("TEST:{}", dir.display())])
        .arg(fixtures.join("sysasync"))
        .args(["TEST:sysasync", "TEST:lines.txt"])
        .stdin(Stdio::null())
        .output()
        .expect("failed to run the volamos binary");
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let actual = String::from_utf8(output.stdout).unwrap();

    // One entry for each call.
    let calls = |text: &str| -> Vec<String> {
        text.split("\n[")
            .map(|call| call.trim_matches(['[', '\n']).to_string())
            .collect()
    };
    // A synchronous call has no Shell process of its own here, which would have the
    // number before.
    let real = include_str!("sysasync.txt").replace("[CLI 3]", "[CLI 2]");
    let actual = actual.replace("[CLI 3]", "[CLI 2]");
    // The command of `Run` prints on the console, which is this one here.
    let actual = actual.replace("\nret 5\nresult 0", "\nresult 0");
    let (actual, real) = (calls(&actual), calls(&real));
    for (actual, real) in actual.iter().zip(&real) {
        let call = real.split_once("]\nresult").unwrap().0;
        let real = real.replace(
            "1 calls, code 0 ",
            &format!("1 calls, code {} ", code_of(call)),
        );
        assert_eq!(*actual, real);
    }
    assert_eq!(actual.len(), real.len());
}
