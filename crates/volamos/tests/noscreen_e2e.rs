//! End-to-end tests for a program with a window where there is no screen to
//! open it on: what it finds out about the public screen, and its requesters,
//! cancelled or asked in the terminal (`--ask-requesters`). The program is
//! `fixtures/noscreen` (`noscreen.c`).

use std::io::Write;
use std::process::{Command, Stdio};

const NOSCREEN_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/noscreen");

/// Runs the fixture and returns its stdout and stderr.
fn run(options: &[&str], input: &str) -> (String, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .args(["--no-config", "--timeout", "60"])
        .args(options)
        .arg(NOSCREEN_PATH)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // The program may be done before it has read everything.
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    let result = child.wait_with_output().unwrap();
    let stderr = String::from_utf8(result.stderr).unwrap();
    assert_eq!(result.status.code(), Some(0), "{stderr}");
    (String::from_utf8(result.stdout).unwrap(), stderr)
}

/// The pens, flags and version are a Kickstart 3.1's for a one-plane screen.
const SCREEN: &str = "font topaz.font 8\n\
    info 2 pens 12 depth 1 flags 1 0 1 1 1 1 1 0 0 1 0 1 1 FFFF\n\
    font topaz.font 8 default 1 again 1\n\
    none 0\n\
    still 8 window 0\n";

#[test]
fn a_program_sees_the_screen_but_gets_no_window_and_requesters_are_cancelled() {
    let (out, err) = run(&[], "Fred\n");
    assert_eq!(
        out,
        format!("{SCREEN}one 0\nname? Fred\ntwo 0\nauto 1\nbuild 0 0\nwait 0\nlast 0\n")
    );
    assert!(
        err.contains("volamos: requester \"Title\": \"The disk\""),
        "{err}"
    );
}

/// The answers and the program's own line come from the same input, in order.
#[test]
fn asked_requesters_take_their_answers_from_stdin_between_the_programs_reads() {
    let (out, err) = run(&["--ask-requesters"], "ask LATER\nFred\n\n0\nskip\n");
    assert_eq!(
        out,
        format!("{SCREEN}one 2\nname? Fred\ntwo 1\nauto 0\nbuild 1 2\nwait 0\nlast 0\n")
    );
    for text in [
        "volamos: requester \"Title\":\n  The disk\n  [1 = Format, 2 = Ask later, 0 = Leave]\n> 2\n",
        "volamos: requester \"System Request\":\n  Sure?\n  Really?\n  [1 = Yes, 0 = No]\n> 0\n",
        "volamos: requester \"System\":\n  Insert it\n  [1 = Retry, 2 = Skip, 0 = Cancel]\n> 2\n",
        "volamos: requester \"System\": \"Please wait\"\n",
        "  Last\n  [1 = Yes, 0 = No]\n> \nvolamos: no answer to the requester, taking 0\n",
    ] {
        assert!(err.contains(text), "{text:?} is not in {err}");
    }
}

/// A line that ends in CR LF is one answer, not one and an empty line.
#[test]
fn answers_can_end_in_cr_lf() {
    let (out, _) = run(&["--ask-requesters"], "0\r\nFred\n0\r\n0\r\n0\r\n0\r\n");
    assert_eq!(
        out,
        format!("{SCREEN}one 0\nname? Fred\ntwo 0\nauto 0\nbuild 0 0\nwait 0\nlast 0\n")
    );
}

/// Piped input can't be asked again, so an answer that is no button gives up.
#[test]
fn a_piped_answer_that_is_no_button_is_the_rightmost() {
    let (out, err) = run(&["--ask-requesters"], "perhaps\nFred\n1\n1\n1\n1\n");
    assert_eq!(
        out,
        format!("{SCREEN}one 0\nname? Fred\ntwo 1\nauto 1\nbuild 1 1\nwait 0\nlast 1\n")
    );
    assert_eq!(err.matches("no answer to the requester").count(), 1);
}
