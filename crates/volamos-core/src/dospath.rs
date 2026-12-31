//! `dos.library` pure path-string functions: `AddPart`/`FilePart`/
//! `PathPart`/`SplitName`. Unlike `Open`/`Lock`/`Examine` et al, these
//! never touch a `Vfs` or a handler -- they operate purely on the bytes
//! of the path strings passed in, per the RKRM
//! (`paths-and-filenames.md`): "This function does not interact with
//! file systems and does not check whether the paths passed in
//! correspond to accessible objects."
//!
//! Found missing while running the real Workbench 3.1.4 `C:/List`
//! binary: it calls `AddPart` to build each listed entry's full path
//! before it ever prints a directory entry.
//!
//! `SplitName` is a separate, iterator-style function ("mainly intended
//! to support handlers", per its own NDK autodoc) -- it splits a string
//! on an arbitrary caller-chosen separator byte rather than specifically
//! on `/`/`:`, one piece per call, so it doesn't share `AddPart`'s
//! device/parent-step semantics at all.

use crate::cpu::{Cpu, DataRegister};
use crate::dispatch::{DOS_LIBRARY_BASE, DispatchError, HandlerContext, LibraryTable};
use crate::dospattern::ERROR_LINE_TOO_LONG;
use crate::guestmem::read_c_string;
use crate::lvos::dos::DOS_LVOS;
use crate::memory::AddressSpace;

const DOSTRUE: u32 = 0xFFFF_FFFF;
const DOSFALSE: u32 = 0;

/// Core of `AddPart`: `filename` as seen from `dirname`, as Kickstart 3.1 and
/// 3.2 join them (`fixtures/pathparts`, on an A1200 under Copperline):
///
/// - One that begins with `:` is from the root of the volume that `dirname`
///   names, if it names one.
/// - One that names a volume of its own takes the place of `dirname`.
/// - Any other is appended, after a `/` unless `dirname` is empty or ends in `/`
///   or `:`. The slashes it begins with are appended like the rest, so
///   `"x/y"` and `"/f"` make `"x/y//f"`: the filesystem takes the parent.
///
/// Returns the joined path, or `None` if it wouldn't fit in `cap` bytes
/// (including the `NUL` terminator) -- the caller maps that to
/// [`ERROR_LINE_TOO_LONG`].
fn add_part(dirname: &[u8], filename: &[u8], cap: usize) -> Option<Vec<u8>> {
    let colon = |path: &[u8]| path.iter().position(|&b| b == b':');
    let mut path = match colon(filename) {
        Some(0) => dirname[..colon(dirname).unwrap_or(0)].to_vec(),
        Some(_) => Vec::new(),
        None => dirname.to_vec(),
    };
    if colon(filename).is_none() && !matches!(path.last(), None | Some(b'/' | b':')) {
        path.push(b'/');
    }
    path.extend_from_slice(filename);
    (path.len() < cap).then_some(path)
}

/// Core of `FilePart`: the byte offset (from `path`'s start) of the last
/// path component, which is what is after the last `/`, or without one after the
/// first `:`. So it is empty for a path that ends in one of them (measured, as
/// [`add_part`]).
fn file_part_offset(path: &[u8]) -> usize {
    let slash = path.iter().rposition(|&b| b == b'/');
    let separator = slash.or_else(|| path.iter().position(|&b| b == b':'));
    separator.map_or(0, |at| at + 1)
}

/// Core of `PathPart`: the byte offset of the end of the next-to-last
/// component -- i.e. where a `NUL` would need to go to leave just the
/// directory containing the last component. Per the NDK 3.2 autodoc, "the
/// only real difference between this and `FilePart()` is the handling of
/// '/'": a `/` before the last component is left out of the directory
/// (`"xxx:yyy/zzz/qqq"` gives the last `/`), but a `:` is kept
/// (`"xxx:yyy"` gives the first `y`, so the directory is `"xxx:"`), and
/// "if there is only one component, it returns a pointer to the beginning
/// of the string". A slash that names a parent directory, as it begins the path
/// or is after another or a `:`, is kept too (measured, as [`add_part`]).
fn path_part_offset(path: &[u8]) -> usize {
    match file_part_offset(path) {
        end if end >= 2 && path[end - 1] == b'/' && !matches!(path[end - 2], b'/' | b':') => {
            end - 1
        }
        end => end,
    }
}

/// `AddPart` (`D1` = `dirname` buffer, `D2` = `filename`, `D3` =
/// `dirname`'s capacity). `D0` = `DOSTRUE` on success (buffer
/// overwritten in place), `DOSFALSE` (+ `IoErr()` = [`ERROR_LINE_TOO_LONG`])
/// if it wouldn't fit.
fn add_part_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let dir_addr = ctx.cpu.data_register(DataRegister(1));
    let file_addr = ctx.cpu.data_register(DataRegister(2));
    let cap = ctx.cpu.data_register(DataRegister(3)) as usize;

    let dirname = read_c_string(ctx.mem, dir_addr);
    let filename = read_c_string(ctx.mem, file_addr);

    match add_part(&dirname, &filename, cap) {
        Some(joined) => {
            let mut a = dir_addr;
            for b in &joined {
                ctx.mem.write_u8(a, *b);
                a = a.wrapping_add(1);
            }
            ctx.mem.write_u8(a, 0);
            ctx.cpu.set_data_register(DataRegister(0), DOSTRUE);
        }
        None => {
            ctx.dos.set_io_err(ERROR_LINE_TOO_LONG);
            ctx.cpu.set_data_register(DataRegister(0), DOSFALSE);
        }
    }
    Ok(())
}

/// `FilePart` (`D1` = path). `D0` = pointer into the same string, at its
/// last component. Cannot fail.
fn file_part_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let path_addr = ctx.cpu.data_register(DataRegister(1));
    let path = read_c_string(ctx.mem, path_addr);
    let off = file_part_offset(&path);
    ctx.cpu
        .set_data_register(DataRegister(0), path_addr.wrapping_add(off as u32));
    Ok(())
}

/// `PathPart` (`D1` = path). `D0` = pointer into the same string, at the
/// end of the next-to-last component. Cannot fail.
fn path_part_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let path_addr = ctx.cpu.data_register(DataRegister(1));
    let path = read_c_string(ctx.mem, path_addr);
    let off = path_part_offset(&path);
    ctx.cpu
        .set_data_register(DataRegister(0), path_addr.wrapping_add(off as u32));
    Ok(())
}

/// Core of `SplitName`: splits `name[oldpos..]` at the next occurrence
/// of `separator` (searched for across the *whole* remainder, not just
/// within `size` bytes of it), copying up to `size - 1` bytes of that
/// piece into a `NUL`-terminated buffer (truncating if the piece itself
/// is longer than that -- the real autodoc's "if the separator is not
/// found within `size` characters" case: the *returned position* is
/// still based on the separator's real location, only the copied bytes
/// are capped). Returns the bytes to write (including the trailing
/// `NUL`) and the position to resume from next call, or `None` for that
/// position if no further separator exists (this was the last piece,
/// real `SplitName`'s `-1` case).
fn split_name(name: &[u8], separator: u8, oldpos: usize, size: usize) -> (Vec<u8>, Option<usize>) {
    let start = oldpos.min(name.len());
    let rest = &name[start..];
    let (piece, newpos) = match rest.iter().position(|&b| b == separator) {
        Some(rel) => (&rest[..rel], Some(start + rel + 1)),
        None => (rest, None),
    };
    let cap = size.saturating_sub(1);
    let mut buf = piece[..piece.len().min(cap)].to_vec();
    buf.push(0);
    (buf, newpos)
}

/// `SplitName` (`D1` = name, `D2` = separator byte, `D3` = buffer, `D4`
/// = `oldpos` (`WORD`), `D5` = buffer size). `D0` = the new position
/// (`WORD`) for the next call, or `-1` once the last piece has been
/// returned. Cannot fail.
fn split_name_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let name_addr = ctx.cpu.data_register(DataRegister(1));
    let separator = ctx.cpu.data_register(DataRegister(2)) as u8;
    let buf_addr = ctx.cpu.data_register(DataRegister(3));
    let oldpos = ctx.cpu.data_register(DataRegister(4)) as i32;
    let size = ctx.cpu.data_register(DataRegister(5)) as usize;

    let name = read_c_string(ctx.mem, name_addr);
    let (buf, newpos) = split_name(&name, separator, oldpos.max(0) as usize, size);

    let mut a = buf_addr;
    for &b in &buf {
        ctx.mem.write_u8(a, b);
        a = a.wrapping_add(1);
    }

    let result = newpos.map_or(-1, |p| p as i32);
    ctx.cpu.set_data_register(DataRegister(0), result as u32);
    Ok(())
}

/// Registers `AddPart`/`FilePart`/`PathPart`/`SplitName` onto
/// [`DOS_LIBRARY_BASE`], looked up by name through [`DOS_LVOS`]. Called
/// from [`crate::dispatch::Runtime::new`] alongside the other
/// `dos.library` registrations.
pub fn register_dospath_handlers<C: Cpu + 'static>(
    table: &mut LibraryTable<C>,
    mem: &mut C::Memory,
) {
    macro_rules! reg {
        ($name:literal, $handler:expr) => {
            table
                .register_by_name(
                    mem,
                    DOS_LIBRARY_BASE,
                    DOS_LVOS,
                    "dos.library",
                    $name,
                    $handler,
                )
                .unwrap_or_else(|e| panic!("{} should be in DOS_LVOS: {e}", $name));
        };
    }
    reg!("AddPart", add_part_handler::<C>);
    reg!("FilePart", file_part_handler::<C>);
    reg!("PathPart", path_part_handler::<C>);
    reg!("SplitName", split_name_handler::<C>);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{M68kCpu, TRAP_TABLE_END};
    use crate::dispatch::{Runtime, StartConfig};
    use crate::guestmem::write_c_string;
    use crate::memory::FlatMemory;

    // --- add_part: unit-level ---

    #[test]
    fn add_part_appends_with_a_slash_separator() {
        assert_eq!(
            add_part(b"SYS:work", b"foo.txt", 64).unwrap(),
            b"SYS:work/foo.txt"
        );
    }

    #[test]
    fn add_part_no_double_slash_after_a_trailing_slash() {
        assert_eq!(
            add_part(b"SYS:work/", b"foo.txt", 64).unwrap(),
            b"SYS:work/foo.txt"
        );
    }

    #[test]
    fn add_part_no_slash_needed_after_a_bare_device_colon() {
        assert_eq!(add_part(b"SYS:", b"foo.txt", 64).unwrap(), b"SYS:foo.txt");
    }

    #[test]
    fn add_part_empty_dirname_just_becomes_filename() {
        assert_eq!(add_part(b"", b"foo.txt", 64).unwrap(), b"foo.txt");
    }

    #[test]
    fn add_part_leading_colon_resets_to_device_root() {
        assert_eq!(
            add_part(b"SYS:work/sub", b":other", 64).unwrap(),
            b"SYS:other"
        );
        assert_eq!(add_part(b"work", b":other", 64).unwrap(), b":other");
    }

    #[test]
    fn add_part_leaves_parent_steps_to_the_filesystem() {
        assert_eq!(
            add_part(b"SYS:work/sub", b"/foo.txt", 64).unwrap(),
            b"SYS:work/sub//foo.txt"
        );
        assert_eq!(add_part(b"SYS:", b"/foo.txt", 64).unwrap(), b"SYS:/foo.txt");
    }

    #[test]
    fn add_part_takes_a_path_with_a_volume_alone() {
        assert_eq!(
            add_part(b"SYS:work", b"RAM:foo.txt", 64).unwrap(),
            b"RAM:foo.txt"
        );
    }

    #[test]
    fn add_part_too_long_reports_none() {
        assert!(add_part(b"SYS:work", b"foo.txt", 10).is_none());
    }

    // --- file_part / path_part: unit-level ---

    #[test]
    fn file_part_offset_finds_the_last_component() {
        assert_eq!(file_part_offset(b"SYS:work/foo.txt"), 9);
        assert_eq!(file_part_offset(b"foo.txt"), 0);
        assert_eq!(file_part_offset(b"SYS:"), 4);
    }

    #[test]
    fn a_path_that_ends_in_a_slash_has_an_empty_last_part() {
        assert_eq!(file_part_offset(b"SYS:work/"), 9);
        assert_eq!(path_part_offset(b"SYS:work/"), 8);
        assert_eq!(file_part_offset(b"SYS:work//"), 10);
        assert_eq!(path_part_offset(b"SYS:work//"), 10);
    }

    #[test]
    fn path_part_offset_points_just_before_the_last_components_separator() {
        assert_eq!(path_part_offset(b"SYS:work/foo.txt"), 8); // just after "work"
        assert_eq!(path_part_offset(b"W:dir/test.db"), 5);
        assert_eq!(path_part_offset(b"dir/test.db"), 3);
    }

    /// The offsets real Kickstart 3.1 gives: the directory of a file in a
    /// volume's root is `"W:"`, not `"W"`.
    #[test]
    fn path_part_offset_keeps_the_colon_of_a_device_name() {
        assert_eq!(path_part_offset(b"W:test.db"), 2);
        assert_eq!(path_part_offset(b"W:"), 2);
        assert_eq!(path_part_offset(b"RAM:x"), 4);
    }

    #[test]
    fn path_part_offset_of_a_single_component_is_the_start_of_the_string() {
        assert_eq!(path_part_offset(b"test.db"), 0);
        assert_eq!(path_part_offset(b""), 0);
    }

    #[test]
    fn path_part_offset_keeps_a_leading_slash() {
        assert_eq!(path_part_offset(b"/test.db"), 1);
        assert_eq!(path_part_offset(b"//test.db"), 2);
        assert_eq!(path_part_offset(b"/dir/test.db"), 4);
    }

    // --- split_name: unit-level ---

    #[test]
    fn split_name_first_piece_and_resumable_position() {
        let (buf, newpos) = split_name(b"a/b/c", b'/', 0, 64);
        assert_eq!(buf, b"a\0");
        assert_eq!(newpos, Some(2));
    }

    #[test]
    fn split_name_resuming_from_a_previous_position() {
        let (buf, newpos) = split_name(b"a/b/c", b'/', 2, 64);
        assert_eq!(buf, b"b\0");
        assert_eq!(newpos, Some(4));
    }

    #[test]
    fn split_name_last_piece_reports_no_further_position() {
        let (buf, newpos) = split_name(b"a/b/c", b'/', 4, 64);
        assert_eq!(buf, b"c\0");
        assert_eq!(newpos, None);
    }

    #[test]
    fn split_name_no_separator_at_all_is_the_whole_remainder() {
        let (buf, newpos) = split_name(b"onepiece", b'/', 0, 64);
        assert_eq!(buf, b"onepiece\0");
        assert_eq!(newpos, None);
    }

    #[test]
    fn split_name_truncates_a_too_long_piece_but_still_reports_the_real_separator_position() {
        // The piece "abcdef" is longer than size-1 (3) bytes, so the
        // copy is truncated -- but newpos must still be based on where
        // the separator *actually* is, not where truncation stopped.
        let (buf, newpos) = split_name(b"abcdef/g", b'/', 0, 4);
        assert_eq!(buf, b"abc\0");
        assert_eq!(newpos, Some(7));
    }

    #[test]
    fn split_name_oldpos_past_the_end_is_an_empty_last_piece() {
        let (buf, newpos) = split_name(b"a/b", b'/', 10, 64);
        assert_eq!(buf, b"\0");
        assert_eq!(newpos, None);
    }

    // --- End-to-end: real A-line trap dispatch ---

    fn load_words(mem: &mut FlatMemory, addr: u32, words: &[u16]) {
        let mut offset = addr;
        for &w in words {
            mem.write_u16(offset, w);
            offset += 2;
        }
    }

    fn move_imm_to_d(n: u16) -> u16 {
        0x203C | (n << 9)
    }

    fn jsr_disp16(an: u16) -> u16 {
        0x4EA8 | an
    }

    const RTS: u16 = 0x4E75;

    fn push_move_imm_to_d(words: &mut Vec<u16>, dn: u16, imm: u32) -> usize {
        let idx = words.len();
        words.push(move_imm_to_d(dn));
        words.push((imm >> 16) as u16);
        words.push(imm as u16);
        idx
    }

    fn push_jsr(words: &mut Vec<u16>, an: u16, disp: i32) {
        words.push(jsr_disp16(an));
        words.push(disp as u16);
    }

    fn patch_imm32(words: &mut [u16], idx: usize, value: u32) {
        words[idx + 1] = (value >> 16) as u16;
        words[idx + 2] = value as u16;
    }

    #[test]
    fn end_to_end_add_part_joins_in_place_via_trap_dispatch() {
        let mut words = Vec::new();
        let dir_idx = push_move_imm_to_d(&mut words, 1, 0); // D1 = dirname buffer (patched)
        let file_idx = push_move_imm_to_d(&mut words, 2, 0); // D2 = filename (patched)
        push_move_imm_to_d(&mut words, 3, 64); // D3 = capacity
        push_jsr(&mut words, 6, -882); // AddPart(a6): D0 = DOSTRUE/DOSFALSE
        words.push(RTS);

        let dir_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        let file_addr = dir_addr + 64; // room for the in-place-grown buffer
        patch_imm32(&mut words, dir_idx, dir_addr);
        patch_imm32(&mut words, file_idx, file_addr);

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        write_c_string(&mut mem, dir_addr, b"SYS:work");
        write_c_string(&mut mem, file_addr, b"foo.txt");

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: file_addr + 0x40,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );

        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, DOSTRUE as i32);
        assert_eq!(read_c_string(rt.memory(), dir_addr), b"SYS:work/foo.txt");
    }

    #[test]
    fn end_to_end_file_part_returns_pointer_into_the_same_string() {
        let mut words = Vec::new();
        let path_idx = push_move_imm_to_d(&mut words, 1, 0); // D1 = path (patched)
        push_jsr(&mut words, 6, -870); // FilePart(a6): D0 = pointer
        words.push(RTS);

        let path_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        patch_imm32(&mut words, path_idx, path_addr);

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        write_c_string(&mut mem, path_addr, b"SYS:work/foo.txt");

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: path_addr + 0x40,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );

        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, (path_addr + 9) as i32);
        assert_eq!(read_c_string(rt.memory(), code as u32), b"foo.txt");
    }

    #[test]
    fn end_to_end_split_name_via_trap_dispatch() {
        let mut words = Vec::new();
        let name_idx = push_move_imm_to_d(&mut words, 1, 0); // D1 = name (patched)
        push_move_imm_to_d(&mut words, 2, b'/' as u32); // D2 = separator
        let buf_idx = push_move_imm_to_d(&mut words, 3, 0); // D3 = buffer (patched)
        push_move_imm_to_d(&mut words, 4, 0); // D4 = oldpos
        push_move_imm_to_d(&mut words, 5, 64); // D5 = buffer size
        push_jsr(&mut words, 6, -414); // SplitName(a6): D0 = newpos
        words.push(RTS);

        let name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        let buf_addr = name_addr + 16;
        patch_imm32(&mut words, name_idx, name_addr);
        patch_imm32(&mut words, buf_idx, buf_addr);

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        write_c_string(&mut mem, name_addr, b"a/b/c");

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: buf_addr + 0x40,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );

        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 2);
        assert_eq!(read_c_string(rt.memory(), buf_addr), b"a");
    }
}
