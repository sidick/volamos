//! What the process that runs the commands of `SystemTagList()` is to others (issue
//! #802), with `fixtures/sysshell`.

use std::path::PathBuf;
use std::process::{Command, Stdio};

fn run(more: &[&str]) -> String {
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .env("HOME", std::env::temp_dir())
        .args(["--stack", "32768"])
        .args(["-V", &format!("TEST:{}", fixtures.display())])
        .arg(fixtures.join("sysshell"))
        .arg("TEST:sysshell")
        .args(more)
        .stdin(Stdio::null())
        .output()
        .expect("failed to run the volamos binary");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

/// As on a real Kickstart 3.1 and 3.2 (A1200 in Copperline): a break sent to the CLI
/// number reaches the command, also by the process found before it ran, and each line
/// runs once whatever the exit routine does to the tags.
#[test]
fn a_shell_process_and_its_command_are_one_to_others() {
    assert_eq!(run(&[]), include_str!("sysshell.txt"));
}

/// Not comparable: a real 3.1 stops in these.
#[test]
fn a_caller_can_read_on_and_its_exit_routine_has_its_stack() {
    let printed = run(&["more"]);
    let more = printed
        .strip_prefix(include_str!("sysshell.txt"))
        .expect("the same as without `more` first");
    assert_eq!(
        more,
        "[break at once]\nRAM:out has <waiting\nbreak\n>\nits stack is over 8000\n\
         [reading on]\nA ZBC YD\n"
    );
}
