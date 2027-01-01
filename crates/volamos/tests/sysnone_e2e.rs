//! What the Shell says about a `System()` or `Execute()` command that cannot be run or
//! fails, and what the call gives (issue #802): `fixtures/sysnone` against what it
//! printed on a real Kickstart 3.1 (40.68, A1200 in Copperline; `sysnone.txt`). 3.0 and
//! 3.2 printed the same. Its asynchronous part is not compared: there the call is 0 and the
//! messages go to the command's output, where volamos fails the call.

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
    let actual = actual.split("[SYS_Asynch").next().unwrap();

    let none = "none: Unknown command\nnone failed returncode 10\n";
    let text = "TEST:lines.txt: file is not executable\nTEST:lines.txt failed returncode 10\n";
    let ten = "TEST:sysnone failed returncode 10\n";
    let error = "TEST:sysnone: Error 123\nTEST:sysnone failed returncode 10\n";
    let mut real = include_str!("sysnone.txt").to_string();
    for (there, here) in [
        // The Shell makes a directory its current one, which is not done here.
        (
            "[plain: RAM:]\nresult 0 error 0\n".to_string(),
            "[plain: RAM:]\nRAM:: object is not of required type\n\
             RAM: failed returncode 10\nresult 10 error 212\n"
                .to_string(),
        ),
        // The redirection is opened before the command is looked for.
        (
            format!("[plain: none >RAM:line]\n{none}result 10 error 205\n"),
            format!("[plain: none >RAM:line]\n{none}result 10 error 205\nRAM:line has <>\n"),
        ),
        (
            format!("[plain: TEST:lines.txt >RAM:line]\n{text}result 10 error 121\n"),
            format!(
                "[plain: TEST:lines.txt >RAM:line]\n{text}result 10 error 121\nRAM:line has <>\n"
            ),
        ),
        // `Run` with nothing to run.
        (
            "[CLI 3]\nresult 0 error 0\n".to_string(),
            "Run: Unknown command\nRun failed returncode 10\nresult 10 error 205\n".to_string(),
        ),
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
