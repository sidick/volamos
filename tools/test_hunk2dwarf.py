#!/usr/bin/env python3
"""Tests for hunk2dwarf.py (issue #493), run with
`python3 tools/test_hunk2dwarf.py` (as CI does).

The committed `fixtures/linetest` (a real PhxAss `LINEDEBUG` build) is the
input; the generated line program is decoded here by a small, separate
decoder for exactly the opcodes the tool emits.
"""

import contextlib
import io
import os
import struct
import sys
import tempfile
import unittest
import unittest.mock

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import hunk2dwarf as h  # noqa: E402
import sasc_src6 as src6  # noqa: E402
import sasc_src6_data as src6_data  # noqa: E402

FIXTURE = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "fixtures", "linetest")


def read_uleb(data, at):
    value = shift = 0
    while True:
        byte = data[at]
        at += 1
        value |= (byte & 0x7F) << shift
        shift += 7
        if not byte & 0x80:
            return value, at


def read_sleb(data, at):
    value = shift = 0
    while True:
        byte = data[at]
        at += 1
        value |= (byte & 0x7F) << shift
        shift += 7
        if not byte & 0x80:
            if byte & 0x40:
                value -= 1 << shift
            return value, at


def decode_line_program(blob):
    """`(file index, line, address)` rows of a DWARF 2 line program as
    `hunk2dwarf.line_program` writes it, plus the file names."""
    (length,) = struct.unpack_from(">I", blob, 0)
    version, header_length = struct.unpack_from(">HI", blob, 4)
    assert version == 2 and 4 + length == len(blob)
    assert blob[10:14] == bytes([1, 1, 251, 14])  # min inst, is_stmt, line base -5, range
    assert blob[14] == 10  # opcode base
    at = 15 + 9  # past the opcode base and the nine standard opcode lengths
    assert blob[at] == 0  # no include directories
    at += 1
    files = []
    while blob[at]:
        end = blob.index(b"\0", at)
        files.append(blob[at:end].decode())
        at = end + 1
        for _ in range(3):
            _, at = read_uleb(blob, at)
    at += 1
    rows, address, line, file_index = [], 0, 1, 1
    while at < len(blob):
        op = blob[at]
        at += 1
        if op == 0:
            size, at = read_uleb(blob, at)
            sub = blob[at]
            if sub == 2:
                (address,) = struct.unpack_from(">I", blob, at + 1)
            at += size
            if sub == 1:
                break
        elif op == 1:
            rows.append((file_index, line, address))
        elif op == 2:
            delta, at = read_uleb(blob, at)
            address += delta
        elif op == 3:
            delta, at = read_sleb(blob, at)
            line += delta
        elif op == 4:
            file_index, at = read_uleb(blob, at)
        else:
            raise AssertionError(f"unexpected opcode {op}")
    return files, rows


def long(*values):
    return b"".join(struct.pack(">I", v) for v in values)


def padded(text):
    data = text.encode()
    return data + b"\0" * (-len(data) % 4)


def hunk_file(symbols, lines, code=b"\x4e\x75" * 16, src6_payload=None):
    """A one-hunk executable with `(name, offset)` symbols and
    `(line, offset)` pairs for `dbg.c`."""
    blob = long(h.HUNK_HEADER, 0, 1, 0, 0, len(code) // 4)
    blob += long(h.HUNK_CODE, len(code) // 4) + code
    if symbols:
        blob += long(h.HUNK_SYMBOL)
        for name, offset in symbols:
            blob += long(len(padded(name)) // 4) + padded(name) + long(offset)
        blob += long(0)
    name = padded("WORK:dbg.c")
    payload = long(0) + b"LINE" + long(len(name) // 4) + name
    for line, offset in lines:
        payload += long(line, offset)
    blob += long(h.HUNK_DEBUG, len(payload) // 4) + payload
    if src6_payload is not None:
        blob += long(h.HUNK_DEBUG, len(src6_payload) // 4) + src6_payload
    return blob + long(h.HUNK_END)


LAST_ELF = None  # the bytes of the ELF the last run_tool call wrote


def elf_functions(elf):
    """`{name: (value, size)}` from an ELF's .symtab, as hunk2dwarf writes it."""
    (shoff,) = struct.unpack_from(">I", elf, 32)
    shnum = struct.unpack_from(">H", elf, 48)[0]
    headers = [struct.unpack_from(">10I", elf, shoff + 40 * i) for i in range(shnum)]
    symtab, strtab = headers[5], headers[6]
    result = {}
    for i in range(1, symtab[5] // 16):
        name, value, size, *_ = struct.unpack_from(">IIIBBH", elf, symtab[4] + 16 * i)
        start = strtab[4] + name
        result[elf[start : elf.index(b"\0", start)].decode()] = (value, size)
    return result


def run_tool(blob, *extra):
    """Runs `main()` on `blob`; returns (exit code or None, stdout, the
    ELF's path, its .gdb script text or None)."""
    with tempfile.TemporaryDirectory() as tmp:
        src = os.path.join(tmp, "dbg prog")  # a space, as in a macOS path
        out = os.path.join(tmp, "out dir.elf")
        with open(src, "wb") as f:
            f.write(blob)
        argv = ["hunk2dwarf", src, "-o", out, *extra]
        stdout, code = io.StringIO(), None
        with contextlib.redirect_stdout(stdout), unittest.mock.patch.object(sys, "argv", argv):
            try:
                h.main()
            except SystemExit as e:
                code = e.code
        script = None
        if os.path.exists(out + ".gdb"):
            with open(out + ".gdb") as f:
                script = f.read()
        global LAST_ELF
        LAST_ELF = None
        if os.path.exists(out):
            with open(out, "rb") as f:
                LAST_ELF = f.read()
        return code, stdout.getvalue(), out, script


class Hunk2Dwarf(unittest.TestCase):
    def setUp(self):
        with open(FIXTURE, "rb") as f:
            self.hunks = h.parse_hunks(f.read())

    def test_reads_the_line_blocks_of_a_real_phxass_build(self):
        # The pairs as PhxAss wrote them: not in offset order in the data hunk.
        self.assertEqual(
            self.hunks[0].lines,
            [("work:linetest.s", 20, 0), ("work:linetest.s", 25, 6),
             ("work:linetest.s", 30, 10), ("work:linetest.s", 31, 12)],
        )
        self.assertEqual(self.hunks[1].lines[0], ("work:linetest.s", 33, 14))
        self.assertEqual(self.hunks[0].size, 16)

    def test_the_line_program_gives_back_every_entry_in_address_order(self):
        code = self.hunks[0]
        blob = h.line_program(code.lines, code.size, [("WORK:", "/src")])
        files, rows = decode_line_program(blob)
        self.assertEqual(files, ["/src/linetest.s"])
        self.assertEqual(rows, [(1, 20, 0), (1, 25, 6), (1, 30, 10), (1, 31, 12)])

    def test_several_source_files_and_backwards_lines_round_trip(self):
        entries = [("a.c", 10, 0), ("b.h", 3, 4), ("a.c", 7, 8), ("a.c", 7, 12), ("b.h", 3000, 40)]
        files, rows = decode_line_program(h.line_program(entries, 64, []))
        self.assertEqual(files, ["a.c", "b.h"])
        self.assertEqual(rows, [(1, 10, 0), (2, 3, 4), (1, 7, 8), (1, 7, 12), (2, 3000, 40)])

    def test_the_elf_has_the_sections_and_symbols_gdb_needs(self):
        code = self.hunks[0]
        functions = [("start", 0, 8), ("main", 8, 16)]
        line = h.line_program(code.lines, code.size, [])
        abbrev, info = h.debug_info("linetest.s", ".", code.size, functions)
        elf = h.write_elf(code.data, functions, line, abbrev, info)
        self.assertEqual(elf[:4], b"\x7fELF")
        self.assertEqual(elf[4:6], bytes([1, 2]), "32-bit, big-endian")
        etype, machine = struct.unpack_from(">HH", elf, 16)
        self.assertEqual((etype, machine), (2, 4), "ET_EXEC for EM_68K")
        (shoff,) = struct.unpack_from(">I", elf, 32)
        shnum, shstrndx = struct.unpack_from(">HH", elf, 48)
        headers = [struct.unpack_from(">10I", elf, shoff + 40 * i) for i in range(shnum)]
        strings = elf[headers[shstrndx][4] : headers[shstrndx][4] + headers[shstrndx][5]]
        names = [strings[hd[0] : strings.index(b"\0", hd[0])].decode() for hd in headers]
        self.assertEqual(
            names, ["", ".text", ".debug_abbrev", ".debug_info", ".debug_line", ".symtab", ".strtab", ".shstrtab"]
        )
        text = headers[1]
        self.assertEqual(elf[text[4] : text[4] + text[5]], code.data)
        got = elf_functions(elf)
        self.assertEqual(got, {"start": (0, 8), "main": (8, 8)})

    def test_map_turns_an_amiga_volume_into_a_host_directory(self):
        self.assertEqual(h.map_path("WORK:x/a.c", [("work:", "/h")]), "/h/x/a.c")
        self.assertEqual(h.map_path("SYS:a.c", [("work:", "/h")]), "SYS:a.c")

    def test_the_script_anchors_on_main_and_quotes_the_path(self):
        # SAS/C names `main` `_main`; gdb strips the underscore from the
        # hunk file's symbols, and so does the converter, so they agree.
        blob = hunk_file([("___startup", 0), ("_main", 8)], [(2, 0), (3, 8)])
        code, out, elf, script = run_tool(blob)
        self.assertIsNone(code)
        self.assertIn("set $hunk2dwarf_text = (unsigned long)&'main' - 8", script)
        self.assertIn(f'add-symbol-file "{elf}" $hunk2dwarf_text', script)
        self.assertIn("2 functions", out)

    def test_keep_underscore_keeps_the_symbol_names(self):
        blob = hunk_file([("_main", 8)], [(2, 8)])
        _, _, _, script = run_tool(blob, "--keep-underscore")
        self.assertIn("&'_main' - 8", script)

    def test_a_program_with_no_main_is_anchored_on_its_first_symbol(self):
        _, _, _, script = run_tool(hunk_file([("start", 4), ("other", 12)], [(1, 4)]))
        self.assertIn("&'start' - 4", script)

    def test_with_no_symbols_the_elf_is_written_and_the_manual_command_said(self):
        code, out, elf, script = run_tool(hunk_file([], [(1, 0), (2, 4)]))
        self.assertIsNone(code)
        self.assertIsNone(script, "nothing to anchor a script on")
        self.assertIn("add-symbol-file", out)

    def test_labels_at_one_address_all_get_the_whole_size(self):
        blob = hunk_file([("a", 0), ("b", 0), ("c", 16)], [(1, 0)])
        code, _, _, _ = run_tool(blob)
        self.assertIsNone(code)
        self.assertEqual(elf_functions(LAST_ELF), {"a": (0, 16), "b": (0, 16), "c": (16, 16)})

    def test_no_debug_data_and_bad_input_are_clear_errors(self):
        code, _, _, _ = run_tool(hunk_file([("main", 0)], []))
        self.assertIn("no LINE debug data", str(code))
        code, _, _, _ = run_tool(b"\x7fELF" + bytes(64))
        self.assertIn("not a hunk executable", str(code))
        code, _, _, _ = run_tool(hunk_file([("main", 0)], [(1, 0)])[:30])
        self.assertIn("truncated", str(code))

    def test_the_dummy_top_byte_of_a_line_or_offset_is_not_part_of_the_number(self):
        name = padded("WORK:dbg.c")
        payload = long(0x100) + b"LINE" + long(len(name) // 4) + name
        payload += long(0xAB00000B, 0xCD000004) + long(0x0000000C, 0x00000008)
        self.assertEqual(
            h.parse_line_block(payload),
            [("WORK:dbg.c", 0x0B, 0x104), ("WORK:dbg.c", 0x0C, 0x108)],
        )

    def test_map_needs_volume_colon_equals_dir(self):
        with contextlib.redirect_stderr(io.StringIO()):
            code, _, _, _ = run_tool(hunk_file([("main", 0)], [(1, 0)]), "--map", "WORK=/x")
        self.assertEqual(code, 2)

    def test_entries_past_the_code_are_dropped(self):
        blob = hunk_file([("main", 0)], [(1, 0), (2, 8), (9, 9999)])
        _, out, _, _ = run_tool(blob)
        self.assertIn("2 line entries", out)

    def test_map_drops_a_leading_slash_instead_of_replacing_the_directory(self):
        self.assertEqual(h.map_path("WORK:/a.c", [("WORK:", "/h")]), "/h/a.c")

    # --- SRC6: named static functions, variables, frame information ---

    # `two` (22 bytes: a stack check, `moveml d6-d7,-(sp)`, filler) then `main`.
    D_CODE = (
        bytes.fromhex("bfec02006500060a")  # cmp.l 512(a4),sp ; bcs.w
        + bytes.fromhex("48e70300")  # movem.l d6-d7,-(sp)
        + bytes.fromhex("4e71") * 4 + bytes.fromhex("4e75")  # nop x4 ; rts
        + bytes.fromhex("4e71") * 10 + bytes.fromhex("4e75")  # main: nops ; rts
    )

    def test_prologue_finds_the_register_push_and_a_frame_link(self):
        push_only = h.prologue(self.D_CODE, 0, 22)
        self.assertEqual(push_only, (None, (12, [6, 7])))
        linked = bytes.fromhex("4e55ffbc48e70100") + bytes(8)  # link a5,#-68 ; movem.l d7,-(sp)
        self.assertEqual(h.prologue(linked, 0, 16), ((4, 68), (8, [7])))
        self.assertEqual(h.prologue(bytes.fromhex("4e75") * 8, 0, 16), (None, None), "a leaf with nothing")

    def test_frame_instructions_describe_where_the_registers_went(self):
        fn = h.Fn("two", 0, 22)
        # advance 12 bytes, CFA = sp+12, d6 at CFA-12 and d7 at CFA-8.
        self.assertEqual(h.frame_instructions(self.D_CODE, fn), bytes([0x46, 0x0E, 12, 0x86, 3, 0x87, 2]))
        linked = bytes.fromhex("4e55ffbc48e70100") + bytes(8)
        # link: CFA = a5+8 with a5 at CFA-8; then d7 at CFA-8-68-4.
        self.assertEqual(
            h.frame_instructions(linked, h.Fn("f", 0, 16)),
            bytes([0x42, 0x0C, 13, 8, 0x8D, 2, 0x42, 0x87, 20]),
        )
        self.assertEqual(h.frame_instructions(bytes.fromhex("4e75") * 8, h.Fn("leaf", 0, 16)), b"")

    def test_the_debug_info_is_well_formed_and_its_type_references_resolve(self):
        n = src6.Var("n", ("int", 4, "signed"), 7, None)
        p = src6.Var("p", ("*", ("char", 1, "signed_char")), None, -8)
        fns = [h.Fn("plain", 0, 4), h.Fn("two", 4, 20, [n], [p])]
        abbrev, info = h.debug_info("a.c", ".", 20, fns)
        (length,) = struct.unpack_from(">I", info, 0)
        self.assertEqual(length + 4, len(info))
        at = 11  # past the unit header
        _, at = read_uleb(info, at)  # the compile unit's abbreviation
        at = info.index(b"\0", at) + 1  # producer
        at += 1  # language
        at = info.index(b"\0", at) + 1  # name
        at = info.index(b"\0", at) + 1  # comp_dir
        at += 12  # low, high, stmt_list
        types, refs, names = set(), [], []
        depth = 0
        while at < len(info):
            offset = at
            code, at = read_uleb(info, at)
            if code == 0:
                if depth == 0:
                    break
                depth -= 1
            elif code in (2, 3):  # subprogram
                end = info.index(b"\0", at)
                names.append(info[at:end].decode())
                at = end + 1 + 8 + (1 if code == 2 else 0)
                depth += code == 3
            elif code in (4, 5):  # variable, parameter
                end = info.index(b"\0", at)
                names.append(info[at:end].decode())
                (ref,) = struct.unpack_from(">I", info, end + 1)
                refs.append(ref)
                at = end + 5 + 1 + info[end + 5]
            elif code == 6:  # base type
                types.add(offset)
                at += 2
                at = info.index(b"\0", at) + 1
            elif code == 7:  # pointer type
                types.add(offset)
                (ref,) = struct.unpack_from(">I", info, at + 1)
                refs.append(ref)
                at += 5
            else:
                self.fail(f"unexpected abbreviation {code} at {offset}")
        self.assertEqual(names, ["plain", "two", "n", "p"])
        self.assertEqual(len(types), 3, "int, char and a pointer to char")
        self.assertTrue(all(ref in types for ref in refs), f"{refs} not in {types}")

    def test_a_static_function_gets_its_own_entry_and_the_script_anchors_on_main(self):
        # A linked hunk: the module's code is at 0x20 (the payload's base word),
        # after 0x20 bytes of startup code with one symbol.
        code = bytes.fromhex("4e75") * 16 + self.D_CODE
        payload = bytearray(src6_data.D)
        payload[0:4] = struct.pack(">I", 0x20)
        blob = hunk_file([("_start", 0), ("_main", 0x20 + 0x16)], [(3, 0x20)], code, bytes(payload))
        c, out, elf, script = run_tool(blob)
        self.assertIsNone(c)
        self.assertEqual(elf_functions(LAST_ELF), {"start": (0, 0x20), "two": (0x20, 0x16), "main": (0x36, 0x16)})
        self.assertIn("&'main' - 54", script)
        self.assertIn("1 variables from 1 SRC6 module", out)
        self.assertIn(b".debug_frame", LAST_ELF)

    def test_leb128(self):
        self.assertEqual(h.uleb(0), b"\0")
        self.assertEqual(h.uleb(624485), bytes([0xE5, 0x8E, 0x26]))
        self.assertEqual(h.sleb(-123456), bytes([0xC0, 0xBB, 0x78]))
        self.assertEqual(h.sleb(2), b"\x02")

    def test_a_file_that_is_not_a_hunk_executable_is_refused(self):
        with self.assertRaises(ValueError):
            h.parse_hunks(b"\x7fELF" + bytes(64))


if __name__ == "__main__":
    unittest.main()
