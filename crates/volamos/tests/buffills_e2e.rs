//! When the buffered reads set `IoErr()`, and the end of a file that is put back:
//! `fixtures/buffills` against what it printed on a real Kickstart 3.1 (40.68, A1200
//! in Copperline; `buffills.txt`).

use std::path::PathBuf;
use std::process::Command;

#[test]
fn buffered_reads_set_ioerr_when_a_real_one_fills_its_buffer() {
    let program = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/buffills");
    let dir = std::env::temp_dir().join(format!("volamos-buffills-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .env("HOME", &dir)
        .current_dir(&dir)
        .args(["-V", &format!("TEST:{}", dir.display())])
        .arg(program)
        .arg("TEST:")
        .output()
        .expect("failed to run the volamos binary");
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let actual = String::from_utf8(output.stdout).unwrap();
    let real = include_str!("buffills.txt");
    for (i, (a, r)) in actual.lines().zip(real.lines()).enumerate() {
        assert_eq!(a, r, "line {}", i + 1);
    }
    assert_eq!(actual.lines().count(), real.lines().count());
}
