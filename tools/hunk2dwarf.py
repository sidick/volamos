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

What it converts: the `LINE` blocks (source lines), the function names (from
`HUNK_SYMBOL`, and from SAS/C's `SRC6` block, which also names static
functions), and from `SRC6` each function's parameters and locals of the basic
types and pointers to them, with where they live (see sasc_src6.py). It also
writes call-frame information from each `SRC6` function's prologue, so
`backtrace`, `up` and `finish` work: SAS/C's small functions have no frame
pointer for gdb to follow. Not converted: structures, unions and arrays,
typedefs, globals; and only the first code hunk is read.

Python 3, no dependencies. Run it with `python3 -I` on files you did not
write yourself.
"""

import argparse
import os
import struct
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import sasc_src6  # noqa: E402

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
        self.src6 = []  # the payloads of SAS/C SRC6 blocks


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
                if payload[4:8] == b"SRC6":
                    current.src6.append(payload)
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


class Fn:
    """A function for the debug info: where it is, and, when SAS/C's SRC6
    block named them, its parameters and locals (`sasc_src6.Var`s)."""

    def __init__(self, name, low, high, params=(), autos=()):
        self.name, self.low, self.high = name, low, high
        self.params, self.autos = list(params), list(autos)


def as_fn(f):
    return f if isinstance(f, Fn) else Fn(*f)


def location(var):
    """DWARF location expression: the register, or A5 plus the offset."""
    if var.reg is not None:
        return bytes([0x50 + var.reg])  # DW_OP_reg0 + n (D0-D7 = 0-7, A0-A7 = 8-15)
    return bytes([0x7D]) + sleb(var.offset)  # DW_OP_breg13: A5 + offset


def debug_info(cu_name, comp_dir, code_size, functions, line_offset=0):
    """`.debug_abbrev` and `.debug_info` (DWARF 2): one compile unit, a
    subprogram per function, and for those with decoded SRC6 variables the
    parameters and locals with their types."""
    functions = [as_fn(f) for f in functions]
    abbrev = bytearray()
    abbrev += uleb(1) + uleb(0x11) + bytes([1])  # compile_unit, has children
    for attr, form in ((0x25, 0x08), (0x13, 0x0B), (0x03, 0x08), (0x1B, 0x08), (0x11, 0x01), (0x12, 0x01), (0x10, 0x06)):
        abbrev += uleb(attr) + uleb(form)
    abbrev += b"\0\0"
    abbrev += uleb(2) + uleb(0x2E) + bytes([0])  # subprogram, no children
    for attr, form in ((0x03, 0x08), (0x11, 0x01), (0x12, 0x01), (0x3F, 0x0C)):
        abbrev += uleb(attr) + uleb(form)
    abbrev += b"\0\0"
    abbrev += uleb(3) + uleb(0x2E) + bytes([1])  # subprogram with variables
    for attr, form in ((0x03, 0x08), (0x11, 0x01), (0x12, 0x01)):
        abbrev += uleb(attr) + uleb(form)
    abbrev += b"\0\0"
    for code, tag in ((4, 0x34), (5, 0x05)):  # variable, formal_parameter
        abbrev += uleb(code) + uleb(tag) + bytes([0])
        for attr, form in ((0x03, 0x08), (0x49, 0x13), (0x02, 0x0A)):  # name, type (ref4), location (block1)
            abbrev += uleb(attr) + uleb(form)
        abbrev += b"\0\0"
    abbrev += uleb(6) + uleb(0x24) + bytes([0])  # base_type
    for attr, form in ((0x0B, 0x0B), (0x3E, 0x0B), (0x03, 0x08)):  # byte_size, encoding, name
        abbrev += uleb(attr) + uleb(form)
    abbrev += b"\0\0"
    abbrev += uleb(7) + uleb(0x0F) + bytes([0])  # pointer_type
    for attr, form in ((0x0B, 0x0B), (0x49, 0x13)):
        abbrev += uleb(attr) + uleb(form)
    abbrev += b"\0\0\0"

    header = 11  # a DIE's offset is counted from the start of the unit header
    dies = bytearray()
    dies += uleb(1) + cstr("volamos hunk2dwarf") + bytes([1]) + cstr(cu_name) + cstr(comp_dir)
    dies += struct.pack(">II", 0, code_size) + struct.pack(">I", line_offset)

    encodings = {"signed_char": 6, "unsigned_char": 8, "signed": 5, "unsigned": 7, "float": 4}
    type_dies = {}

    def type_ref(type_):
        """The offset of the DIE for `type_`, adding it first if need be."""
        if type_ in type_dies:
            return type_dies[type_]
        if type_[0] == "*":
            target = type_ref(type_[1])
            type_dies[type_] = header + len(dies)
            dies.extend(uleb(7) + bytes([4]) + struct.pack(">I", target))
        else:
            name, size, kind = type_
            type_dies[type_] = header + len(dies)
            dies.extend(uleb(6) + bytes([size, encodings[kind]]) + cstr(name))
        return type_dies[type_]

    for fn in functions:
        variables = [(5, v) for v in fn.params] + [(4, v) for v in fn.autos]
        if not variables:
            dies += uleb(2) + cstr(fn.name) + struct.pack(">II", fn.low, fn.high) + bytes([1])
            continue
        refs = [type_ref(v.type) for _, v in variables]  # types first: DIEs can't nest here
        dies += uleb(3) + cstr(fn.name) + struct.pack(">II", fn.low, fn.high)
        for (code, v), ref in zip(variables, refs):
            expr = location(v)
            dies += uleb(code) + cstr(v.name) + struct.pack(">I", ref) + bytes([len(expr)]) + expr
        dies += b"\0"
    dies += b"\0"
    body = struct.pack(">H", 2) + struct.pack(">I", 0) + bytes([4]) + bytes(dies)
    return bytes(abbrev), struct.pack(">I", len(body)) + body


# DWARF register numbers for m68k: D0-D7 are 0-7, A0-A7 8-15, the return
# address column (the PC) 24. A7 is the stack pointer, A5 SAS/C's frame pointer.
SP, A5, RA = 15, 13, 24
OP_LINK_A5 = 0x4E55  # link a5,#disp (word displacement follows)
OP_MOVEM_PUSH = 0x48E7  # movem.l regs,-(sp) (the register mask follows)
PROLOGUE_BYTES = 40  # how far into a function to look for its register push


def prologue(code, low, high):
    """What a SAS/C function does with the stack at its start: `(link, push)`
    where `link` is `(address after the link, bytes of locals)` or None,
    and `push` is `(address after the push, [register numbers saved])` or
    None. SAS/C emits a stack check, then `link a5` when it has stack locals,
    then `movem.l regs,-(sp)`; small functions have only the push."""
    end = min(high, low + PROLOGUE_BYTES, len(code) - 3)
    link = push = None
    at = low
    while at + 4 <= end:
        (word,) = struct.unpack_from(">H", code, at)
        if word == OP_LINK_A5 and link is None and push is None:
            (disp,) = struct.unpack_from(">h", code, at + 2)
            link = (at + 4, -disp)
            at += 4
        elif word == OP_MOVEM_PUSH and push is None:
            (mask,) = struct.unpack_from(">H", code, at + 2)
            # Predecrement masks are reversed: bit 0 is A7, bit 15 is D0.
            regs = sorted(15 - bit for bit in range(16) if mask & (1 << bit))
            push = (at + 4, regs)
            break
        else:
            at += 2
    return link, push


def advance(delta):
    """DW_CFA_advance_loc for `delta` bytes (code alignment is 2)."""
    units = delta // 2
    if units < 0x40:
        return bytes([0x40 | units])
    if units < 0x100:
        return bytes([0x02, units])
    return bytes([0x03]) + struct.pack(">H", units)


def frame_instructions(code, fn):
    """CFI for `fn`: the CFA is sp+4 on entry; `link a5` makes it a5+8, and
    each register push says where the registers went."""
    link, push = prologue(code, fn.low, fn.high)
    out = bytearray()
    at = fn.low
    cfa_offset = 4  # CFA = base register + this
    base_is_a5 = False
    if link is not None:
        out += advance(link[0] - at) + bytes([0x0C]) + uleb(A5) + uleb(8)  # DW_CFA_def_cfa a5, 8
        out += bytes([0x80 | A5]) + uleb(2)  # a5 saved at CFA-8
        at, cfa_offset, base_is_a5 = link[0], 8, True
    if push is not None:
        after, regs = push
        out += advance(after - at)
        n = len(regs)
        if not base_is_a5:
            out += bytes([0x0E]) + uleb(cfa_offset + 4 * n)  # DW_CFA_def_cfa_offset
            top = cfa_offset + 4 * n  # distance of the lowest saved register below the CFA
        else:
            top = cfa_offset + link[1] + 4 * n
        for index, reg in enumerate(regs):
            out += bytes([0x80 | reg]) + uleb((top - 4 * index) // 4)
    return bytes(out)


def debug_frame(code, functions):
    """.debug_frame (DWARF 2): one CIE and an FDE per function that SRC6
    named, so gdb can unwind through them without a frame pointer."""
    def pad(blob):
        return blob + bytes([0]) * (-len(blob) % 4)

    cie_body = struct.pack(">I", 0xFFFFFFFF) + bytes([1]) + b"\0" + uleb(2) + sleb(-4) + bytes([RA])
    cie_body += bytes([0x0C]) + uleb(SP) + uleb(4) + bytes([0x80 | RA]) + uleb(1)
    cie_body = pad(cie_body)
    out = bytearray(struct.pack(">I", len(cie_body)) + cie_body)
    for fn in functions:
        body = struct.pack(">III", 0, fn.low, fn.high - fn.low) + frame_instructions(code, fn)
        body = pad(body)
        out += struct.pack(">I", len(body)) + body
    return bytes(out)


def write_elf(code, functions, line, abbrev, info, frame=None):
    """An ET_EXEC m68k ELF: `.text` (the code, at address 0), the DWARF
    sections, and a symbol table of the functions."""
    strtab = b"\0"
    symbols = struct.pack(">IIIBBH", 0, 0, 0, 0, 0, 0)
    for name, low, high in ((f.name, f.low, f.high) for f in map(as_fn, functions)):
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
    if frame:
        sections.append((".debug_frame", 1, 0, frame, 0, 0, 0))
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

    # SAS/C's SRC6 block names every function of the modules compiled with
    # DEBUG=SYMBOL or more, statics too, with their parameters and locals.
    # They take the place of the symbol table's entries at the same address.
    modules = [m for m in (sasc_src6.parse_src6(p) for p in code.src6) if m]
    src6 = [
        Fn(f.name, m.base + f.offset, m.base + f.end, f.params, f.autos)
        for m in modules
        for f in m.functions
    ]
    covered = {f.low for f in src6}
    ordered = sorted((v, n) for n, v in code.symbols if v < code.size and v not in covered)
    starts = sorted({v for v, _ in ordered} | covered)
    functions = []
    for value, name in ordered:
        # A function runs to the next *distinct* start, so labels at one
        # address (aliases) all get the whole size, not zero.
        later = [s for s in starts if s > value]
        high = later[0] if later else code.size
        if not args.keep_underscore and name.startswith("_") and len(name) > 1:
            name = name[1:]
        functions.append(Fn(name, value, high))
    functions = sorted(functions + src6, key=lambda f: (f.low, f.name))

    cu_name = map_path(code.lines[0][0], mappings)
    comp_dir = os.path.dirname(cu_name) or "."
    line = line_program(code.lines, code.size, mappings)
    abbrev, info = debug_info(cu_name, comp_dir, code.size, functions)
    frame = debug_frame(code.data, src6)
    elf = write_elf(code.data, functions, line, abbrev, info, frame)

    output = args.output or args.hunkfile + ".elf"
    with open(output, "wb") as f:
        f.write(elf)
    # gdb relocates the hunk file's own symbols to the load address; one of
    # them places the ELF too. `main` if there is one, else the first.
    anchor = next((f for f in functions if f.name == "main"), functions[0] if functions else None)
    variables = sum(len(f.params) + len(f.autos) for f in functions)
    print(f"{output}: {len(code.lines)} line entries, {len(functions)} functions, "
          f"{variables} variables from {len(modules)} SRC6 module(s)")
    if anchor is None:
        print("no HUNK_SYMBOL data to place the symbols by (link with ADDSYM): after "
              f"`target remote`, run `add-symbol-file {os.path.abspath(output)} ADDR`, "
              "where ADDR is the .text address `info files` shows")
        return
    script = output + ".gdb"
    with open(script, "w") as f:
        f.write(GDB_SCRIPT.format(elf=os.path.abspath(output), anchor=anchor.name, offset=anchor.low))
    print(f"gdb script {script}: `source` it after `target remote`")


if __name__ == "__main__":
    main()
