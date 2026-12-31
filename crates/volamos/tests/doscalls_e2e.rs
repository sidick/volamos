//! Locks, protection bits, record locks and other results of `dos.library`
//! calls (issue #786): `fixtures/doscalls` on a host directory and on a disk
//! image, against what it printed on a real Kickstart 3.2 on an FFS partition
//! (`doscalls.txt`). 3.1 differs from that only in `ReadLink()`, which looks
//! neither at the size of the buffer nor at the directory the link is in, and in
//! the `IoErr()` of a `SetFileSize()` to before the start (219). And the packets
//! for record locks and `ACTION_FLUSH` (issue #554) in the same way:
//! `fixtures/recordpackets`, `recordpackets.txt`.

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
    fn write_block(&mut self, lba: u64, buf: &[u8]) -> Result<(), Self::Error> {
        let off = lba as usize * 512;
        self.0[off..off + 512].copy_from_slice(buf);
        Ok(())
    }
    fn block_count(&self) -> Option<u64> {
        Some(self.0.len() as u64 / 512)
    }
}

/// `real` as it is here: the call with its result there, and the result here.
fn here(real: &str, differences: &[(&str, &str)]) -> String {
    let Some((line, own)) = differences.iter().find(|(line, _)| *line == real.trim()) else {
        return real.to_string();
    };
    let call = line.rfind(": ").expect("a call") + 2;
    format!("  {}{own}", &line[..call])
}

/// Where volamos differs on any volume.
const DIFFERENCES: &[(&str, &str)] = &[
    // FFS's own: -1 when it needs no block of the disk.
    ("Write(got, \"x\", 1): 1, IoErr -1", "1, IoErr 0"),
    ("Read(got, text, 3) == 3: 1, IoErr -1", "1, IoErr 0"),
    // Left behind by the call before.
    ("UnLockRecord(one, 0, 4): -1, IoErr 240", "-1, IoErr 0"),
    ("UnLockRecord(two, 4, 4): -1, IoErr 240", "-1, IoErr 0"),
    ("UnLockRecord(one, 4, 4): -1, IoErr 240", "-1, IoErr 0"),
    ("UnLockRecord(one, 100, 0): -1, IoErr 240", "-1, IoErr 0"),
    ("UnLockRecords(list): -1, IoErr 241", "-1, IoErr 0"),
    ("UnLockRecord(two, 0, 4): -1, IoErr 241", "-1, IoErr 0"),
    ("UnLockRecord(mine, 0, 4) != 0: 1, IoErr 242", "1, IoErr 0"),
    // As on 3.1.
    (
        "SetFileSize(file, -100, OFFSET_END): -1, IoErr 221",
        "-1, IoErr 219",
    ),
    // The buffered calls don't tell when a buffer is filled.
    ("FGetC(file): 99, IoErr 0", "99, IoErr 77"),
    ("ReadItem(text, 200, NULL): 1, IoErr 0", "1, IoErr 77"),
    ("FGetC(file): -1, IoErr 77", "-1, IoErr 0"),
    // The real result doesn't count what is before the link, or the slash.
    (
        "ReadLink(proc->dvp_Port, lock, \"softdir/inside\", text, 200): 9, IoErr 233",
        "10, IoErr 233",
    ),
    (
        "ReadLink(proc->dvp_Port, lock, \"dir/deep/more\", text, 200): 14, IoErr 233",
        "15, IoErr 233",
    ),
    (
        "ReadLink(proc->dvp_Port, lock, \"softdir/deep\", text, 200): 7, IoErr 233",
        "8, IoErr 233",
    ),
];

/// And on a host directory, where the file is write-protected on the host too.
const ON_HOST: &[(&str, &str)] = &[(
    "SetFileSize(got, 2, OFFSET_BEGINNING): 2, IoErr 0",
    "-1, IoErr 223",
)];

/// What a real FFS prints, with the differences here.
fn expected(host: bool) -> Vec<String> {
    let mut section = "";
    let mut lines: Vec<String> = Vec::new();
    let mut after_close = false;
    for real in include_str!("doscalls.txt").lines() {
        if !real.starts_with(' ') {
            section = real;
        }
        let line = if after_close && real.contains("Record(two, 0, 4") {
            // A lock goes with the handle here; there it stays with the file.
            let call = &real[..real.rfind("): ").unwrap() + 3];
            format!("{call}-1, IoErr 0")
        } else if host && section == "protected from write" && here(real, ON_HOST) != real {
            here(real, ON_HOST)
        } else {
            here(real, DIFFERENCES)
        };
        after_close = real.contains("Close(one)") || after_close && real.contains("  LockRecord(");
        lines.push(line);
    }
    lines
}

fn run(program: &str, dir: &Path, options: &[&str]) -> Vec<String> {
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .env("HOME", dir)
        .current_dir(dir)
        .args(["-V", &format!("SYS:{}", fixtures.display())])
        .args(options)
        .arg(fixtures.join(program))
        .arg("TEST:")
        .output()
        .expect("failed to run the volamos binary");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines().map(str::to_string).collect()
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("volamos-doscalls-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn assert_same(actual: &[String], expected: &[String]) {
    for (i, (a, e)) in actual.iter().zip(expected).enumerate() {
        assert_eq!(a, e, "line {}", i + 1);
    }
    assert_eq!(actual.len(), expected.len());
}

#[test]
fn a_disk_image_has_the_results_of_a_real_kickstart() {
    let dir = temp_dir("image");
    let mount = mount_image(&dir);
    let actual = run("doscalls", &dir, &["-D", &mount]);
    assert_same(&actual, &expected(false));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn flush_and_record_packets_do_what_a_real_ffs_does() {
    // But that a lock goes with the handle here; there it stays with the file.
    let closed = "once the other file is closed: ";
    let real = include_str!("recordpackets.txt").replace(
        &format!("{closed}no 242, after a second"),
        &format!("{closed}yes 0, at once"),
    );
    let real: Vec<String> = real.lines().map(str::to_string).collect();
    let dir = temp_dir("packets");
    let volume = format!("TEST:{}", dir.display());
    assert_same(&run("recordpackets", &dir, &["-V", &volume]), &real);
    let mount = mount_image(&dir);
    assert_same(&run("recordpackets", &dir, &["-D", &mount]), &real);
    std::fs::remove_dir_all(dir).unwrap();
}

/// The `-D` argument for a new, empty FFS disk in `dir`, mounted as `TEST:`.
fn mount_image(dir: &Path) -> String {
    let image = dir.join("vol.adf");
    let opts = FormatOptions::new(Variant::Ffs, BLOCKS, b"Vol");
    let blank = Mem(vec![0; BLOCKS as usize * 512]);
    let disk = Populator::new(blank, &opts).unwrap().finish().unwrap();
    std::fs::write(&image, disk.0).unwrap();
    format!("{},rw,mount=TEST", image.display())
}

/// But for the links: the host has the path of what one names, so `ReadLink`
/// gives that, and `MakeLink` to what is on no volume fails.
#[test]
fn a_host_directory_has_the_results_of_a_real_kickstart() {
    let dir = temp_dir("host");
    let volume = format!("TEST:{}", dir.display());
    let actual = run("doscalls", &dir, &["-V", &volume]);
    let expected = expected(true);
    let links = |lines: &[String]| {
        let start = lines.iter().position(|line| line == "links").unwrap();
        let end = lines.iter().position(|line| line == "texts").unwrap();
        (start, end)
    };
    let (start, end) = links(&actual);
    assert_eq!((start, end), links(&expected));
    assert_same(&actual[..start], &expected[..start]);
    assert_same(&actual[end..], &expected[end..]);
    let links = actual[start..end].join("\n");
    for (link, target) in [
        ("soft", "file"),
        ("softdir/inside", "dir/inside"),
        ("dir/deep/more", "inside/more"),
    ] {
        let target = format!("TEST:doscalls/{target}");
        let line = format!(
            "\"{link}\", text, 200): {}, IoErr 233\n    \"{target}\"",
            target.len()
        );
        assert!(links.contains(&line), "{line}\n{links}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}
