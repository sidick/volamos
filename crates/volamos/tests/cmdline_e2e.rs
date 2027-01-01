//! What a command gets as its arguments for a line given to `System()` (issue #799):
//! `fixtures/cmdline` against what it printed on a real Kickstart 3.1 (40.68, A1200 in
//! Copperline; `cmdline.txt`). Kickstart 2.05 and 3.0 printed the same for the lines
//! without a comment or a redirection in an odd place, which were all they were given.

use std::path::PathBuf;
use std::process::{Command, Stdio};

#[test]
fn a_command_gets_its_line_as_it_does_on_a_real_kickstart() {
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
    let dir = std::env::temp_dir().join(format!("volamos-cmdline-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .env("HOME", &dir)
        .current_dir(&dir)
        .args(["-V", &format!("TEST:{}", fixtures.display())])
        .arg(fixtures.join("cmdline"))
        .arg("TEST:echoargs")
        .stdin(Stdio::null())
        .output()
        .expect("failed to run the volamos binary");
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let actual = String::from_utf8(output.stdout).unwrap();
    // The Shell says that it does not know a command, and its code is 10; here the
    // call fails with -1.
    let mut real = include_str!("cmdline.txt").to_string();
    for name in ["TEST:echoargs>RAM:cmdline.out", "b\"", "none"] {
        let said = format!("{name}: Unknown command\n{name} failed returncode 10\ncode 10\n");
        assert_eq!(real.matches(&said).count(), 1, "{name}");
        real = real.replace(&said, "code -1\n");
    }
    let mut line = "";
    for (a, r) in actual.lines().zip(real.lines()) {
        if r.starts_with('[') {
            line = r;
        }
        assert_eq!(a, r, "{line}");
    }
    assert_eq!(actual.lines().count(), real.lines().count());
}
