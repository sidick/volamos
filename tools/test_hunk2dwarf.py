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


FORM_SIZES = {0x01: 4, 0x0B: 1, 0x06: 4, 0x0C: 1, 0x13: 4}  # addr, data1, data4, flag, ref4


def parse_abbrevs(blob):
    """`{code: (tag, has_children, [(attribute, form)])}`."""
    table, at = {}, 0
    while at < len(blob):
        code, at = read_uleb(blob, at)
        if code == 0:
            break
        tag, at = read_uleb(blob, at)
        children = blob[at]
        at += 1
        attrs = []
        while True:
            attr, at = read_uleb(blob, at)
            form, at = read_uleb(blob, at)
            if attr == 0 and form == 0:
                break
            attrs.append((attr, form))
        table[code] = (tag, bool(children), attrs)
    return table


def parse_dies(abbrev, info):
    """The DIE tree of a one-unit `.debug_info`: `[(offset, tag, {attribute: value}, [children])]`.
    Every offset is counted from the start of the unit header."""
    abbrevs = parse_abbrevs(abbrev)
    (length,) = struct.unpack_from(">I", info, 0)
    assert length + 4 == len(info), "the unit length"
    at = 11

    def read_siblings():
        nonlocal at
        out = []
        while at < len(info):
            offset = at
            code, at = read_uleb(info, at)
            if code == 0:
                return out
            tag, has_children, attrs = abbrevs[code]
            values = {}
            for attr, form in attrs:
                if form == 0x08:  # string
                    end = info.index(b"\0", at)
                    values[attr] = info[at:end].decode()
                    at = end + 1
                elif form == 0x0A:  # block1
                    values[attr] = info[at + 1 : at + 1 + info[at]]
                    at += 1 + info[at]
                else:
                    size = FORM_SIZES[form]
                    values[attr] = int.from_bytes(info[at : at + size], "big")
                    at += size
            out.append((offset, tag, values, read_siblings() if has_children else []))
        return out

    return read_siblings()


def walk(dies):
    for die in dies:
        yield die
        yield from walk(die[3])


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
        self.assertIn("set $hunk2dwarf_text = (unsigned long)&main - 8", script)
        self.assertIn(f'add-symbol-file "{elf}" $hunk2dwarf_text', script)
        self.assertIn("2 functions", out)

    def test_keep_underscore_keeps_the_symbol_names(self):
        blob = hunk_file([("_main", 8)], [(2, 8)])
        _, _, _, script = run_tool(blob, "--keep-underscore")
        self.assertIn("&_main - 8", script)

    def test_a_program_with_no_main_is_anchored_on_its_first_symbol(self):
        _, _, _, script = run_tool(hunk_file([("start", 4), ("other", 12)], [(1, 4)]))
        self.assertIn("&start - 4", script)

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

    # `two` (22 bytes: a stack check, `move.l d7,-(sp)`, filler) then `main`.
    D_CODE = (
        bytes.fromhex("bfec02006500060a")  # cmp.l 512(a4),sp ; bcs.w
        + bytes.fromhex("2f07")  # move.l d7,-(sp)
        + bytes.fromhex("4e71") * 5 + bytes.fromhex("4e75")  # nop x5 ; rts
        + bytes.fromhex("4e71") * 10 + bytes.fromhex("4e75")  # main: nops ; rts
    )

    def test_stack_change_recognises_what_a_prologue_uses_and_nothing_else(self):
        def change(hexcode):
            return h.stack_change(bytes.fromhex(hexcode) + bytes(4), 0)

        self.assertEqual(change("48e70300"), (8, 4), "movem.l d6-d7,-(sp)")
        self.assertEqual(change("48e70700"), (12, 4), "movem.l d5-d7,-(sp)")
        self.assertEqual(change("2f07"), (4, 2), "move.l d7,-(sp)")
        self.assertEqual(change("514f"), (8, 2), "subq.w #8,sp")
        self.assertEqual(change("594f"), (4, 2), "subq.w #4,sp")
        self.assertEqual(change("9efc0044"), (68, 4), "suba.w #68,sp")
        self.assertEqual(change("4feffff4"), (12, 4), "lea -12(sp),sp")
        self.assertIsNone(change("4fef000c"), "lea 12(sp),sp pops")
        self.assertIsNone(change("4e75"), "rts")
        self.assertIsNone(change("584f"), "addq.w #4,sp pops")

    def test_prologue_end_stops_when_the_adjustments_come_to_the_frame_size(self):
        # subq #8,sp ; movem.l d6-d7,-(sp) ; then an argument push that looks
        # just like a register save, which must not count.
        code = bytes.fromhex("514f48e703002f07") + bytes(8)
        self.assertEqual(h.prologue_end(code, 0, 16, 16), 6)
        self.assertEqual(h.prologue_end(code, 0, 16, 20), 8, "the push is counted if the frame says so")
        self.assertIsNone(h.prologue_end(code, 0, 16, 5), "overshoots: not this shape")
        self.assertIsNone(h.prologue_end(bytes.fromhex("4e75") * 8, 0, 16, 4), "nothing to add up")

    def test_frame_instructions_describe_where_the_registers_went(self):
        fn = h.Fn("two", 0, 22, frame=4, saved=[7])
        # advance 10 bytes, CFA = sp+8, d7 at CFA-8.
        self.assertEqual(h.frame_instructions(self.D_CODE, fn), bytes([0x45, 0x0E, 8, 0x87, 2]))
        # Two registers and eight bytes of locals: CFA = sp+20, d6 at CFA-20, d7 at CFA-16.
        two_regs = bytes.fromhex("514f48e70300") + bytes(8)
        self.assertEqual(
            h.frame_instructions(two_regs, h.Fn("f", 0, 14, frame=16, saved=[6, 7])),
            bytes([0x43, 0x0E, 20, 0x86, 5, 0x87, 4]),
        )
        self.assertEqual(h.frame_instructions(self.D_CODE, h.Fn("leaf", 0, 22)), b"", "no frame, nothing to say")
        self.assertEqual(h.frame_instructions(self.D_CODE, h.Fn("odd", 0, 22, frame=4000)), b"", "doesn't add up")

    def test_a_call_with_pushed_arguments_lowers_the_cfa_until_they_are_popped(self):
        code = (
            bytes.fromhex("bfec02006500060a")  # stack check
            + bytes.fromhex("2f07")  # 8: move.l d7,-(sp)  (the saved register)
            + bytes.fromhex("2f06")  # 10: move.l d6,-(sp)  (an argument)
            + bytes.fromhex("61000010")  # 12: bsr.w
            + bytes.fromhex("4e71")  # 16: something between the call and the pop
            + bytes.fromhex("584f")  # 18: addq.w #4,sp
            + bytes.fromhex("4e75")  # 20: rts
        )
        fn = h.Fn("f", 0, 22, frame=4, saved=[7])
        self.assertEqual(
            h.frame_instructions(code, fn),
            bytes([0x45, 0x0E, 8, 0x87, 2,  # prologue: CFA = sp+8, d7 at CFA-8
                   0x41, 0x0E, 12,  # the call: 4 bytes of arguments on the stack
                   0x44, 0x0E, 8]),  # popped at 20
        )

    def test_two_calls_before_a_cleanup_give_no_rows_for_the_first(self):
        # The first call's pushes can't be told from the second's: say nothing for it.
        code = (
            bytes.fromhex("bfec02006500060a2f07")
            + bytes.fromhex("61000010")  # 10: bsr.w, no cleanup before the next call
            + bytes.fromhex("61000010")  # 14: bsr.w
            + bytes.fromhex("584f4e75")  # 18: addq.w #4,sp ; rts
        )
        out = h.frame_instructions(code, h.Fn("f", 0, 22, frame=4, saved=[7]))
        self.assertEqual(out, bytes([0x45, 0x0E, 8, 0x87, 2, 0x42, 0x0E, 12, 0x43, 0x0E, 8]))

    DW_TAG = {0x11: "unit", 0x2E: "function", 0x34: "variable", 0x05: "param", 0x24: "base",
              0x0F: "pointer", 0x13: "struct", 0x0D: "member", 0x16: "typedef", 0x01: "array", 0x21: "range"}

    def test_the_debug_info_is_well_formed_and_its_type_references_resolve(self):
        n = src6.Var("n", ("int", 4, "signed"), 7, None)
        p = src6.Var("p", ("*", ("char", 1, "signed_char")), None, -8)
        fns = [h.Fn("plain", 0, 4), h.Fn("two", 4, 20, [n], [p])]
        abbrev, info = h.debug_info("a.c", ".", 20, fns)
        (unit,) = parse_dies(abbrev, info)
        tags = [(self.DW_TAG[tag], values.get(0x03)) for _, tag, values, _ in unit[3]]
        self.assertEqual(
            tags, [("function", "plain"), ("base", "int"), ("base", "char"), ("pointer", None), ("function", "two")]
        )
        offsets = {offset for offset, *_ in walk([unit])}
        refs = [values[0x49] for _, _, values, _ in walk([unit]) if 0x49 in values]
        self.assertEqual(len(refs), 3, "the pointer's target and the two variables' types")
        self.assertTrue(all(ref in offsets for ref in refs))
        two = unit[3][4]
        self.assertEqual([(self.DW_TAG[t], v[0x03]) for _, t, v, _ in two[3]], [("param", "n"), ("variable", "p")])
        self.assertEqual(two[2][0x40], bytes([0x9C]), "the frame base is the CFA")
        stack_var = two[3][1][2][0x02]
        self.assertEqual(stack_var, bytes([0x91]) + h.sleb(-8 - 4), "fbreg, from the CFA, not the entry sp")

    def test_structures_typedefs_and_arrays_become_dwarf_types(self):
        m = src6.parse_src6(src6_data.AGG)
        (main,) = m.functions
        fn = h.Fn("main", 0, 116, main.params, main.autos, main.frame, main.saved, m.types)
        abbrev, info = h.debug_info("agg.c", ".", 116, [fn])
        (unit,) = parse_dies(abbrev, info)
        by_offset = {offset: (tag, values, kids) for offset, tag, values, kids in walk([unit])}

        def describe(offset):
            tag, values, kids = by_offset[offset]
            kind = self.DW_TAG[tag]
            if kind == "base":
                return values[0x03]
            if kind == "pointer":
                return describe(values[0x49]) + "*"
            if kind == "typedef":
                return values[0x03]
            if kind == "struct":
                return "struct " + values[0x03]
            if kind == "array":
                (bound,) = [v[0x2F] for _, t, v, _ in kids if t == 0x21]
                return f"{describe(values[0x49])}[{bound + 1}]"
            raise AssertionError(kind)

        (function,) = [d for d in unit[3] if self.DW_TAG[d[1]] == "function"]
        got = [(v[0x03], describe(v[0x49])) for _, _, v, _ in function[3]]
        self.assertEqual(
            got,
            [("p", "struct pt"), ("q", "PT"), ("m", "myint"), ("arr", "int[3]"), ("name", "char[8]"), ("pp", "struct pt*")],
        )
        (pt,) = [d for d in unit[3] if self.DW_TAG[d[1]] == "struct"]
        self.assertEqual(pt[2], {0x03: "pt", 0x0B: 8})
        self.assertEqual(
            [(v[0x03], describe(v[0x49]), v[0x38]) for _, _, v, _ in pt[3]],
            [("x", "int", bytes([0x23, 0])), ("y", "int", bytes([0x23, 4]))],
        )

    def test_a_structure_that_points_to_itself_resolves_after_it_is_built(self):
        m = src6.parse_src6(src6_data.DBG)  # <stdio.h>: FILE is `struct __iobuf`, which has a `struct __iobuf *_next`
        file_ptr = src6.Var("fp", ("*", ("typedef", 71)), 7, None)
        abbrev, info = h.debug_info("dbg.c", ".", 90, [h.Fn("f", 0, 90, [], [file_ptr], 0, [], m.types)])
        (unit,) = parse_dies(abbrev, info)
        by_offset = {offset: (tag, values, kids) for offset, tag, values, kids in walk([unit])}
        (iobuf,) = [d for d in unit[3] if self.DW_TAG[d[1]] == "struct"]
        self.assertEqual(iobuf[2], {0x03: "__iobuf", 0x0B: 34})
        names = [v[0x03] for _, _, v, _ in iobuf[3]]
        self.assertEqual(names, ["_next", "_ptr", "_rcnt", "_wcnt", "_base", "_size", "_flag", "_file", "_cbuff"])
        next_type = by_offset[iobuf[3][0][2][0x49]]
        self.assertEqual(self.DW_TAG[next_type[0]], "pointer")
        self.assertEqual(next_type[1][0x49], iobuf[0], "`_next` points back at the structure itself")
        (file_typedef,) = [d for d in unit[3] if self.DW_TAG[d[1]] == "typedef"]
        self.assertEqual((file_typedef[2][0x03], file_typedef[2][0x49]), ("FILE", iobuf[0]))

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
        self.assertIn("&main - 54", script)
        self.assertIn("1 local and 0 global variables from 1 SRC6 module", out)
        self.assertIn(b".debug_frame", LAST_ELF)
        self.assertIn(bytes([0x45, 0x0E, 8, 0x87, 2]), LAST_ELF, "two's frame info: d7 saved at CFA-8")

    def test_a_hunk_with_memory_flag_longwords_is_read_past_them(self):
        code = bytes.fromhex("4e714e75") * 2
        blob = long(h.HUNK_HEADER, 0, 1, 0, 0, 0xC0000002, 0x00000001)  # both memory bits: a flags longword
        blob += long(h.HUNK_CODE, 0xC0000002, 0x00000001) + code + long(h.HUNK_END)
        (hunk,) = h.parse_hunks(blob)
        self.assertEqual((hunk.size, hunk.data), (8, code))

    def test_a_truncated_or_unreadable_src6_block_still_leaves_the_line_data(self):
        broken = bytearray(src6_data.A)
        broken[20 + 8 + 0:20 + 8 + 4] = struct.pack(">I", 0x7FFFFFFF)  # the GIH offset: far outside
        blob = hunk_file([("_main", 0)], [(3, 0)], bytes.fromhex("4e75") * 6, bytes(broken))
        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            code, out, _, _ = run_tool(blob)
        self.assertIsNone(code)
        self.assertIsNotNone(LAST_ELF, "the ELF is still written")
        self.assertIn("skipping an SRC6 block", err.getvalue())
        self.assertIn("1 line entries", out)

    # --- file-scope variables ---

    def linked_glob_hunks(self):
        """`glob2` as linked: the module's code at 0, and one data hunk that holds its
        data at 0 and its BSS from 152 (the header's size counts both)."""
        code = h.Hunk(h.HUNK_CODE)
        code.size, code.reserved = 44, 44
        data = h.Hunk(h.HUNK_DATA)
        data.size, data.reserved = 100, 224
        data.symbols = [("_init", 0), ("_ext", 8), ("_g", 152), ("_gp", 160), ("_buf", 168)]
        return [code, data]

    def test_a_modules_data_and_bss_are_placed_from_the_symbols_of_its_exported_variables(self):
        module = src6.parse_src6(src6_data.GLOB)
        placed = h.locate_globals([module], self.linked_glob_hunks())
        got = sorted((g.name, index, offset) for g, _, index, offset in placed)
        self.assertEqual(
            got,
            [("buf", 1, 168), ("ext", 1, 8), ("g", 1, 152), ("gp", 1, 160),
             ("init", 1, 0), ("sinit", 1, 4), ("stat_", 1, 156)],
            "statics have no symbol, so they take their kind's base: stat_ is BSS offset 4 on 152",
        )

    def test_no_exported_variable_of_a_kind_means_no_base_and_so_no_address(self):
        module = src6.parse_src6(src6_data.GLOB)
        hunks = self.linked_glob_hunks()
        hunks[1].symbols = [("_init", 0), ("_ext", 8)]  # the BSS variables have no symbol
        names = sorted(g.name for g, *_ in h.locate_globals([module], hunks))
        self.assertEqual(names, ["ext", "init", "sinit"], "the data ones only")
        hunks[1].symbols = [("_g", 152), ("_buf", 169)]  # two symbols that disagree about the base
        self.assertEqual([g.name for g, *_ in h.locate_globals([module], hunks) if g.bss], [])

    def test_the_gdb_script_places_each_data_hunk_after_the_ones_before_it(self):
        script = h.gdb_script("/x/prog.elf", ("main", 672), {1: 1472})
        self.assertEqual(
            script.splitlines()[-3:],
            [
                "set $hunk2dwarf_text = (unsigned long)&main - 672",
                "set $hunk2dwarf_h1 = $hunk2dwarf_text + 1472",
                'add-symbol-file "/x/prog.elf" $hunk2dwarf_text -s .hunk1 $hunk2dwarf_h1',
            ],
        )
        self.assertIn("&'@main'", h.gdb_script("e", ("@main", 4), {}), "an odd name is quoted")
        self.assertNotIn("'g'", h.gdb_script("e", ("g", 4), {}), "a one-letter name is not a character constant")

    def test_file_scope_variables_are_emitted_with_their_addresses_and_types(self):
        module = src6.parse_src6(src6_data.GLOB)
        fv = [
            ("g", ("int", 4, "signed"), module.types, 0x11000000 + 152, True),
            ("sinit", ("int", 4, "signed"), module.types, 0x11000000 + 4, False),
            ("gp", ("struct", 32), module.types, 0x11000000 + 160, True),
        ]
        abbrev, info = h.debug_info("glob.c", ".", 44, [], 0, fv)
        (unit,) = parse_dies(abbrev, info)
        got = [(v[0x03], v[0x02], 0x3F in v) for _, tag, v, _ in unit[3] if tag == 0x34]
        self.assertEqual(
            got,
            [
                ("g", bytes([0x03]) + (0x11000000 + 152).to_bytes(4, "big"), True),
                ("sinit", bytes([0x03]) + (0x11000004).to_bytes(4, "big"), False),
                ("gp", bytes([0x03]) + (0x11000000 + 160).to_bytes(4, "big"), True),
            ],
            "DW_OP_addr, and an external flag only for the exported ones",
        )

    def test_the_elf_has_a_section_for_each_data_hunk_and_the_names_table_last(self):
        abbrev, info = h.debug_info("a.c", ".", 8, [])
        elf = h.write_elf(bytes(8), [], h.line_program([("a.c", 1, 0)], 8, []), abbrev, info, None,
                          [(".hunk1", 224, 0x11000000)])
        (shoff,) = struct.unpack_from(">I", elf, 32)
        shnum, shstrndx = struct.unpack_from(">HH", elf, 48)
        headers = [struct.unpack_from(">10I", elf, shoff + 40 * i) for i in range(shnum)]
        strings = elf[headers[shstrndx][4] : headers[shstrndx][4] + headers[shstrndx][5]]
        names = [strings[hd[0] : strings.index(b"\0", hd[0])].decode() for hd in headers]
        self.assertEqual(names[-1], ".shstrtab")
        self.assertEqual(shstrndx, shnum - 1)
        (hunk,) = [hd for hd, n in zip(headers, names) if n == ".hunk1"]
        self.assertEqual((hunk[1], hunk[2], hunk[3], hunk[5]), (8, 3, 0x11000000, 224), "NOBITS, ALLOC|WRITE")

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
