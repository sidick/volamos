//! End-to-end tests for the standard handles when the host's stdin and stdout
//! are files (issue #742): they are not interactive then, as a handle that an
//! Amiga Shell redirects isn't, while those of a pipe are. The exit code of
//! `fixtures/interactive` (`fixtures/gen_interactive.py`) says which are.

#![cfg(unix)]

use std::fs::{self, File};
use std::process::{Command, Stdio};

const INTERACTIVE_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/interactive");

const OUTPUT: i32 = 1;
const INPUT: i32 = 2;
const STAR: i32 = 4;

/// Runs the fixture with files for stdin and stdout, or pipes, and returns its
/// exit code and what it wrote.
fn run(name: &str, input_file: bool, output_file: bool) -> (i32, String) {
    let dir = std::env::temp_dir().join(format!("volamos-stdio-{name}-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let (input, output) = (dir.join("in"), dir.join("out"));
    fs::write(&input, "text\n").unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_volamos"));
    command.arg(INTERACTIVE_PATH).stdin(Stdio::piped());
    if input_file {
        command.stdin(File::open(&input).unwrap());
    }
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    if output_file {
        command.stdout(File::create(&output).unwrap());
    }
    let result = command.spawn().unwrap().wait_with_output().unwrap();
    let written = match output_file {
        true => fs::read(&output).unwrap(),
        false => result.stdout,
    };
    let _ = fs::remove_dir_all(&dir);
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert_eq!(stderr, "");
    let code = result.status.code().expect("an exit code");
    (code, String::from_utf8(written).unwrap())
}

const WRITTEN: &str = "out\nstar\nend\n";

#[test]
fn a_file_for_stdout_is_not_interactive_but_the_console_is() {
    let result = run("out", false, true);
    assert_eq!(result, (INPUT | STAR, WRITTEN.to_string()));
}

#[test]
fn a_file_for_stdin_is_not_interactive() {
    let result = run("in", true, false);
    assert_eq!(result, (OUTPUT | STAR, WRITTEN.to_string()));
}

#[test]
fn pipes_are_interactive() {
    let result = run("pipes", false, false);
    assert_eq!(result, (OUTPUT | INPUT | STAR, WRITTEN.to_string()));
}
