//! `icon.library` on volumes that are not host directories (issue #792), and
//! `ReadItem()` and `Rename()` with a handler's, by `fixtures/iconcalls`. The
//! `iconcalls*.txt` files are what it printed on a real Kickstart 3.1 (40.68, A1200
//! in Copperline).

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

fn run(dir: &Path, options: &[&str], args: &[&str]) -> String {
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .env("HOME", dir)
        .current_dir(dir)
        .args(["-V", &format!("SYS:{}", fixtures.display())])
        .args(options)
        .arg(fixtures.join("iconcalls"))
        .args(args)
        .output()
        .expect("failed to run the volamos binary");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("volamos-icons-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn assert_same(actual: &str, expected: &str) {
    for (i, (a, e)) in actual.lines().zip(expected.lines()).enumerate() {
        assert_eq!(a, e, "line {}", i + 1);
    }
    assert_eq!(actual.lines().count(), expected.lines().count());
}

/// A lock without its number: volamos makes fewer.
fn without_numbers(line: &str) -> String {
    let words = line.split(' ').map(|word| match word.strip_prefix("lock") {
        Some(number) if number.parse::<u32>().is_ok() => "lock",
        _ => word,
    });
    words.collect::<Vec<_>>().join(" ")
}

/// What volamos does on purpose where a real system printed `block`, a call and its
/// packets.
fn own(block: &[&str]) -> Vec<String> {
    let call = block[0];
    let mut lines: Vec<&str> = block.to_vec();
    // These lock what changed, to tell the Workbench.
    if call.starts_with("PutDiskObject") || call.starts_with("DeleteDiskObject") {
        let telling = ["LOCATE_OBJECT", "PARENT", "FREE_LOCK"];
        lines.retain(|line| !telling.iter().any(|name| line[2..].starts_with(name)));
    }
    // That goes to ENVARC: too.
    if call.starts_with("PutDefDiskObject")
        && let Some(at) = lines.iter().position(|line| line.contains("'ENVARC:"))
    {
        lines.truncate(at);
    }
    let first = if call == "PutDefDiskObject(icon): 0, IoErr 218" {
        // ENVARC: was not there.
        "PutDefDiskObject(icon): 1, IoErr 0"
    } else if call.contains("\"HTDEV:full\"") {
        // Not what really happened: it was not written.
        lines.retain(|line| !line.contains("SET_PROTECT"));
        "PutDiskObject(\"HTDEV:full\", icon): 0, IoErr 121"
    } else if call.contains("New(\"HTDEV:bad\")") || call.contains("New(\"HTDEV:damaged\")") {
        // No default in place of an icon that is damaged.
        lines.truncate(4);
        &format!("{}: 0, IoErr 0", &call[..call.rfind(": ").unwrap()])
    } else {
        call
    };
    lines[0] = first;
    let lines = lines
        .iter()
        .map(|line| line.replace("ENV:sys/", "ENV:Sys/"));
    lines.map(|line| without_numbers(&line)).collect()
}

#[test]
fn icons_take_the_packets_they_do_on_a_real_kickstart() {
    let dir = temp_dir("packets");
    let actual = run(&dir, &[], &[]);
    let actual: Vec<_> = actual.lines().map(without_numbers).collect();
    let real: Vec<_> = include_str!("iconcalls.txt").lines().collect();
    let blocks = real.chunk_by(|_, next| next.starts_with("  "));
    let expected: Vec<_> = blocks.flat_map(own).collect();
    assert_same(&actual.join("\n"), &expected.join("\n"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// The real machine had no `ENV:`.
fn on_a_volume() -> String {
    include_str!("iconcalls-on.txt").replace("yes, IoErr 218", "yes, IoErr 205")
}

#[test]
fn icons_on_a_disk_image_are_as_on_a_real_volume() {
    let dir = temp_dir("image");
    let image = dir.join("vol.adf");
    let options = FormatOptions::new(Variant::Ffs, BLOCKS, b"Vol");
    let blank = Mem(vec![0; BLOCKS as usize * 512]);
    let disk = Populator::new(blank, &options).unwrap().finish().unwrap();
    std::fs::write(&image, disk.0).unwrap();
    let mount = format!("{},rw,mount=TEST", image.display());
    assert_same(
        &run(&dir, &["-D", &mount], &["on", "TEST:"]),
        &on_a_volume(),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn icons_in_a_host_directory_are_as_on_a_real_volume() {
    let dir = temp_dir("host");
    let volume = dir.join("vol");
    std::fs::create_dir(&volume).unwrap();
    let option = format!("TEST:{}", volume.display());
    // Which would take a `.uaem` file for each.
    let expected = on_a_volume().replace("  protection 2", "  protection 0");
    assert_same(&run(&dir, &["-V", &option], &["on", "TEST:"]), &expected);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn read_item_and_rename_work_with_a_handlers_volume() {
    let dir = temp_dir("dos");
    // Real calls read a block at a time, and the packet for that sets IoErr().
    let expected =
        include_str!("iconcalls-dos.txt").replace("ReadItem: 1, IoErr 0", "ReadItem: 1, IoErr 77");
    assert_same(&run(&dir, &[], &["dos"]), &expected);
    let _ = std::fs::remove_dir_all(&dir);
}
