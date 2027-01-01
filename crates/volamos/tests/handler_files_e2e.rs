//! The file calls on a volume of a handler process (issue #115), with
//! `fixtures/packetcalls`: a program that is also the handler, and prints each
//! call, its result, `IoErr()` (77 if it was left alone) and the packets it took.
//! The output expected is what the same binary printed on a real Kickstart 3.1
//! (40.68, A1200) and 3.2 in Copperline, which printed the same.

use std::process::Command;

const REAL: &str = r#"Lock("HTDEV:", SHARED_LOCK): lock1, IoErr 0
  LOCATE_OBJECT nolock 'HTDEV:' -2
Lock("htdev:dir/a", SHARED_LOCK): lock2, IoErr 0
  LOCATE_OBJECT nolock 'htdev:dir/a' -2
Lock("HTVOL:b", EXCLUSIVE_LOCK): lock3, IoErr 0
  LOCATE_OBJECT nolock 'HTVOL:b' -1
Lock("HTDEV:none", SHARED_LOCK): 0, IoErr 205
  LOCATE_OBJECT nolock 'HTDEV:none' -2
Lock("HTDEV:mode", 0): lock4, IoErr 0
  LOCATE_OBJECT nolock 'HTDEV:mode' 0
DupLock(a): lock5, IoErr 0
  COPY_DIR lock2
DupLock(0): 0, IoErr 77
(UnLock(c), 0): 0, IoErr 77
  FREE_LOCK lock5
(UnLock(0), 0): 0, IoErr 77
ParentDir(a): lock6, IoErr 0
  PARENT lock2
ParentDir(root): 0, IoErr 0
  PARENT lock1
SameLock(a, a): 0, IoErr 77
SameLock(a, b): 1, IoErr 0
  SAME_LOCK lock2 lock3
SameLock(a, mode): 1, IoErr 209
  SAME_LOCK lock2 lock4
SameLock(a, host): -1, IoErr 77
SameLock(a, 0): -1, IoErr 77
SameDevice(a, b): -1, IoErr 77
SameDevice(a, host): 0, IoErr 77
ChangeMode(CHANGE_LOCK, b, SHARED_LOCK): -1, IoErr 0
  CHANGE_MODE 0 - -2
Examine(a, fib): -1, IoErr 0
  EXAMINE_OBJECT lock2 -
  'object' 'note' type 2 size 1001 key 1
ExNext(a, fib): -1, IoErr 0
  EXAMINE_NEXT lock2 -
  'first' 'note' type -3 size 1002 key 2
ExNext(a, fib): -1, IoErr 0
  EXAMINE_NEXT lock2 -
  'second' 'note' type -3 size 1003 key 3
ExNext(a, fib): 0, IoErr 232
  EXAMINE_NEXT lock2 -
CreateDir("HTDEV:new"): lock7, IoErr 0
  CREATE_DIR nolock 'HTDEV:new'
CreateDir("HTDEV:none"): 0, IoErr 205
  CREATE_DIR nolock 'HTDEV:none'
DeleteFile("HTDEV:old"): -1, IoErr 0
  DELETE_OBJECT nolock 'HTDEV:old'
DeleteFile("HTDEV:none"): 0, IoErr 205
  DELETE_OBJECT nolock 'HTDEV:none'
Rename("HTDEV:x", "HTDEV:y"): -1, IoErr 0
  RENAME_OBJECT nolock 'HTDEV:x' nolock 'HTDEV:y'
Rename("HTDEV:x", "HTVOL:y"): -1, IoErr 0
  RENAME_OBJECT nolock 'HTDEV:x' nolock 'HTVOL:y'
Rename("HTDEV:none", "HTDEV:y"): 0, IoErr 205
  RENAME_OBJECT nolock 'HTDEV:none' nolock 'HTDEV:y'
Rename("HTDEV:x", "SYS:y"): 0, IoErr 215
Rename("SYS:nothing-here", "HTDEV:y"): 0, IoErr 215
SetProtection("HTDEV:x", 5): -1, IoErr 0
  SET_PROTECT 0 nolock 'HTDEV:x' 5
SetProtection("HTDEV:none", 5): 0, IoErr 205
  SET_PROTECT 0 nolock 'HTDEV:none' 5
SetComment("HTDEV:x", "a note"): -1, IoErr 0
  SET_COMMENT 0 nolock 'HTDEV:x' 'a note'
SetFileDate("HTDEV:x", &when): -1, IoErr 0
  SET_DATE 0 nolock 'HTDEV:x' date
SetOwner("HTDEV:x", 0x10002): -1, IoErr 0
  SET_OWNER 0 nolock 'HTDEV:x' 65538
Open("HTDEV:f", MODE_OLDFILE): yes, IoErr 0
  FINDINPUT handle, port set, nolock 'HTDEV:f'
  fh_Type is the port yes, fh_Port 0, fh_Arg1 1
IsInteractive(f): 0, IoErr 77
Read(f, buf, 5): 5, IoErr 0
  READ file1 the buffer 5
Read(f, buf, 80): 5, IoErr 0
  READ file1 the buffer 80
  'hello'
Read(f, buf, 0): 0, IoErr 0
  READ file1 the buffer 0
Read(f, buf, 99): -1, IoErr 224
  READ file1 the buffer 99
Write(f, buf, 7): 7, IoErr 0
  WRITE file1 the buffer 7
Write(f, buf, 99): -1, IoErr 223
  WRITE file1 the buffer 99
Seek(f, 10, OFFSET_BEGINNING): 42, IoErr 0
  SEEK file1 10 -1
Seek(f, 99, OFFSET_END): -1, IoErr 219
  SEEK file1 99 1
SetFileSize(f, 10, OFFSET_CURRENT): 42, IoErr 0
  SET_FILE_SIZE file1 10 0
SetFileSize(f, 99, OFFSET_BEGINNING): -1, IoErr 219
  SET_FILE_SIZE file1 99 -1
ExamineFH(f, fib): -1, IoErr 0
  EXAMINE_FH file1 -
  'open file' 'note' type -3 size 1009 key 9
DupLockFromFH(f): lock8, IoErr 0
  COPY_DIR_FH file1
ParentOfFH(f): lock9, IoErr 0
  PARENT_FH file1
ChangeMode(CHANGE_FH, f, MODE_OLDFILE): -1, IoErr 0
  CHANGE_MODE 1 - 1005
Close(f): -1, IoErr 77
  END file1
Open("HTDEV:f", MODE_NEWFILE): yes, IoErr 0
  FINDOUTPUT handle, port set, nolock 'HTDEV:f'
Close(f): -1, IoErr 77
  END file2
Open("HTVOL:f", MODE_READWRITE): yes, IoErr 0
  FINDUPDATE handle, port set, nolock 'HTVOL:f'
Close(f): -1, IoErr 77
  END file3
Open("HTDEV:none", MODE_OLDFILE): 0, IoErr 205
  FINDINPUT handle, port set, nolock 'HTDEV:none'
Open("HTDEV:f", MODE_OLDFILE): yes, IoErr 0
  FINDINPUT handle, port set, nolock 'HTDEV:f'
Close(f): 0, IoErr 202
  END file4
(UnLock(mode), 0): 0, IoErr 77
  FREE_LOCK lock4
IsFileSystem("HTDEV:"): -1, IoErr 0
  IS_FILESYSTEM
Lock("HTDEV:g", SHARED_LOCK): lock10, IoErr 0
  LOCATE_OBJECT nolock 'HTDEV:g' -2
OpenFromLock(c): yes, IoErr 0
  FH_FROM_LOCK handle, port set, lock10
Close(f): -1, IoErr 77
  END file5
  pr_CurrentDir is the lock yes
Lock("rel", SHARED_LOCK): lock11, IoErr 0
  LOCATE_OBJECT lock2 'rel' -2
Lock("", SHARED_LOCK): lock12, IoErr 0
  LOCATE_OBJECT lock2 '' -2
Lock(":top", SHARED_LOCK): lock13, IoErr 0
  LOCATE_OBJECT nolock ':top' -2
Lock("/up", SHARED_LOCK): lock14, IoErr 0
  LOCATE_OBJECT lock2 '/up' -2
Open("rel", MODE_OLDFILE): yes, IoErr 0
  FINDINPUT handle, port set, lock2 'rel'
Close(f): -1, IoErr 77
  END file6
CreateDir("rel"): lock15, IoErr 0
  CREATE_DIR lock2 'rel'
DeleteFile("rel"): -1, IoErr 0
  DELETE_OBJECT lock2 'rel'
Rename("rel", "other"): -1, IoErr 0
  RENAME_OBJECT lock2 'rel' lock2 'other'
Rename("rel", "HTDEV:other"): -1, IoErr 0
  RENAME_OBJECT lock2 'rel' nolock 'HTDEV:other'
SetProtection("rel", 5): -1, IoErr 0
  SET_PROTECT 0 lock2 'rel' 5
GetDeviceProc: port ours 1, lock is the current yes, flags 0, node yes
a process started here, its directory: 16, IoErr 0
  COPY_DIR lock2
  LOCATE_OBJECT lock16 'child' -2
  FREE_LOCK lock16
CurrentDir(old) == a: 1, IoErr 77
(UnLock(a), 0): 0, IoErr 77
  FREE_LOCK lock2
AssignLock("HtAs", a): -1, IoErr 77
Lock("HTAS:x", SHARED_LOCK): lock20, IoErr 0
  LOCATE_OBJECT lock18 'HTAS:x' -2
Lock("HTAS:", SHARED_LOCK): lock21, IoErr 0
  LOCATE_OBJECT lock18 'HTAS:' -2
Open("HTAS:x", MODE_OLDFILE): yes, IoErr 0
  FINDINPUT handle, port set, lock18 'HTAS:x'
Close(f): -1, IoErr 77
  END file7
DeleteFile("HTAS:x"): -1, IoErr 0
  DELETE_OBJECT lock18 'HTAS:x'
GetDeviceProc: port ours 1, lock is the assign's yes, flags 0, node yes
AssignLock("HtAs", 0): -1, IoErr 77
  FREE_LOCK lock18
a process with a directory and Output() of its own: 19, IoErr 0
  LOCATE_OBJECT lock19 'child' -2
  FREE_LOCK lock19
  END file8
AssignLock("HtAs", a): -1, IoErr 77
AssignLock("HtAs", b): -1, IoErr 77
  FREE_LOCK lock23
DeleteFile("HTAS:x"): -1, IoErr 0
  DELETE_OBJECT lock24 'HTAS:x'
AssignLock("HtAs", 0): -1, IoErr 77
  FREE_LOCK lock24
Open("HTDEV:nil", MODE_NEWFILE): yes, IoErr 0
  FINDOUTPUT handle, port set, nolock 'HTDEV:nil'
Write(f, buf, 7): 7, IoErr 77
Read(f, buf, 7): 0, IoErr 77
CreateNewProcTags(NP_Entry, (ULONG)child, NP_StackSize, 0x20000000, TAG_DONE): 0, IoErr 103
later: 0, IoErr 0
"#;

/// The same of `fixtures/dircalls`, for names, scans and links.
const REAL_DIRS: &str = include_str!("dircalls.txt");

/// And of `fixtures/runcalls`, for programs that are on the volume.
const REAL_RUNS: &str = include_str!("runcalls.txt");

/// [`REAL_RUNS`] where volamos is known to differ, which is not about handlers:
/// it has no Shell to say what is wrong and return 10, or to make a directory
/// that is given as a command the current one, but gives -1 and the `IoErr()`;
/// and the command name of the program itself has no path. An empty file is as on
/// 3.2 (3.1 has `IoErr()` 0).
fn expected_runs() -> String {
    let mut runs = REAL_RUNS.to_string();
    for (real, here) in [
        (
            "\"HTDEV:empty\"): failed: 0, IoErr 0",
            "\"HTDEV:empty\"): failed: 0, IoErr 212",
        ),
        (
            "HtVol:bin\n  name 'TEST:runcalls'",
            "HtVol:bin\n  name 'runcalls'",
        ),
        (
            "prog: Unknown command\nprog failed returncode 10\n  -> 10, IoErr 205",
            "  -> -1, IoErr 205",
        ),
        (
            "HTDEV:none: Unknown command\nHTDEV:none failed returncode 10\n  -> 10, IoErr 205",
            "  -> -1, IoErr 205",
        ),
        (
            "HTDEV:text: file is not executable\nHTDEV:text failed returncode 10\n  -> 10, IoErr 121",
            "  -> -1, IoErr 121",
        ),
        (
            "System \"HTDEV:bin\"\n  -> 0",
            "System \"HTDEV:bin\"\n  -> -1, IoErr 212",
        ),
        (
            "HTDEV:bin/prog: unable to open redirection file\n\
             HTDEV:bin/prog failed returncode 10\n  -> 10, IoErr 0",
            "  -> -1, IoErr 205",
        ),
    ] {
        assert_eq!(runs.matches(real).count(), 1, "{real}");
        runs = runs.replace(real, here);
    }
    runs
}

/// Runs a fixture and gives what it printed.
fn output_of(options: &[&str], fixture: &str, args: &[&str]) -> String {
    let (stdout, stderr) = outputs_of(options, fixture, args);
    assert_eq!(stderr, "");
    stdout
}

fn outputs_of(options: &[&str], fixture: &str, args: &[&str]) -> (String, String) {
    let fixtures = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/");
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .env("HOME", std::env::temp_dir())
        .args(options)
        .arg(format!("{fixtures}{fixture}"))
        .args(args)
        .output()
        .expect("failed to run volamos");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stderr: {stderr}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    (stdout.into_owned(), stderr.into_owned())
}

/// `assert_eq!` for long texts: the first line that differs, and where.
fn assert_same(actual: &str, expected: &str) {
    for (i, (a, e)) in actual.lines().zip(expected.lines()).enumerate() {
        assert_eq!(a, e, "line {}", i + 1);
    }
    assert_eq!(actual.lines().count(), expected.lines().count());
}

#[test]
fn the_file_calls_send_the_packets_of_a_real_kickstart() {
    assert_same(&output_of(&[], "packetcalls", &[]), REAL);
}

#[test]
fn they_do_so_without_the_jit() {
    assert_same(&output_of(&["--no-jit"], "packetcalls", &[]), REAL);
}

#[test]
fn names_scans_and_links_take_the_packets_of_a_real_kickstart() {
    assert_same(&output_of(&[], "dircalls", &[]), REAL_DIRS);
}

#[test]
fn they_do_so_without_the_jit_too() {
    assert_same(&output_of(&["--no-jit"], "dircalls", &[]), REAL_DIRS);
}

/// The real one reads the file ahead, which volamos does not, so only the packets
/// after that are the same.
#[test]
fn what_was_put_back_is_given_back_to_the_handlers_file() {
    for options in [&[][..], &["--no-jit"]] {
        let output = output_of(options, "packetcalls", &["unread"]);
        assert_same(&output, include_str!("packetcalls-unread.txt"));
    }
}

/// Record locks and notification: the packets, what is in the request, and the
/// messages that `EndNotify` gives back.
#[test]
fn records_and_notification_take_the_packets_of_a_real_kickstart() {
    for options in [&[][..], &["--no-jit"], &["--sanitize"]] {
        let output = output_of(options, "dircalls", &["notify"]);
        assert_same(&output, include_str!("dircalls-notify.txt"));
    }
}

#[test]
fn end_notify_frees_only_a_name_that_start_notify_made() {
    let output = output_of(&[], "dircalls", &["failures"]);
    assert!(
        output.contains("the program's own name: left alone\n"),
        "{output}"
    );
}

/// The fixtures' directory as the volume it was on the real Kickstart.
const RUNS_ON: [&str; 2] = [
    "-V",
    concat!("TEST:", env!("CARGO_MANIFEST_DIR"), "/../../fixtures"),
];

/// Runs `runcalls`, which tries to open two files that are no device.
fn check_runs(options: &[&str]) {
    let (stdout, stderr) = outputs_of(options, "runcalls", &[]);
    assert_same(&stdout, &expected_runs());
    for (line, name) in stderr
        .lines()
        .zip(["HTDEV:text", "HTDEV:bin/noauto.library"])
    {
        let start = format!("volamos: OpenDevice({name:?}): ");
        assert!(line.starts_with(&start), "{stderr}");
    }
    assert_eq!(stderr.lines().count(), 2, "{stderr}");
}

#[test]
fn programs_on_the_volume_run_as_on_a_real_kickstart() {
    check_runs(&RUNS_ON);
}

#[test]
fn they_run_without_the_jit() {
    check_runs(&[&RUNS_ON[..], &["--no-jit"]].concat());
}

#[test]
fn a_second_scan_without_match_end_forgets_the_first() {
    let sys = concat!("SYS:", env!("CARGO_MANIFEST_DIR"));
    let output = output_of(&["-V", sys], "dircalls", &["failures"]);
    let first = output.find("MatchFirst(\"SYS:#?\", &again): 0,");
    let again = &output[first.unwrap_or_else(|| panic!("{output}"))..];
    let next = "MatchNext(&again): 232, IoErr 232\n";
    assert_eq!(again.matches(next).count(), 2, "{again}");
}

/// Where a real Kickstart 3.1 says 264 or follows an empty name, and where it
/// leaves a lock behind.
#[test]
fn a_link_that_cannot_be_read_is_the_handlers_error_and_no_lock_is_lost() {
    let output = output_of(&[], "dircalls", &["failures"]);
    let link = r#"Lock("HTDEV:link", SHARED_LOCK): 0, IoErr 202
  LOCATE_OBJECT nolock 'HTDEV:link' -2
  READ_LINK nolock 'HTDEV:link' - 256
Open("HTDEV:link/a", MODE_OLDFILE): 0, IoErr 202
"#;
    assert_eq!(output.matches(link).count(), 2, "{output}");
    let name = output
        .split("NameFromLock(")
        .nth(1)
        .and_then(|rest| rest.split("Lock(\"").next())
        .unwrap();
    assert!(name.contains("): 0, IoErr 202\n"), "{output}");
    let copies = name.matches("COPY_DIR").count() + name.matches("  PARENT").count();
    assert_eq!(name.matches("FREE_LOCK").count(), copies, "{output}");
}

/// A fresh directory with what the assign tests expect on the volume.
fn assign_dirs(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("volamos-assign-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for sub in ["tx", "ty/d", "ty/sub"] {
        std::fs::create_dir_all(dir.join(sub)).unwrap();
    }
    for (name, text) in [
        ("tx/a", "ax\n"),
        ("ty/a", "ay\n"),
        ("ty/b", "by\n"),
        ("ty/sub/f", "sf\n"),
    ] {
        std::fs::write(dir.join(name), text).unwrap();
    }
    for name in ["dircalls", "assigncalls"] {
        let from = format!("{}/../../fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
        std::fs::copy(from, dir.join(name)).unwrap();
    }
    dir
}

#[test]
fn assigns_on_the_volume_work_as_on_a_real_kickstart() {
    let dir = assign_dirs("handler");
    std::fs::remove_dir_all(dir.join("ty")).unwrap();
    let sys = format!("SYS:{}", dir.display());
    for jit in [&[][..], &["--no-jit"]] {
        let options = [&["-V", &sys], jit].concat();
        let output = output_of(&options, "dircalls", &["assigns"]);
        assert_same(&output, include_str!("dircalls-assigns.txt"));
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// The same calls on volumes of the runtime's own, compared with a real 3.1 and
/// 3.2 on a filesystem of theirs.
#[test]
fn assigns_on_host_directories_work_as_on_a_real_kickstart() {
    let first = "lock FOO TEST:tx add FOO TEST:ty show FOO type FOO:a type FOO:b new FOO:n \
        type TEST:tx/n which FOO:b rem FOO TEST:ty/d rem FOO TEST:tx type FOO:a \
        add NONE TEST:tx add TEST TEST:tx lock TEST TEST:tx \
        lock ANAMEOFMORETHANTHIRTYCHARACTERS TEST:tx rem FOO TEST:ty show FOO type FOO:a \
        path P TEST:ty add P TEST:tx show P type P:b which P:b show P \
        late L TEST:ty add L TEST:tx show L type L:b show L add L TEST:tx type L:n show L \
        drop L show L off P type P:b late G NOWHERE:x show G";
    let more = "late L TEST:ty proc L: show L proc L: path P TEST:ty proc P: \
        lock FOO TEST:tx add FOO TEST:ty proc FOO:b dir FOO:sub/new dir FOO:n2 dir FOO:none/x \
        match FOO:b match FOO:sub/f match FOO:sub/#? \
        readd FOO show FOO type FOO:a type FOO:b readd P type P:b show P \
        rem PROGDIR PROGDIR: rem PROGDIR TEST: add PROGDIR TEST:tx \
        late Q TEST:none proc Q: show Q late SELF SELF:x type SELF:y proc NOPE: \
        lock D TEST:ty/d show D delete TEST:ty/d off D delete TEST:ty/d \
        lock A TEST:tx path B A: lock A TEST:ty type B:b late C A: type C:b \
        lock A TEST:tx type C:b";
    let update = "path P LATER:sub lock LATER TEST:ty scan P:#? scan P:f scan P:none \
        lock A TEST:tx add A TEST:ty update A:a update A:sub/f update A:sub/g update A:b \
        type A:b update A:none/x";
    for (args, real) in [
        (first, include_str!("assigncalls.txt")),
        (more, include_str!("assigncalls-more.txt")),
        (update, include_str!("assigncalls-update.txt")),
    ] {
        let dir = assign_dirs("host");
        let volume = format!("TEST:{}", dir.display());
        let args: Vec<&str> = args.split_whitespace().collect();
        // These were on a directory of the emulator's host there, which could be
        // deleted while an assign had a lock on it. On FFS it can't.
        let held = "delete TEST:ty/d -1\noff D -1\ndelete TEST:ty/d 0\n";
        let real = real.replace(held, "delete TEST:ty/d 0\noff D -1\ndelete TEST:ty/d -1\n");
        assert_same(&output_of(&["-V", &volume], "assigncalls", &args), &real);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

/// On an Amiga there is one device list, so what a command makes of the assigns
/// is there for the program that started it.
#[test]
fn a_command_shares_the_assigns_of_its_caller() {
    let dir = assign_dirs("child");
    let volume = format!("TEST:{}", dir.display());
    // LATER: is no volume or assign yet.
    let run = "TEST:assigncalls type FOO:a add FOO TEST:ty off GONE late L TEST:ty path P LATER:ty";
    let args = [
        "lock", "FOO", "TEST:tx", "lock", "GONE", "TEST:ty", "run", run, "type", "FOO:b", "type",
        "GONE:b", "show", "L", "lock", "LATER", "TEST:", "type", "P:b",
    ];
    let expected = format!(
        "lock FOO TEST:tx -1\nlock GONE TEST:ty -1\nrun {run}\ntype FOO:a 'ax'\n\
         add FOO TEST:ty -1\noff GONE -1\nlate L TEST:ty -1\npath P LATER:ty -1\nran 0\ntype FOO:b 'by'\n\
         type GONE:b error 218\nshow L type 3 'TEST:ty'\nlock LATER TEST: -1\n\
         type P:b 'by'\n"
    );
    assert_same(
        &output_of(&["-V", &volume], "assigncalls", &args),
        &expected,
    );
    std::fs::remove_dir_all(dir).unwrap();
}

/// The limit of 30 characters is one of the Amiga's bytes, and what the list shows
/// of an assign follows a directory that is made later.
#[test]
fn an_accented_assign_name_counts_by_character_and_a_late_directory_is_shown() {
    let dir = assign_dirs("shown");
    let volume = format!("TEST:{}", dir.display());
    let options = ["-V", &volume, "-a", "A:TEST:tx+TEST:later"];
    let name = "\u{f6}".repeat(16);
    let args = [
        "path",
        &name,
        "TEST:tx",
        "show",
        "A",
        "dir",
        "TEST:later",
        "show",
        "A",
    ];
    let output = output_of(&options, "assigncalls", &args);
    let lines: Vec<&str> = output.lines().collect();
    assert!(lines[0].ends_with(" TEST:tx -1"), "{output}");
    assert_eq!(
        lines[1..],
        [
            "show A type 1 TEST:tx (on TEST)",
            "dir TEST:later TEST:later",
            "show A type 1 TEST:tx (on TEST) TEST:later (on TEST)",
        ]
    );
    std::fs::remove_dir_all(dir).unwrap();
}
