//! The streams of a synchronous `System()` command (issue #799): `fixtures/systreams`
//! against what it printed on a real Kickstart 3.1 (40.68, A1200 in Copperline;
//! `systreams.txt`), which 3.2 printed too.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

#[test]
fn a_command_has_the_streams_of_its_caller_or_the_ones_given() {
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
    let dir = std::env::temp_dir().join(format!("volamos-systreams-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .env("HOME", &dir)
        .current_dir(&dir)
        .args(["-V", &format!("TEST:{}", fixtures.display())])
        .arg(fixtures.join("systreams"))
        .arg("TEST:systreams")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("failed to run the volamos binary");
    // None of the commands is to read this. It may end without having read it.
    let _ = child.stdin.take().unwrap().write_all(b"from the host\n");
    let output = child.wait_with_output().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(output.status.code(), Some(0), "{output:?}");

    // A real one reads a whole buffer ahead, so the caller's file is at its end
    // afterwards, and a `Flush` in the command goes back from there. Here a file is
    // read no further than what was asked for.
    let mut real = include_str!("systreams.txt").to_string();
    for (there, here, times) in [
        (
            "caller position 4, then two",
            "caller position 8, then three",
            1,
        ),
        (
            "caller position 19, then nothing",
            "caller position 4, then two",
            2,
        ),
        ("read four", "read two", 1),
    ] {
        assert_eq!(real.matches(there).count(), times, "{there}");
        real = real.replace(there, here);
    }
    assert_eq!(String::from_utf8_lossy(&output.stdout), real);
}
