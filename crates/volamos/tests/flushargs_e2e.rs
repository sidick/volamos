//! What `Flush()` and `Seek()` do to the arguments in the buffer of `Input()` (issue
//! #796): `fixtures/flushargs` against what it printed on a real Kickstart 3.1 (40.68,
//! A1200 in Copperline; `flushargs.txt`).

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

fn run(name: &str, args: &[&str], input: &str) -> String {
    let program = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/flushargs");
    let dir = std::env::temp_dir().join(format!("volamos-flushargs-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .env("HOME", &dir)
        .current_dir(&dir)
        .args(["-V", &format!("TEST:{}", dir.display())])
        .arg(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to run the volamos binary");
    // It may have ended without reading it.
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    let output = child.wait_with_output().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

/// In programs started by `RunCommand` and `CreateNewProc`, with a file or `NIL:` as
/// the input.
#[test]
fn flush_and_seek_drop_the_arguments_as_on_a_real_kickstart() {
    let actual = run("real", &["TEST:"], "");
    let real = include_str!("flushargs.txt");
    let mut call = "";
    for (i, (a, r)) in actual.lines().zip(real.lines()).enumerate() {
        if !r.starts_with(' ') {
            call = r;
        }
        assert_eq!(a, r, "line {}, {call}", i + 1);
    }
    assert_eq!(actual.lines().count(), real.lines().count());
}

/// In the program volamos itself starts, with the host's standard input.
#[test]
fn a_flush_leaves_the_host_input_for_the_program_to_read() {
    for (letter, flushed) in [("f", 77), ("g", 209), ("u", 209)] {
        let actual = run(letter, &[letter, "one", "two"], "answer\nmore\n");
        let expected = format!(
            "  Flush: -1, IoErr {flushed}\n  FGets: <answer>\n  FGets: <more>\n  at: -1, IoErr 0\n"
        );
        assert_eq!(actual, expected, "{letter}");
    }
}

#[test]
fn readargs_after_a_flush_reads_a_line_of_the_input() {
    let actual = run("line", &["r", "one", "two"], "answer\nmore\n");
    assert!(
        actual.contains("  ReadArgs: answer, IoErr 0\n  FGets: <more>\n"),
        "{actual}"
    );
}

#[test]
fn readargs_of_a_text_of_its_own_leaves_the_input_alone() {
    let actual = run("own", &["o", "one", "two"], "answer\nmore\n");
    assert!(
        actual.contains("  FGets: <answer>\n  FGets: <more>\n"),
        "{actual}"
    );
}

#[test]
fn what_follows_readargs_is_the_input_and_not_the_end_of_the_line() {
    let actual = run("readargs", &["R", "one", "two"], "answer\nmore\n");
    assert!(
        actual.contains("  FGets: <answer>\n  FGets: <more>\n"),
        "{actual}"
    );
}
