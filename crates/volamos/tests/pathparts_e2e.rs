//! `FilePart()`, `PathPart()` and `AddPart()`: `fixtures/pathparts` prints what
//! it did on real Kickstarts 3.1 and 3.2, which agree.

use std::path::PathBuf;
use std::process::Command;

#[test]
fn paths_are_split_and_joined_as_on_a_real_kickstart() {
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pathparts");
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .env("HOME", std::env::temp_dir())
        .arg(fixture)
        .output()
        .expect("failed to run the volamos binary");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let text = String::from_utf8_lossy(&output.stdout);
    let real = include_str!("pathparts.txt");
    for (line, real) in text.lines().zip(real.lines()) {
        assert_eq!(line, real);
    }
    assert_eq!(text.lines().count(), real.lines().count());
}
