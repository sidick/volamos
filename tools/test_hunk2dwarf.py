#!/usr/bin/env python3
"""Tests for hunk2dwarf.py (issue #493), run with
`python3 -m unittest discover -s tools -p 'test_hunk2dwarf.py'`.

The committed `fixtures/linetest` (a real PhxAss `LINEDEBUG` build) is the
input; the generated line program is decoded here by a small, separate
decoder for exactly the opcodes the tool emits.
"""

import os
import struct
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import hunk2dwarf as h  # noqa: E402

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
        symtab, strtab = headers[5], headers[6]
        syms = [struct.unpack_from(">IIIBBH", elf, symtab[4] + 16 * i) for i in range(symtab[5] // 16)]
        got = {elf[strtab[4] + s[0] : strtab[4] + elf[strtab[4] + s[0] :].index(b"\0") + s[0]].decode(): (s[1], s[2]) for s in syms[1:]}
        self.assertEqual(got, {"start": (0, 8), "main": (8, 8)})

    def test_map_turns_an_amiga_volume_into_a_host_directory(self):
        self.assertEqual(h.map_path("WORK:x/a.c", [("work:", "/h")]), "/h/x/a.c")
        self.assertEqual(h.map_path("SYS:a.c", [("work:", "/h")]), "SYS:a.c")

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
