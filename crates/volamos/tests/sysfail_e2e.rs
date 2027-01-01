//! A synchronous `System()` command that runs as a process of its caller's run and
//! crashes, waits for ever or gets Ctrl-C (issue #799), with `fixtures/sysfail`: its
//! caller goes on, as it does when the command has a run of its own.

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

fn start(mode: &str) -> Child {
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
    Command::new(env!("CARGO_BIN_EXE_volamos"))
        .args(["-V", &format!("TEST:{}", fixtures.display())])
        .arg(fixtures.join("sysfail"))
        .args(["TEST:sysfail", mode])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to run the volamos binary")
}

fn finish(child: Child) -> (String, String) {
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    (
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

#[test]
fn a_command_that_crashes_or_hangs_gives_its_caller_minus_1() {
    for (mode, why) in [
        ("illegal", "illegal instruction"),
        ("jump", "ran off the end of guest memory"),
        ("wait", "would deadlock"),
    ] {
        let (out, err) = finish(start(mode));
        assert_eq!(out, "start\ncode -1 error 205 break 0\n", "{mode}");
        assert!(err.contains(why), "{mode}: {err}");
    }
}

#[test]
fn a_crash_in_supervisor_mode_leaves_the_callers_supervisor_stack_usable() {
    let (out, _) = finish(start("supervisor"));
    assert_eq!(out, "start\ncode -1 error 205 break 0\nsupervisor 2000\n");
}

#[test]
fn a_command_that_cannot_even_end_ends_the_run() {
    let output = start("task").wait_with_output().unwrap();
    assert_eq!(String::from_utf8_lossy(&output.stdout), "start\n");
    assert!(!output.status.success(), "{output:?}");
}

#[test]
fn the_consoles_input_is_an_output_too() {
    let (out, _) = finish(start("input"));
    assert_eq!(out, "start\nhello\ncode 0 error 0 break 0\n");
}

#[cfg(unix)]
#[test]
fn ctrl_c_goes_to_the_command_that_runs() {
    let child = start("break");
    // The command polls for it for ten seconds; its output is `NIL:`, so there is
    // nothing to see when it has started.
    std::thread::sleep(std::time::Duration::from_secs(2));
    // SAFETY: signals a child of this process, which has not been waited for.
    assert_eq!(
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) },
        0
    );
    let (out, _) = finish(child);
    assert_eq!(out, "start\ncode 5 error 0 break 0\n");
}
