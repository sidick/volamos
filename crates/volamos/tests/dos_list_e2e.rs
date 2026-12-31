//! The device list a program can change (issue #115), with
//! `fixtures/doslist`: it makes, adds, finds and removes entries, and has a
//! second process want the list while it holds it. The expected output is what
//! the same binary printed on a real Kickstart 3.1 (40.68, A1200) and 3.2 in
//! Copperline, which printed the same.

use std::process::{Command, Output};

const REAL: &str = "\
made: type 0, name 6 \"DlTest\", next 0, rest zero
add device: yes, IoErr 77
add device of the same name: no, IoErr 203
add volume named as the device: yes, IoErr 77
add volume of the same name and date: no, IoErr 203
add volume of the same name, another date: yes, IoErr 77
add another volume: yes, IoErr 77
add device named as a volume: no, IoErr 203
assign to a device's name: no, IoErr 203
assign to a volume's name: no, IoErr 203
find the device: yes
find the volume: the second
find it with a colon: no
order: vol3 vol2 vol dev
device under a volume lock: found
Forbid while locked: yes
lock without READ or WRITE: no, IoErr 77
lock without a type: yes
READ inside our WRITE: yes
WRITE inside our READ: no
READ inside our READ: no
WRITE inside our WRITE: yes
other READ, the list free: gets it
other WRITE, the list free: gets it
other READ against READ: refused
other WRITE against READ: refused
other READ against WRITE: refused
other WRITE against WRITE: refused
other devices READ against volumes WRITE: refused
another process's WRITE against WRITE: waits, then gets it
another process's READ against WRITE: waits, then gets it
another process's WRITE against READ: waits, then gets it
another process's READ against READ: gets it, then gets it
another process's devices READ against volumes READ: gets it, then gets it
another process's READ against an attempted READ: waits, then gets it
remove vol: yes, IoErr 77
remove vol again: no, IoErr 77
remove vol2: yes, IoErr 77
remove vol3: yes, IoErr 77
remove dev: yes, IoErr 77
remove dev2: no, IoErr 77
left: nothing
";

fn doslist(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_volamos"))
        .arg(format!(
            "{}/../../fixtures/doslist",
            env!("CARGO_MANIFEST_DIR")
        ))
        .args(args)
        .output()
        .expect("failed to run volamos")
}

#[test]
fn the_device_list_calls_do_what_they_do_on_a_real_kickstart() {
    let output = doslist(&[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        REAL,
        "stderr: {stderr}"
    );
    assert!(output.status.success(), "stderr: {stderr}");
}

/// An exclusive lock wanted by the holder of a shared one never comes: the
/// run ends with an error naming the call.
#[test]
fn a_lock_on_the_device_list_that_can_never_come_is_a_reported_deadlock() {
    let output = doslist(&["stuck"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("LockDosList") && stderr.contains("would deadlock"),
        "stderr: {stderr}"
    );
    assert!(!output.status.success());
}

#[test]
fn freeing_an_entry_that_is_on_the_device_list_is_reported() {
    let output = doslist(&["freelisted"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("FreeDosEntry") && stderr.contains("still on the device list"),
        "stderr: {stderr}"
    );
    assert!(!output.status.success());
}
