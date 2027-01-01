//! Strings of several lines given to `System()` and `Execute()` (issue #799), with
//! `fixtures/syslines`.

use std::path::PathBuf;
use std::process::{Command, Stdio};

/// As on a real Kickstart 3.1 (40.68, A1200 in Copperline), but for these: the exit
/// routine gets 0 there instead of the return code (1000 is `NP_ExitData`) and is called
/// for every string; and `Execute("", file, 0)` runs the commands in the file.
#[test]
fn the_lines_of_a_string_run_until_one_fails() {
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
    let dir = std::env::temp_dir().join(format!("volamos-syslines-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .env("HOME", &dir)
        .current_dir(&dir)
        .args(["-V", &format!("TEST:{}", fixtures.display())])
        .arg(fixtures.join("syslines"))
        .args(["TEST:syslines", "TEST:syslines.c"])
        .stdin(Stdio::null())
        .output()
        .expect("failed to run the volamos binary");
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "[9]\nret 9\nret 0\ncode 0\n\
         [10]\nret 10\nTEST:syslines failed returncode 10\ncode 10\n\
         [-1]\nret -1\nTEST:syslines failed returncode 10\ncode 10\n\
         [not a program]\nTEST:syslines.c: file is not executable\n\
         TEST:syslines.c failed returncode 10\ncode 10\n\
         [exit code of two]\ncode 4 calls 1 last 1004\n\
         [exit code when one fails]\nTEST:syslines failed returncode 20\ncode 20 calls 0 last 0\n\
         [exit code of none]\ncode 0 calls 0 last 0\n\
         [Execute without a command]\n0\nnone: -1\n",
        "{output:?}"
    );
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(
        errors.contains("reading commands from a file is not supported"),
        "{errors}"
    );
}
