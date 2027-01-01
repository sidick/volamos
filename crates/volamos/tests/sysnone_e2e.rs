//! What the Shell says about a `System()` or `Execute()` command that cannot be run or
//! fails, and what the call gives (issue #802): `fixtures/sysnone` against what it
//! printed on a real Kickstart 3.1 (40.68, A1200 in Copperline; `sysnone.txt`). 3.0 and
//! 3.2 printed the same.

use std::path::PathBuf;
use std::process::{Command, Stdio};

#[test]
fn the_shell_says_what_is_wrong_with_a_command() {
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
    let dir = std::env::temp_dir().join(format!("volamos-sysnone-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("lines.txt"), "Echo from the file\n").unwrap();
    std::fs::copy(fixtures.join("sysnone"), dir.join("sysnone")).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .env("HOME", &dir)
        .current_dir(&dir)
        .args(["-V", &format!("TEST:{}", dir.display())])
        .arg(fixtures.join("sysnone"))
        .args(["TEST:sysnone", "TEST:lines.txt"])
        .stdin(Stdio::null())
        .output()
        .expect("failed to run the volamos binary");
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let actual = String::from_utf8(output.stdout).unwrap();

    let none = "none: Unknown command\nnone failed returncode 10\n";
    let text = "TEST:lines.txt: file is not executable\nTEST:lines.txt failed returncode 10\n";
    let ten = "TEST:sysnone failed returncode 10\n";
    let error = "TEST:sysnone: Error 123\nTEST:sysnone failed returncode 10\n";
    let mut real = include_str!("sysnone.txt").to_string();
    for (there, here) in [
        // A synchronous call has no Shell process of its own here, which would have the
        // number before.
        ("[CLI 3]\n".to_string(), "[CLI 2]\n".to_string()),
        // `Execute` without an output prints on the console there, which is not what the
        // program's own output went to.
        (
            "[Execute: none a b]\n".to_string(),
            format!("[Execute: none a b]\n{none}"),
        ),
        (
            "[Execute: TEST:lines.txt]\n".to_string(),
            format!("[Execute: TEST:lines.txt]\n{text}"),
        ),
        (
            "[Execute: TEST:sysnone ret 10]\n".to_string(),
            format!("[Execute: TEST:sysnone ret 10]\n{ten}"),
        ),
        (
            "[Execute: TEST:sysnone ret -1]\n".to_string(),
            format!("[Execute: TEST:sysnone ret -1]\n{error}"),
        ),
    ] {
        assert_eq!(real.matches(&there).count(), 1, "{there}");
        real = real.replace(&there, &here);
    }
    let mut call = "";
    for (a, r) in actual.lines().zip(real.lines()) {
        if r.starts_with('[') {
            call = r;
        }
        assert_eq!(a, r, "{call}");
    }
    assert_eq!(actual.lines().count(), real.lines().count());
}
