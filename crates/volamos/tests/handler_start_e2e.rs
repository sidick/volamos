//! Handler processes (issue #115), with `fixtures/handlerstart` and the handler
//! it starts, `fixtures/testhandler`: what the handler of a device on the list
//! is started with, packets to it, and how it is ended with the program. The
//! expected output of the first is what the same binaries printed on a real
//! Kickstart 3.1 (40.68, A1200) and 3.2 in Copperline, which printed the same.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

const REAL: &str = "\
GetDeviceProc(htone:some/File): yes\n\
\x20process: name 'HtOne', pri 5, stack 6000, a0 0, d0 0, d1 0\n\
\x20cli 0, current dir 0, home dir 0, task number 0\n\
\x20cis 0, cos 0, ces 0, stack size 6000, flags 0\n\
\x20window 0, console the caller's yes, filesystem the caller's yes\n\
\x20packet: type 0, res1 0, res2 0, path 'htone:some/File'\n\
\x20arg2 is dn_Startup yes, arg3 is the node yes, arg4 0\n\
\x20sent by our port yes, node type 5\n\
\x20list free to the handler: yes\n\
\x20port is the handler's yes, lock 0, flags 0, node yes\n\
\x20seglist set yes, starts 1\n\
GetDeviceProc(HTONE:): yes\n\
\x20starts 1, same port yes\n\
GetDeviceProc(HTONE:): no, IoErr 77\n\
DeviceProc: yes, IoErr 0\n\
DoPkt: 15, IoErr 1234\n\
\x20type 5000, args 1 2 3 4 5, our port yes\n\
DoPkt, answered late: 15, IoErr 1234\n\
DoPkt, not known: 0, IoErr 209\n\
SendPkt: IoErr 77, dp_Port ours yes\n\
AbortPkt: IoErr 77\n\
WaitPkt: the first yes, IoErr 77, res1 10, res2 1234\n\
WaitPkt: the second yes, res1 20\n\
SendPkt to another port: yes\n\
GetDeviceProc(HTONE): yes\n\
\x20the handler's port no\n\
ACTION_DIE: -1, IoErr 0\n\
\x20task cleared yes, ended 1\n\
GetDeviceProc(HTONE:): yes\n\
\x20started again 2\n\
ACTION_DIE: -1, IoErr 0\n\
GetDeviceProc(HTTWO:a): yes\n\
GetDeviceProc(HTTWO:b): yes\n\
\x20list free to the handler: yes, starts 2, two ports yes, task set no, path 'HTTWO:b'\n\
ACTION_DIE: -1, IoErr 0\n\
ACTION_DIE: -1, IoErr 0\n\
Rename(HTTEN:a, HTTEN:b): 0, IoErr 215\n\
\x20starts 2, packets 0\n\
GetDeviceProc(HTFOUR:): yes\n\
\x20the port in dp_Arg4 yes, in dol_Task no\n\
DoPkt to dp_Arg4: 15, IoErr 1234\n\
ACTION_DIE: -1, IoErr 0\n\
two at once, global vector -1: starts 1, done 2, same port yes\n\
two at once, global vector -2: starts 2, done 2, same port yes\n\
removed during a start: yes, answered by then yes\n\
GetDeviceProc(HTTHREE:): no, IoErr 225\n\
\x20starts 1, task 0\n\
GetDeviceProc(HTFIVE:): no, IoErr 205\n\
GetDeviceProc(HTSIX:): no, IoErr 218\n\
GetDeviceProc(HTNONE:): no, IoErr 218\n";

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("volamos-handler-e2e-{}-{n}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fixture(name: &str) -> String {
    format!("{}/../../fixtures/{name}", env!("CARGO_MANIFEST_DIR"))
}

/// Runs `handlerstart` in `dir`, with volamos's `options` before it.
fn run(dir: &Path, options: &[&str], args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_volamos"))
        .env("HOME", dir)
        .current_dir(dir)
        .args(options)
        .arg(fixture("handlerstart"))
        .args(args)
        .output()
        .expect("failed to run volamos")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn a_handler_is_started_as_on_a_real_kickstart() {
    let dir = TempDir::new();
    // There was an L: without the handler file on the real one.
    let l = format!("L:{}", dir.0.display());
    let output = run(&dir.0, &["-V", &l], &[]);
    let stderr = text(&output.stderr);
    assert_eq!(text(&output.stdout), REAL, "stderr: {stderr}");
    assert!(output.status.success(), "stderr: {stderr}");
    assert_eq!(stderr, "", "every handler had ended");
}

#[test]
fn a_task_that_is_no_process_can_call_dopkt() {
    let dir = TempDir::new();
    let output = run(&dir.0, &[], &["task"]);
    assert!(
        text(&output.stdout).contains("DoPkt from a task: 16\n"),
        "{output:?}"
    );
}

/// The handler writes to the disk only when it is told to flush and to end.
fn assert_flushed_and_ended(image: &Path) {
    let disk = fs::read(image).unwrap();
    assert_eq!(&disk[..8], b"flushed\0", "ACTION_FLUSH");
    assert_eq!(&disk[512..518], b"ended\0", "ACTION_DIE");
    assert!(disk[1024..].iter().all(|&b| b == 0));
}

#[test]
fn a_handler_mounted_on_an_image_is_flushed_and_ended_with_the_program() {
    let dir = TempDir::new();
    let image = dir.0.join("t.hdf");
    fs::write(&image, vec![0; 64 * 512]).unwrap();
    let disk = format!("t.hdf,rw,mount=TEST,handler={}", fixture("testhandler"));
    let output = run(&dir.0, &["-D", &disk], &["use", "test:x"]);
    assert_eq!(
        text(&output.stdout),
        "GetDeviceProc(test:x): yes\nDoPkt: 15, IoErr 1234\n",
        "{output:?}"
    );
    assert_eq!(output.status.code(), Some(5), "the program's own code");
    assert_flushed_and_ended(&image);
}

/// As a real system starts those of a disk's partitions when it boots: a
/// program that looks at the device list first finds the port there.
#[test]
fn a_mounted_handler_runs_before_the_program_does() {
    let dir = TempDir::new();
    let image = dir.0.join("t.hdf");
    fs::write(&image, vec![0; 64 * 512]).unwrap();
    let disk = format!("t.hdf,rw,mount=TEST,handler={}", fixture("testhandler"));
    let output = run(&dir.0, &["-D", &disk], &["listed", "TEST"]);
    assert_eq!(
        text(&output.stdout),
        "TEST on the list: yes, dol_Task set: yes\n",
        "{output:?}"
    );
    assert_flushed_and_ended(&image);
}

/// The volume's name then finds the volume, not the device being started.
#[test]
fn a_handler_whose_volume_is_named_as_its_device_gets_the_first_call() {
    let dir = TempDir::new();
    let mut image = vec![0; 64 * 512];
    image[..4].copy_from_slice(b"SAME"); // `testhandler` adds such a volume
    fs::write(dir.0.join("t.hdf"), image).unwrap();
    let disk = format!("t.hdf,rw,mount=TEST,handler={}", fixture("testhandler"));
    let output = run(&dir.0, &["-D", &disk], &["lock", "TEST:x"]);
    assert_eq!(
        text(&output.stdout),
        "Lock: 0, IoErr 209\n",
        "the answer to ACTION_LOCATE_OBJECT, which it doesn't know: {output:?}"
    );
}

/// The program runs all the same, and may try again.
#[test]
fn a_mounted_handler_that_refuses_to_start_is_reported() {
    let dir = TempDir::new();
    let mut disk = vec![0; 64 * 512];
    disk[..4].copy_from_slice(b"FAIL"); // the disk type `testhandler` refuses
    fs::write(dir.0.join("t.hdf"), disk).unwrap();
    let disk = format!("t.hdf,rw,mount=TEST,handler={}", fixture("testhandler"));
    let output = run(&dir.0, &["-D", &disk], &["listed", "TEST"]);
    assert_eq!(
        text(&output.stdout),
        "TEST on the list: yes, dol_Task set: no\n",
        "{output:?}"
    );
    assert!(
        text(&output.stderr).contains("the handler of TEST: did not start (DOS error 225)"),
        "{output:?}"
    );
}

#[test]
fn a_relative_handler_in_a_config_file_is_taken_from_its_directory() {
    let dir = TempDir::new();
    fs::write(dir.0.join("t.hdf"), vec![0; 64 * 512]).unwrap();
    fs::copy(fixture("testhandler"), dir.0.join("my-fs")).unwrap();
    fs::write(
        dir.0.join(".volamos"),
        "DISK=t.hdf,rw,mount=TEST,handler=my-fs\n",
    )
    .unwrap();
    let elsewhere = TempDir::new();
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .env("HOME", &dir.0)
        .current_dir(&elsewhere.0)
        .args([&fixture("handlerstart"), "use", "TEST:"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(5), "{output:?}");
    assert_flushed_and_ended(&dir.0.join("t.hdf"));
}

#[test]
fn a_handler_that_does_not_answer_as_the_program_ends_is_reported() {
    let dir = TempDir::new();
    let started = std::time::Instant::now();
    let output = run(&dir.0, &[], &["deaf"]);
    assert!(
        started.elapsed().as_secs() < 8,
        "with nothing left that could happen, the time limit is not sat out"
    );
    assert_eq!(output.status.code(), Some(5), "{output:?}");
    let stderr = text(&output.stderr);
    assert!(
        stderr.contains("the handler of HtDeaf: did not answer ACTION_FLUSH"),
        "{stderr}"
    );
}

/// The time limit holds for a second handler too, after the first was given up
/// on before the time was up.
#[test]
fn a_busy_handler_does_not_keep_the_run_from_ending() {
    let dir = TempDir::new();
    let started = std::time::Instant::now();
    let output = run(&dir.0, &[], &["busy"]);
    let took = started.elapsed().as_secs();
    assert!((9..30).contains(&took), "{took} s");
    assert_eq!(output.status.code(), Some(5), "{output:?}");
    let stderr = text(&output.stderr);
    for name in ["HtDeaf", "HtBusy"] {
        let expected = format!("the handler of {name}: did not answer ACTION_FLUSH");
        assert!(stderr.contains(&expected), "{stderr}");
    }
}

#[test]
fn a_handler_is_ended_though_the_process_that_wanted_it_was_removed() {
    let dir = TempDir::new();
    let output = run(&dir.0, &[], &["orphan"]);
    assert_eq!(
        text(&output.stdout),
        "started all the same: yes\n",
        "{output:?}"
    );
    let stderr = text(&output.stderr);
    assert!(
        stderr.contains("the handler of HtDeaf: did not answer"),
        "{stderr}"
    );
}

#[test]
fn a_handler_file_that_cannot_be_loaded_is_an_error_before_the_program_starts() {
    let dir = TempDir::new();
    fs::write(dir.0.join("t.hdf"), vec![0; 64 * 512]).unwrap();
    fs::write(dir.0.join("text"), "not a program").unwrap();
    for (handler, why) in [
        ("text", "not an Amiga executable"),
        ("none", "no such file"),
    ] {
        let disk = format!("t.hdf,mount=TEST,handler={handler}");
        let output = run(&dir.0, &["-D", &disk], &["use", "TEST:"]);
        assert_eq!(output.status.code(), Some(98));
        let stderr = text(&output.stderr);
        assert!(stderr.contains(why), "{stderr}");
        assert!(output.stdout.is_empty());
    }
}
