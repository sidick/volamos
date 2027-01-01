//! What the Shell does with the redirections of a command that does not run, with `Run`
//! and with a directory as a command (issue #802): `fixtures/sysmore` against what it
//! printed on a real Kickstart 3.2 (A1200 in Copperline; `sysmore.txt`). 3.1 printed the
//! same, but for a directory in quotes, which is an unknown command there.

use amiga_ffs::populate::Populator;
use amiga_ffs::{BlockSink, BlockSource, FormatOptions, Variant};
use std::path::PathBuf;
use std::process::{Command, Stdio};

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

/// One entry for each call: its name, and what was printed after it.
fn calls(text: &str) -> Vec<(String, String)> {
    let mut calls: Vec<(String, String)> = Vec::new();
    let mut name: Option<String> = None;
    for line in text.lines() {
        // A command of two lines is on two.
        if let Some(begun) = name.as_mut() {
            *begun += "\n";
            *begun += line;
        } else if line.starts_with('[') && !line.starts_with("[CLI ") {
            name = Some(line.to_string());
        } else {
            let (_, text) = calls.last_mut().expect("a call");
            *text += line;
            *text += "\n";
        }
        if name.as_ref().is_some_and(|name| name.ends_with(']')) {
            calls.push((name.take().unwrap(), String::new()));
        }
    }
    calls
}

#[test]
fn redirections_run_and_directories_are_as_on_a_real_kickstart() {
    compare("host", "RAM:", &[]);
}

/// With another volume for its `RAM:`, which is on a disk image.
#[test]
fn they_are_on_a_disk_image_too() {
    let image = std::env::temp_dir().join(format!("volamos-sysmore-{}.adf", std::process::id()));
    let opts = FormatOptions::new(Variant::Ffs, BLOCKS, b"DSK");
    let blank = Mem(vec![0; BLOCKS as usize * 512]);
    let disk = Populator::new(blank, &opts).unwrap().finish().unwrap();
    std::fs::write(&image, disk.0).unwrap();
    let mount = format!("{},rw,mount=DSK", image.display());
    compare("disk", "DSK:", &["-D", &mount]);
    let _ = std::fs::remove_file(&image);
}

/// Runs the fixture with `volume` for `RAM:`.
fn compare(tag: &str, volume: &str, options: &[&str]) {
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
    let dir = std::env::temp_dir().join(format!("volamos-sysmore-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("lines.txt"), "Echo from the file\n").unwrap();
    let mut program = std::fs::read(fixtures.join("sysmore")).unwrap();
    for at in 0..program.len() - 4 {
        if &program[at..at + 4] == b"RAM:" {
            program[at..at + 4].copy_from_slice(volume.as_bytes());
        }
    }
    std::fs::write(dir.join("sysmore"), program).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .env("HOME", &dir)
        .current_dir(&dir)
        .args(["-V", &format!("TEST:{}", dir.display())])
        .args(options)
        .arg(dir.join("sysmore"))
        .args(["TEST:sysmore", "TEST:lines.txt"])
        .stdin(Stdio::null())
        .output()
        .expect("failed to run the volamos binary");
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(output.status.code(), Some(0), "{output:?}");

    let actual = String::from_utf8(output.stdout)
        .unwrap()
        .replace(&format!("is in {volume}"), "is in Ram Disk:")
        .replace(volume, "RAM:")
        // The console is the output of this run, which is a pipe.
        .replace("output file", "output console");
    let real = include_str!("sysmore.txt")
        // A synchronous call has no Shell process of its own here, which would have the
        // number before.
        .replace("CLI 3", "CLI 2")
        .replace("output file", "output console");
    // The console of the real one did not get into the file: what is here only.
    let console = |call: &str| match call {
        "[Run * say a]"
        | "[Run >RAM:line * say a]"
        | "[Run <NIL: * say a]"
        | "[Run <# * say a]"
        | "[Run * say a <#]"
        | "[Run >RAM:line +\n* say a]"
        | "[Run >RAM:line <NIL: * say a]"
        | "[Run * say a <NIL:]"
        | "[Run * say a\n* say b]"
        | "[run * say a]" => "<a> from CLI 2\n",
        "[Run * say a>RAM:line]" => "<a>RAM:line> from CLI 2\n",
        "[Run * say a +\n* say b]" => "<a> from CLI 2\n<b> from CLI 2\n",
        "[Run * say \"a  b\"  c]" => "<a  b><c> from CLI 2\n",
        "[Run none]" | "[Run >RAM:line none]" | "[Execute: none]" => {
            "none: Unknown command\nnone failed returncode 10\n"
        }
        "[Run * ret 10]" | "[Run * ret 10 >RAM:line]" => "TEST:sysmore failed returncode 10\n",
        "[Run \"* say a\"]" => {
            "TEST:sysmore say a: Unknown command\nTEST:sysmore say a failed returncode 10\n"
        }
        "[Execute: * say hello]" => "<hello> from CLI 2\n",
        "[Execute: * ret 20]" => "TEST:sysmore failed returncode 20\n",
        _ => "",
    };
    let (actual, real) = (calls(&actual), calls(&real));
    for ((call, actual), (real_call, real)) in actual.iter().zip(&real) {
        assert_eq!(call, real_call);
        let mut real = format!("{}{real}", console(call));
        if call == "[Run * say a\n* say b]" {
            // Which of the two processes is first is not the same.
            real = real.replace("<<b> from CLI 2\n[CLI 2]\n>", "<[CLI 2]\n<b> from CLI 3\n>");
            real = real.replace("input console", "input NIL:");
        }
        if call == "[Execute: * say hello]" {
            // It keeps its caller's input here.
            real = real.replace("input NIL:", "input console");
        }
        assert_eq!(*actual, real, "{call}");
    }
    assert_eq!(actual.len(), real.len());
}
