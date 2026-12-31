//! What `IoErr()` is after each `dos.library` call (issue #783):
//! `fixtures/ioerrs` on a host directory, against what it printed on a real
//! Kickstart 3.2 on an FFS partition (`ioerrs.txt`). 3.1 differs from that only in
//! `Flush()`, which left `IoErr()` alone, and in `Close()`'s result.

use std::path::PathBuf;
use std::process::Command;

/// Where volamos differs: the call with the result there, and what it has here.
const DIFFERENCES: &[(&str, &str)] = &[
    // FFS's own: -1 when it needs no block of the disk.
    ("Write(file, \"x\", 0): 0, IoErr -1", "0, IoErr 0"),
    ("Read(file, text, 4): 4, IoErr -1", "4, IoErr 0"),
    ("Read(file, text, 0): 0, IoErr -1", "0, IoErr 0"),
    ("IsFileSystem(\"dir\"): -1, IoErr 1027", "-1, IoErr 0"),
    // The buffered calls don't tell when a buffer is filled.
    ("Flush(file): -1, IoErr 0", "-1, IoErr 77"),
    ("FGetC(file): 97, IoErr 0", "97, IoErr 77"),
    // The host has the path of what a link names, not what `MakeLink` was given.
    (
        "ReadLink(proc->dvp_Port, lock, \"soft\", text, 256): 4, IoErr 233",
        "16, IoErr 233",
    ),
    // There is no notification.
    ("StartNotify(&notify): -1, IoErr 0", "0, IoErr 209"),
    ("EndNotify(&notify): IoErr 0", "IoErr 77"),
    // `SYS:` is a volume here, not an assign.
    (
        "FindDosEntry(list, \"SYS\", LDF_ASSIGNS): yes, IoErr 77",
        "no, IoErr 77",
    ),
];

#[test]
fn ioerr_after_each_call_is_that_of_a_real_kickstart() {
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
    let dir = std::env::temp_dir().join(format!("volamos-ioerrs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for jit in [&[][..], &["--no-jit"]] {
        let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
            .env("HOME", &dir)
            .current_dir(&dir)
            .args(jit)
            .args(["-V", &format!("SYS:{}", fixtures.display())])
            .args(["-V", &format!("TEST:{}", dir.display())])
            .arg(fixtures.join("ioerrs"))
            .arg("TEST:")
            .output()
            .expect("failed to run the volamos binary");
        let actual = String::from_utf8_lossy(&output.stdout).into_owned();
        // What the Shell itself says about a failed `Execute()` isn't printed here.
        let real: Vec<&str> = include_str!("ioerrs.txt")
            .lines()
            .filter(|line| !line.contains(" failed returncode "))
            .collect();
        for (actual, real) in actual.lines().zip(real.iter().copied()) {
            let own = DIFFERENCES.iter().find(|(line, _)| *line == real);
            let expected = own.map_or(real.to_string(), |(line, own)| {
                let call = line.rfind(if line.contains("): ") { "): " } else { ": " });
                format!(
                    "{}: {own}",
                    &line[..call.unwrap() + usize::from(line.contains("): "))]
                )
            });
            assert_eq!(actual, expected);
        }
        assert_eq!(actual.lines().count(), real.len());
        assert_eq!(output.status.code(), Some(0), "{output:?}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}
