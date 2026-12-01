#!/usr/bin/env python3
"""Turn a SAS/C (or PhxAss) hunk executable's debug data into an ELF file
with DWARF line info, which gdb can load as a symbol file (issue #493).

The m68k-amigaos-gdb from m68k-amigaos-gcc reads gcc's stabs but not the
`HUNK_DEBUG` `LINE` blocks SAS/C and PhxAss emit, so a program built with
`sc DEBUG=LINE` (or `FULL`) debugs only at the symbol level under
`volamos --gdbserver`. This reads those blocks and `HUNK_SYMBOL`, and writes
a small ELF whose `.debug_line` maps every code offset to `file:line` and
whose `.debug_info` and `.symtab` name the functions, so gdb can break on
`file:line`, list source, and step by source line.

    tools/hunk2dwarf.py prog -o prog.elf --map WORK:=/home/me/src
    m68k-amigaos-gdb prog                 # the hunk file, for the exec
    (gdb) target remote :2345
    (gdb) source prog.elf.gdb             # adds prog.elf at the load address

`--map NAME:=DIR` turns an Amiga volume in a recorded source path
(`WORK:dbg.c`) into a host directory, so gdb finds the source.

Scope: the first code hunk only, line numbers and function names only.
There is no frame information, so `backtrace` and `finish` rely on gdb's
own prologue analysis, which assumes gcc's A6 frame pointer; SAS/C uses A5.
Locals and types are not converted.

Python 3, no dependencies. Run it with `python3 -I` on files you did not
write yourself.
"""

import argparse
import os
import struct
import sys

HUNK_UNIT, HUNK_NAME, HUNK_CODE, HUNK_DATA, HUNK_BSS = 0x3E7, 0x3E8, 0x3E9, 0x3EA, 0x3EB
HUNK_RELOC32, HUNK_SYMBOL, HUNK_DEBUG, HUNK_END, HUNK_HEADER = 0x3EC, 0x3F0, 0x3F1, 0x3F2, 0x3F3
HUNK_RELOC16, HUNK_RELOC8 = 0x3ED, 0x3EE
HUNK_DREL32, HUNK_RELOC32SHORT = 0x3F7, 0x3FC
SIZE_MASK = 0x3FFFFFFF


class Hunk:
    def __init__(self, kind):
        self.kind = kind
        self.size = 0
        self.data = b""
        self.symbols = []  # (name, offset)
        self.lines = []  # (filename, line, offset)


def parse_hunks(blob):
    """The hunks of an executable: code/data/bss with their symbols and
    `LINE` debug entries. Raises ValueError on anything that isn't one."""
    pos = 0

    def u32():
        nonlocal pos
        if pos + 4 > len(blob):
            raise ValueError("truncated hunk file")
        (value,) = struct.unpack_from(">I", blob, pos)
        pos += 4
        return value

    if u32() != HUNK_HEADER:
        raise ValueError("not a hunk executable (no HUNK_HEADER)")
    while (names := u32()) != 0:
        pos += 4 * names
    u32()  # table size
    first, last = u32(), u32()
    pos += 4 * (last - first + 1)  # the hunks' sizes; each hunk says its own

    hunks = []
    current = None
    while pos < len(blob):
        kind = u32()
        if kind in (HUNK_CODE, HUNK_DATA, HUNK_BSS):
            current = Hunk(kind)
            hunks.append(current)
            longs = u32() & SIZE_MASK
            current.size = longs * 4
            if kind != HUNK_BSS:
                if pos + current.size > len(blob):
                    raise ValueError("truncated hunk file")
                current.data = blob[pos : pos + current.size]
                pos += current.size
        elif kind in (HUNK_RELOC32, HUNK_RELOC16, HUNK_RELOC8):
            while (count := u32()) != 0:
                u32()
                pos += 4 * count
        elif kind in (HUNK_RELOC32SHORT, HUNK_DREL32):
            while True:
                if pos + 2 > len(blob):
                    raise ValueError("truncated hunk file")
                (count,) = struct.unpack_from(">H", blob, pos)
                pos += 2
                if count == 0:
                    break
                pos += 2 + 2 * count
            pos = (pos + 3) & ~3
        elif kind == HUNK_SYMBOL:
            while (n := u32()) != 0:
                name = blob[pos : pos + 4 * n].rstrip(b"\0").decode("latin-1")
                pos += 4 * n
                value = u32()
                if current is not None:
                    current.symbols.append((name, value))
        elif kind == HUNK_DEBUG:
            longs = u32()
            if pos + 4 * longs > len(blob):
                raise ValueError("truncated hunk file")
            payload = blob[pos : pos + 4 * longs]
            pos += 4 * longs
            if current is not None:
                current.lines.extend(parse_line_block(payload))
        elif kind == HUNK_END:
            current = None
        elif kind in (HUNK_UNIT, HUNK_NAME):
            pos += 4 * u32()
        else:
            raise ValueError(f"unsupported hunk type {kind:#x} at offset {pos - 4:#x}")
    return hunks


def parse_line_block(payload):
    """`(filename, line, offset)` entries of a `LINE` block, as
    `volamos-core`'s loader reads it: a base offset, the tag `LINE`, the
    name's length in longwords and the name, then `(line, offset)` pairs
    (each word a dummy byte and a 24-bit value) with offsets relative to
    the base. Other debug blocks give nothing."""
    if len(payload) < 12 or payload[4:8] != b"LINE":
        return []
    base, = struct.unpack_from(">I", payload, 0)
    name_longs, = struct.unpack_from(">I", payload, 8)
    end = 12 + 4 * name_longs
    name = payload[12:end].rstrip(b"\0").decode("latin-1")
    entries = []
    for at in range(end, len(payload) - 7, 8):
        line, offset = struct.unpack_from(">II", payload, at)
        # Each is a dummy byte and a 24-bit value (RKRM: AmigaDOS, "Hunk
        # Debug Syntax"), so whatever a producer left in the top byte is
        # not part of the number.
        entries.append((name, line & 0xFFFFFF, (base + (offset & 0xFFFFFF)) & 0xFFFFFFFF))
    return entries


# --- DWARF and ELF emitters ---------------------------------------------


def uleb(value):
    out = bytearray()
    while True:
        byte = value & 0x7F
        value >>= 7
        if value:
            out.append(byte | 0x80)
        else:
            out.append(byte)
            return bytes(out)


def sleb(value):
    out = bytearray()
    while True:
        byte = value & 0x7F
        value >>= 7
        done = (value == 0 and not byte & 0x40) or (value == -1 and byte & 0x40)
        out.append(byte if done else byte | 0x80)
        if done:
            return bytes(out)


def cstr(text):
    return text.encode("latin-1", "replace") + b"\0"


def map_path(name, mappings):
    """`WORK:dir/x.c` to a host path, by the first matching `--map`."""
    for volume, host in mappings:
        if name.upper().startswith(volume.upper()):
            return os.path.join(host, name[len(volume):].lstrip("/"))
    return name


def line_program(entries, code_size, mappings):
    """`.debug_line` (DWARF 2) for `(filename, line, offset)` entries."""
    files = []
    for name, _, _ in entries:
        host = map_path(name, mappings)
        if host not in files:
            files.append(host)
    header_tail = bytes([1, 1, 251, 14, 10])  # min inst, default_is_stmt, line_base -5, range 14, opcode base
    header_tail += bytes([0, 1, 1, 1, 1, 0, 0, 0, 1])  # standard opcode lengths
    header_tail += b"\0"  # no include directories
    for host in files:
        header_tail += cstr(host) + uleb(0) + uleb(0) + uleb(0)
    header_tail += b"\0"

    program = bytearray()
    program += b"\0" + uleb(5) + bytes([2]) + struct.pack(">I", 0)  # DW_LNE_set_address 0
    address, line, current_file = 0, 1, 1
    for name, number, offset in sorted(entries, key=lambda e: (e[2], e[1])):
        index = files.index(map_path(name, mappings)) + 1
        if index != current_file:
            program += bytes([4]) + uleb(index)  # DW_LNS_set_file
            current_file = index
        if offset != address:
            program += bytes([2]) + uleb(offset - address)  # DW_LNS_advance_pc
            address = offset
        if number != line:
            program += bytes([3]) + sleb(number - line)  # DW_LNS_advance_line
            line = number
        program += bytes([1])  # DW_LNS_copy
    program += bytes([2]) + uleb(max(code_size - address, 0))
    program += b"\0" + uleb(1) + bytes([1])  # DW_LNE_end_sequence

    body = struct.pack(">H", 2) + struct.pack(">I", len(header_tail)) + header_tail + bytes(program)
    return struct.pack(">I", len(body)) + body


def debug_info(cu_name, comp_dir, code_size, functions, line_offset=0):
    """`.debug_abbrev` and `.debug_info` (DWARF 2): one compile unit and a
    subprogram per function."""
    abbrev = bytearray()
    abbrev += uleb(1) + uleb(0x11) + bytes([1])  # compile_unit, has children
    for attr, form in ((0x25, 0x08), (0x13, 0x0B), (0x03, 0x08), (0x1B, 0x08), (0x11, 0x01), (0x12, 0x01), (0x10, 0x06)):
        abbrev += uleb(attr) + uleb(form)
    abbrev += b"\0\0"
    abbrev += uleb(2) + uleb(0x2E) + bytes([0])  # subprogram, no children
    for attr, form in ((0x03, 0x08), (0x11, 0x01), (0x12, 0x01), (0x3F, 0x0C)):
        abbrev += uleb(attr) + uleb(form)
    abbrev += b"\0\0\0"

    dies = bytearray()
    dies += uleb(1) + cstr("volamos hunk2dwarf") + bytes([1]) + cstr(cu_name) + cstr(comp_dir)
    dies += struct.pack(">II", 0, code_size) + struct.pack(">I", line_offset)
    for name, low, high in functions:
        dies += uleb(2) + cstr(name) + struct.pack(">II", low, high) + bytes([1])
    dies += b"\0"
    body = struct.pack(">H", 2) + struct.pack(">I", 0) + bytes([4]) + bytes(dies)
    return bytes(abbrev), struct.pack(">I", len(body)) + body


def write_elf(code, functions, line, abbrev, info):
    """An ET_EXEC m68k ELF: `.text` (the code, at address 0), the DWARF
    sections, and a symbol table of the functions."""
    strtab = b"\0"
    symbols = struct.pack(">IIIBBH", 0, 0, 0, 0, 0, 0)
    for name, low, high in functions:
        symbols += struct.pack(">IIIBBH", len(strtab), low, high - low, 0x12, 0, 1)  # global FUNC in .text
        strtab += cstr(name)

    sections = [  # (name, type, flags, content, link, info, entsize)
        (".text", 1, 6, code, 0, 0, 0),
        (".debug_abbrev", 1, 0, abbrev, 0, 0, 0),
        (".debug_info", 1, 0, info, 0, 0, 0),
        (".debug_line", 1, 0, line, 0, 0, 0),
        (".symtab", 2, 0, symbols, 6, 1, 16),
        (".strtab", 3, 0, strtab, 0, 0, 0),
    ]
    shstr = b"\0"
    names = {}
    for section in sections + [(".shstrtab",)]:
        names[section[0]] = len(shstr)
        shstr += cstr(section[0])
    sections.append((".shstrtab", 3, 0, shstr, 0, 0, 0))

    out = bytearray(52)
    headers = [struct.pack(">10I", 0, 0, 0, 0, 0, 0, 0, 0, 0, 0)]
    for name, kind, flags, content, link, info_field, entsize in sections:
        while len(out) % 4:
            out.append(0)
        offset = len(out)
        out += content
        headers.append(struct.pack(">10I", names[name], kind, flags, 0, offset, len(content), link, info_field, 1, entsize))
    while len(out) % 4:
        out.append(0)
    shoff = len(out)
    out += b"".join(headers)
    ident = b"\x7fELF" + bytes([1, 2, 1, 0]) + bytes(8)
    out[0:52] = ident + struct.pack(">HHIIIIIHHHHHH", 2, 4, 1, 0, 0, shoff, 0, 52, 0, 0, 40, len(headers), len(headers) - 1)
    return bytes(out)


GDB_SCRIPT = """\
# Generated by tools/hunk2dwarf.py. Run it after `target remote`: it adds
# {elf} as the symbol file for the program's code, anchored on `{anchor}`,
# which gdb has already moved to wherever volamos loaded the program.
set $hunk2dwarf_text = (unsigned long)&'{anchor}' - {offset}
add-symbol-file "{elf}" $hunk2dwarf_text
"""


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("hunkfile", help="the hunk executable, built with SAS/C DEBUG=LINE or FULL")
    ap.add_argument("-o", "--output", help="the ELF to write (default HUNKFILE.elf)")
    ap.add_argument("--map", action="append", default=[], metavar="VOLUME:=DIR",
                    help="map an Amiga volume in a recorded source path to a host directory")
    ap.add_argument("--keep-underscore", action="store_true",
                    help="keep the leading _ SAS/C puts on C symbols (default: strip it)")
    args = ap.parse_args()

    mappings = []
    for item in args.map:
        volume, sep, host = item.partition(":=")
        if not sep or not volume or ":" in volume:
            ap.error(f"--map wants VOLUME:=DIR, got {item!r}")
        mappings.append((volume + ":", host))

    with open(args.hunkfile, "rb") as f:
        blob = f.read()
    try:
        hunks = parse_hunks(blob)
    except (ValueError, struct.error) as e:
        sys.exit(f"hunk2dwarf: {args.hunkfile}: {e}")
    code = next((h for h in hunks if h.kind == HUNK_CODE), None)
    if code is None:
        sys.exit(f"hunk2dwarf: {args.hunkfile}: no code hunk")
    if sum(h.kind == HUNK_CODE for h in hunks) > 1:
        print("hunk2dwarf: warning: more than one code hunk; only the first is converted", file=sys.stderr)
    # Entries past the end of the code belong to something else.
    code.lines = [entry for entry in code.lines if entry[2] <= code.size]
    if not code.lines:
        sys.exit(f"hunk2dwarf: {args.hunkfile}: no LINE debug data in the code hunk "
                 "(build with SAS/C DEBUG=LINE or DEBUG=FULL, and don't link with NODEBUG)")

    ordered = sorted((v, n) for n, v in code.symbols if v < code.size)
    starts = sorted({v for v, _ in ordered})
    functions = []
    for value, name in ordered:
        # A function runs to the next *distinct* symbol, so labels at one
        # address (aliases) all get the whole size, not zero.
        later = [s for s in starts if s > value]
        high = later[0] if later else code.size
        if not args.keep_underscore and name.startswith("_") and len(name) > 1:
            name = name[1:]
        functions.append((name, value, high))

    cu_name = map_path(code.lines[0][0], mappings)
    comp_dir = os.path.dirname(cu_name) or "."
    line = line_program(code.lines, code.size, mappings)
    abbrev, info = debug_info(cu_name, comp_dir, code.size, functions)
    elf = write_elf(code.data, functions, line, abbrev, info)

    output = args.output or args.hunkfile + ".elf"
    with open(output, "wb") as f:
        f.write(elf)
    # gdb relocates the hunk file's own symbols to the load address; one of
    # them places the ELF too. `main` if there is one, else the first.
    anchor_name, anchor_offset, _ = next(
        (f for f in functions if f[0] == "main"), functions[0] if functions else (None, 0, 0)
    )
    print(f"{output}: {len(code.lines)} line entries, {len(functions)} functions")
    if anchor_name is None:
        print("no HUNK_SYMBOL data to place the symbols by (link with ADDSYM): after "
              f"`target remote`, run `add-symbol-file {os.path.abspath(output)} ADDR`, "
              "where ADDR is the .text address `info files` shows")
        return
    script = output + ".gdb"
    with open(script, "w") as f:
        f.write(GDB_SCRIPT.format(elf=os.path.abspath(output), anchor=anchor_name, offset=anchor_offset))
    print(f"gdb script {script}: `source` it after `target remote`")


if __name__ == "__main__":
    main()
