//! `StartNotify()` on volamos's own volumes (issue #523): `fixtures/notifies` on
//! a host directory and on a disk image, against what it printed on a real
//! Kickstart 3.2 on an FFS partition (`notifies.txt`).

use amiga_ffs::populate::Populator;
use amiga_ffs::{BlockSink, BlockSource, FormatOptions, Variant};
use std::path::{Path, PathBuf};
use std::process::Command;

const BLOCKS: u64 = 1760;

struct Mem(Vec<u8>);

impl BlockSource for Mem {
    type Error = std::convert::Infallible;
    fn block_size(&self) -> usize {
        512
    }
    fn read_block(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), Self::Error> {
        let off = lba as usize * 512;
        buf.copy_from_slice(&self.0[off..off + 512]);
        Ok(())
    }
    fn block_count(&self) -> Option<u64> {
        Some(self.0.len() as u64 / 512)
    }
}

impl BlockSink for Mem {
    type Error = std::convert::Infallible;
    fn block_size(&self) -> usize {
        512
    }
    fn write_block(&mut self, lba: u64, buf: &[u8]) -> Result<(), std::convert::Infallible> {
        let off = lba as usize * 512;
        self.0[off..off + 512].copy_from_slice(buf);
        Ok(())
    }
}

/// What is printed here where a real FFS prints the first; see the module docs
/// of `dosnotify.rs`. By line, as some calls are made more than once.
const DIFFERENCES: &[(usize, &str, &str)] = &[
    // A new size counts.
    (22, "Close(file):", "Close(file): dir file hard FILE"),
    // So does deleting a link, and making a soft one.
    (
        56,
        "DeleteFile(\"none\"): dir",
        "DeleteFile(\"none\"): dir none",
    ),
    (
        57,
        "MakeLink(\"none\", (LONG)\"file\", LINK_SOFT): dir",
        "MakeLink(\"none\", (LONG)\"file\", LINK_SOFT): dir none",
    ),
    (
        58,
        "DeleteFile(\"none\"): dir",
        "DeleteFile(\"none\"): dir none",
    ),
    // The request is for a name in a directory that was renamed.
    (68, "Close(file): sub/deep", "Close(file):"),
    // The other link is left as it was.
    (
        75,
        "DeleteFile(\"file\"): dir file hard FILE",
        "DeleteFile(\"file\"): dir file FILE",
    ),
    // `RAM:` has the right `nm_Code`, and `EndNotify` then takes the messages
    // that are left.
    (
        83,
        "type 5, length 0, class 40000000, code 0, request 1, reply port 1",
        "type 5, length 0, class 40000000, code 1234, request 1, reply port 1",
    ),
    (
        86,
        "ended: 2 waiting, flags 11",
        "ended: 0 waiting, flags 11",
    ),
    (92, "ended: 1 waiting", "ended: 0 waiting"),
    (
        98,
        "StartNotify 'CON:': 0 209, full name 0, handler set",
        "StartNotify 'CON:': 0 209, full name 0, handler 0",
    ),
];

/// The same, but in the part after `details()`.
const LINK_DIFFERENCES: &[(&str, &str)] = &[
    (
        "Rename(\"soft\", \"none\"): dir*2",
        "Rename(\"soft\", \"none\"): dir*2 none soft",
    ),
    (
        "Rename(\"none\", \"soft\"): dir*2",
        "Rename(\"none\", \"soft\"): dir*2 none soft",
    ),
];

fn expected() -> Vec<String> {
    let mut lines: Vec<String> = include_str!("notifies.txt")
        .lines()
        .map(str::to_string)
        .collect();
    for (line, real, here) in DIFFERENCES {
        assert_eq!(lines[line - 1], *real, "line {line}");
        lines[line - 1] = here.to_string();
    }
    for (real, here) in LINK_DIFFERENCES {
        replace(&mut lines, real, here);
    }
    lines
}

fn replace(lines: &mut [String], real: &str, here: &str) {
    let line = lines.iter_mut().rfind(|line| *line == real);
    *line.expect(real) = here.to_string();
}

fn run(dir: &Path, options: &[&str], arguments: &[&str]) -> Vec<String> {
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
    // `Echo` is in the ROM of a real one.
    let commands = dir.join("commands");
    std::fs::create_dir_all(&commands).unwrap();
    std::fs::copy(fixtures.join("echoargs"), commands.join("Echo")).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .env("HOME", dir)
        .current_dir(dir)
        .args(["-V", &format!("SYS:{}", fixtures.display())])
        .args(["-V", &format!("CMD:{}", commands.display())])
        .args(["--path", "CMD:"])
        .args(options)
        .arg(fixtures.join("notifies"))
        .arg("TEST:")
        .args(arguments)
        .output()
        .expect("failed to run the volamos binary");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines().map(str::to_string).collect()
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("volamos-notifies-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn a_host_directory_tells_of_changes_as_a_real_ffs_does() {
    let dir = temp_dir("host");
    let volume = format!("TEST:{}", dir.display());
    assert_same(&run(&dir, &["-V", &volume], &[]), &expected());
    std::fs::remove_dir_all(dir).unwrap();
}

/// But that a file with a hard link to it can't be deleted there (202), so it is
/// still the linked one afterwards.
#[test]
fn a_disk_image_tells_of_changes_as_a_real_ffs_does() {
    let dir = temp_dir("image");
    let image = dir.join("vol.adf");
    let opts = FormatOptions::new(Variant::Ffs, BLOCKS, b"Vol");
    let blank = Mem(vec![0; BLOCKS as usize * 512]);
    let disk = Populator::new(blank, &opts).unwrap().finish().unwrap();
    std::fs::write(&image, disk.0).unwrap();
    let mount = format!("{},rw,mount=TEST", image.display());
    let mut expected = expected();
    expected[74] = "DeleteFile(\"file\"):".to_string();
    expected.insert(74, "DeleteFile(\"file\"): IoErr 202".to_string());
    assert_eq!(expected[77], "Close(file): dir file FILE");
    expected[77] = "Close(file): dir file hard FILE".to_string();
    for real in [
        "Close(file): dir file",
        "SetProtection(\"soft\", 0): dir file",
    ] {
        replace(
            &mut expected,
            &format!("{real} FILE"),
            &format!("{real} hard FILE"),
        );
    }
    assert_same(&run(&dir, &["-D", &mount], &[]), &expected);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A change that waits for a reply is no message any more after `EndNotify`,
/// and the software interrupt of a `PA_SOFTINT` port has run as `Close` returns.
/// A handle that is freed without a close, and the directory that is made for a
/// default icon, are told of too.
#[test]
fn what_a_real_filesystem_was_not_asked() {
    let dir = temp_dir("more");
    let volume = format!("TEST:{}", dir.display());
    std::fs::create_dir(dir.join("env")).unwrap();
    let env = format!("ENV:{}", dir.join("env").display());
    let output = run(&dir, &["-V", &volume, "-V", &env], &["more"]);
    let expected = [
        "due: 1 waiting, flags 80000009",
        "ended: 0 waiting",
        "interrupts by the end of Close: 1",
        "opened: -1, 0 waiting",
        "freed: 1 waiting",
        "icon: 1, 1 waiting",
    ];
    assert_same(&output, &expected.map(str::to_string));
    std::fs::remove_dir_all(dir).unwrap();
}

fn assert_same(actual: &[String], expected: &[String]) {
    for (i, (a, e)) in actual.iter().zip(expected).enumerate() {
        assert_eq!(a, e, "line {}", i + 1);
    }
    assert_eq!(actual.len(), expected.len());
}
