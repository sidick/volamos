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
functions), and from `SRC6` each function's parameters and locals, with where they
live and their types: the basic types, pointers, arrays, structures and
typedefs (see sasc_src6.py). The same for the file-scope variables, placed
in the data hunks (a section in the ELF for each, which the gdb script
loads at the code's address plus the sizes of the hunks before it). It also writes call-frame information from each
`SRC6` function's prologue, so `backtrace`, `up` and `finish` work: SAS/C's
small functions have no frame pointer for gdb to follow. Not converted:
unions, bit-fields; and only the first code hunk is read.

Python 3, no dependencies. Run it with `python3 -I` on files you did not
write yourself.
"""

import argparse
import bisect
import os
import re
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
        self.reserved = 0  # bytes the loader gives it: the header's size, which counts a BSS part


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
    reserved = []
    for _ in range(last - first + 1):  # the hunks' sizes
        word = u32()
        reserved.append((word & SIZE_MASK) * 4)
        if word >> 30 == 3:
            u32()  # both memory bits set: a longword of memory flags follows

    hunks = []
    current = None
    while pos < len(blob):
        kind = u32()
        if kind in (HUNK_CODE, HUNK_DATA, HUNK_BSS):
            current = Hunk(kind)
            current.reserved = reserved[len(hunks)] if len(hunks) < len(reserved) else 0
            hunks.append(current)
            size_word = u32()
            if size_word >> 30 == 3:
                u32()  # both memory bits set: a longword of memory flags follows
            longs = size_word & SIZE_MASK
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

    def __init__(self, name, low, high, params=(), autos=(), frame=0, saved=(), types=None):
        self.name, self.low, self.high = name, low, high
        self.types = types  # the module's `sasc_src6.Types`, to resolve structures and typedefs
        self.params, self.autos = list(params), list(autos)
        self.frame = frame  # bytes of stack below the return address (locals and saved registers)
        self.saved = list(saved)  # numbers of the registers saved, ascending


def as_fn(f):
    return f if isinstance(f, Fn) else Fn(*f)


def location(var):
    """DWARF location expression: the register, or an offset from the frame
    base, which is the CFA. SAS/C's offsets count from the stack pointer on
    entry, where the return address is, and the CFA is 4 above that."""
    if var.reg is not None:
        return bytes([0x50 + var.reg])  # DW_OP_reg0 + n (D0-D7 = 0-7, A0-A7 = 8-15)
    return bytes([0x91]) + sleb(var.offset - 4)  # DW_OP_fbreg


def debug_info(cu_name, comp_dir, code_size, functions, line_offset=0, variables=()):
    """`.debug_abbrev` and `.debug_info` (DWARF 2): one compile unit, a
    subprogram per function, and for those with decoded SRC6 variables the
    parameters and locals with their types. `variables` are the file-scope
    ones, `(name, type, types, address, external)`."""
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
    for attr, form in ((0x03, 0x08), (0x11, 0x01), (0x12, 0x01), (0x40, 0x0A)):  # + frame_base (block1)
        abbrev += uleb(attr) + uleb(form)
    abbrev += b"\0\0"
    for code, tag in ((4, 0x34), (5, 0x05)):  # variable, formal_parameter
        abbrev += uleb(code) + uleb(tag) + bytes([0])
        for attr, form in ((0x03, 0x08), (0x49, 0x13), (0x02, 0x0A)):  # name, type (ref4), location (block1)
            abbrev += uleb(attr) + uleb(form)
        abbrev += b"\0\0"
    for code, attrs in (
        (14, ((0x03, 0x08), (0x49, 0x13), (0x02, 0x0A))),  # a variable at file scope: name, type, location
        (15, ((0x03, 0x08), (0x49, 0x13), (0x02, 0x0A), (0x3F, 0x0C))),  # ... with external linkage
    ):
        abbrev += uleb(code) + uleb(0x34) + bytes([0])
        for attr, form in attrs:
            abbrev += uleb(attr) + uleb(form)
        abbrev += b"\0\0"
    abbrev += uleb(6) + uleb(0x24) + bytes([0])  # base_type
    for attr, form in ((0x0B, 0x0B), (0x3E, 0x0B), (0x03, 0x08)):  # byte_size, encoding, name
        abbrev += uleb(attr) + uleb(form)
    abbrev += b"\0\0"
    abbrev += uleb(7) + uleb(0x0F) + bytes([0])  # pointer_type
    for attr, form in ((0x0B, 0x0B), (0x49, 0x13)):
        abbrev += uleb(attr) + uleb(form)
    abbrev += b"\0\0"
    for code, tag, children, attrs in (
        (8, 0x13, 1, ((0x03, 0x08), (0x0B, 0x06))),  # structure_type: name, byte_size (data4)
        (9, 0x0D, 0, ((0x03, 0x08), (0x49, 0x13), (0x38, 0x0A))),  # member: name, type, location (block1)
        (10, 0x16, 0, ((0x03, 0x08), (0x49, 0x13))),  # typedef: name, type
        (11, 0x01, 1, ((0x49, 0x13),)),  # array_type: element type
        (12, 0x21, 0, ((0x2F, 0x06),)),  # subrange_type: upper bound (data4)
        (13, 0x21, 0, ()),  # subrange_type with no bound
    ):
        abbrev += uleb(code) + uleb(tag) + bytes([children])
        for attr, form in attrs:
            abbrev += uleb(attr) + uleb(form)
        abbrev += b"\0\0"
    abbrev += b"\0"

    header = 11  # a DIE's offset is counted from the start of the unit header
    dies = bytearray()
    dies += uleb(1) + cstr("volamos hunk2dwarf") + bytes([1]) + cstr(cu_name) + cstr(comp_dir)
    dies += struct.pack(">II", 0, code_size) + struct.pack(">I", line_offset)

    encodings = {"signed_char": 6, "unsigned_char": 8, "signed": 5, "unsigned": 7, "float": 4}
    type_dies = {}  # key -> the offset of its DIE
    fixups = []  # (position in dies, key): references to a type still being built
    building = set()

    def dependencies(t, types):
        if t[0] in ("*", "[]"):
            return [t[1]]
        if t[0] == "typedef":
            return [types.typedef(t[1])[1]]
        if t[0] == "struct":
            return [member for _, member, _ in types.struct(t[1])[2]]
        return []

    def build(t, types):
        """Emit the DIE for `t` (a type of `sasc_src6.Var`), its dependencies first."""
        key = (id(types), t)
        if key in type_dies or key in building:
            return key
        building.add(key)
        deps = [build(d, types) for d in dependencies(t, types)]
        building.discard(key)
        here = len(dies)
        body = bytearray()

        def ref(dep):
            if dep in type_dies:
                return struct.pack(">I", type_dies[dep])
            fixups.append((here + len(body), dep))  # a cycle: patched once it is known
            return b"\0\0\0\0"

        if t[0] == "*":
            body += uleb(7) + bytes([4])
            body += ref(deps[0])
        elif t[0] == "typedef":
            body += uleb(10) + cstr(types.typedef(t[1])[0])
            body += ref(deps[0])
        elif t[0] == "struct":
            name, size, members = types.struct(t[1])
            body += uleb(8) + cstr(name) + struct.pack(">I", size)
            for (member_name, _, offset), dep in zip(members, deps):
                location = bytes([0x23]) + uleb(offset)  # DW_OP_plus_uconst
                body += uleb(9) + cstr(member_name)
                body += ref(dep)
                body += bytes([len(location)]) + location
            body += b"\0"
        elif t[0] == "[]":
            body += uleb(11)
            body += ref(deps[0])
            body += uleb(13) if t[2] == 0xFFFFFFFF else uleb(12) + struct.pack(">I", t[2] - 1)
            body += b"\0"
        else:
            name, size, kind = t
            body += uleb(6) + bytes([size, encodings[kind]]) + cstr(name)
        type_dies[key] = header + here
        dies.extend(body)
        return key

    def type_ref(t, types):
        return type_dies[build(t, types)]

    for name, t, types, address, external in variables:
        ref = type_ref(t, types)
        dies += uleb(15 if external else 14) + cstr(name) + struct.pack(">I", ref)
        dies += bytes([5, 0x03]) + struct.pack(">I", address) + (bytes([1]) if external else b"")  # DW_OP_addr
    for fn in functions:
        variables = [(5, v) for v in fn.params] + [(4, v) for v in fn.autos]
        if not variables:
            dies += uleb(2) + cstr(fn.name) + struct.pack(">II", fn.low, fn.high) + bytes([1])
            continue
        refs = [type_ref(v.type, fn.types) for _, v in variables]  # types first: DIEs can't nest here
        dies += uleb(3) + cstr(fn.name) + struct.pack(">II", fn.low, fn.high) + bytes([1, 0x9C])  # DW_OP_call_frame_cfa
        for (code, v), ref in zip(variables, refs):
            expr = location(v)
            dies += uleb(code) + cstr(v.name) + struct.pack(">I", ref) + bytes([len(expr)]) + expr
        dies += b"\0"
    dies += b"\0"
    for position, key in fixups:
        struct.pack_into(">I", dies, position, type_dies[key])
    body = struct.pack(">H", 2) + struct.pack(">I", 0) + bytes([4]) + bytes(dies)
    return bytes(abbrev), struct.pack(">I", len(body)) + body


# DWARF register numbers for m68k: D0-D7 are 0-7, A0-A7 8-15, the return
# address column (the PC) 24. A7 is the stack pointer.
SP, RA = 15, 24
PROLOGUE_BYTES = 48  # how far into a function to look for its stack adjustments
CLEANUP_WINDOW = 16  # how far after a call to look for the code that pops its arguments


def stack_change(code, at):
    """`(bytes, length)` if the word at `at` starts an instruction SAS/C uses
    in a prologue to make room on the stack (`subq #n,sp`, `suba #n,sp`,
    `lea -n(sp),sp`) or to save registers (`movem.l regs,-(sp)`,
    `move.l reg,-(sp)`): the number of bytes it pushes and its length."""
    (word,) = struct.unpack_from(">H", code, at)
    if word == 0x48E7 and at + 4 <= len(code):  # movem.l regs,-(sp): a reversed mask
        (mask,) = struct.unpack_from(">H", code, at + 2)
        return 4 * bin(mask).count("1"), 4
    if word & 0xFFF0 == 0x2F00:  # move.l Dn/An,-(sp)
        return 4, 2
    if word & 0xF1FF in (0x514F, 0x518F):  # subq.w/.l #n,sp
        return ((word >> 9) & 7) or 8, 2
    if word == 0x9EFC and at + 4 <= len(code):  # suba.w #n,sp
        return struct.unpack_from(">H", code, at + 2)[0], 4
    if word == 0x9FFC and at + 6 <= len(code):  # suba.l #n,sp
        return struct.unpack_from(">I", code, at + 2)[0], 6
    if word == 0x4FEF and at + 4 <= len(code):  # lea -n(sp),sp
        (disp,) = struct.unpack_from(">h", code, at + 2)
        if disp < 0:
            return -disp, 4
    return None


def prologue_end(code, low, high, frame):
    """The address after the stack adjustments of a function's prologue, found
    by adding them up until they come to `frame` (the bytes of stack the
    function uses below its return address, from SRC6): scanning on past
    that would take an argument push in the body for a register save. None
    if they don't add up."""
    end = min(high, low + PROLOGUE_BYTES)
    at, total = low, 0
    while at + 2 <= min(end, len(code)):
        change = stack_change(code, at)
        if change is None:
            at += 2
            continue
        total += change[0]
        at += change[1]
        if total == frame:
            return at
        if total > frame:
            return None
    return None


def call_end(code, at):
    """The address after the call instruction at `at`, or None if it isn't
    one: bsr.s/.w, jsr abs.l, jsr d16(An) or d16(pc)."""
    (word,) = struct.unpack_from(">H", code, at)
    if word & 0xFF00 == 0x6100:
        return at + (4 if word & 0xFF == 0 else 2)
    if word == 0x4EB9:
        return at + 6
    if word & 0xFFF8 == 0x4EA8 or word == 0x4EBA:
        return at + 4
    return None


def cleanup(code, at):
    """`(bytes, length)` if the instruction at `at` pops bytes from the stack
    after a call (`addq #n,sp`, `lea n(sp),sp`, `adda #n,sp`), else (0, 0)."""
    if at + 2 > len(code):
        return 0, 0
    (word,) = struct.unpack_from(">H", code, at)
    if word & 0xF1FF in (0x504F, 0x508F):
        return ((word >> 9) & 7) or 8, 2
    if at + 4 <= len(code):
        (arg,) = struct.unpack_from(">H", code, at + 2)
        if word == 0x4FEF and arg < 0x8000:
            return arg, 4
        if word == 0xDEFC:
            return arg, 4
    return 0, 0


def advance(delta):
    """DW_CFA_advance_loc for `delta` bytes (code alignment is 2)."""
    units = delta // 2
    if units == 0:
        return b""
    if units < 0x40:
        return bytes([0x40 | units])
    if units < 0x100:
        return bytes([0x02, units])
    return bytes([0x03]) + struct.pack(">H", units)


def frame_instructions(code, fn):
    """CFI for `fn`: the CFA is sp+4 on entry; once the prologue has made its
    room and saved its registers it is sp+4+frame, with the registers at the
    bottom of the frame. SAS/C callers push arguments and pop them after the
    call, so around each call the stack pointer is lower than the frame says."""
    end = prologue_end(code, fn.low, fn.high, fn.frame) if fn.frame else None
    if fn.frame and end is None:
        return b""  # not the shape this knows: say nothing rather than something wrong
    out = bytearray()
    at, base = fn.low, 4
    if end is not None:
        total = 4 + fn.frame
        out += advance(end - at) + bytes([0x0E]) + uleb(total)  # DW_CFA_def_cfa_offset
        for index, reg in enumerate(fn.saved):  # lowest register at the lowest address
            out += bytes([0x80 | reg]) + uleb((total - 4 * index) // 4)  # DW_CFA_offset
        at, base = end, total
    cursor = at
    limit = min(fn.high, len(code))
    while cursor + 2 <= limit:
        stop = call_end(code, cursor)
        if stop is None:
            cursor += 2
            continue
        # SAS/C pops a call's arguments itself, not always at once: look for the
        # `addq #n,sp` (or the like) in the next few instructions, giving up
        # at another call, which would make the amount ambiguous.
        popped, after = 0, None
        probe = stop
        while probe + 2 <= min(limit, stop + CLEANUP_WINDOW):
            if call_end(code, probe) is not None:
                break
            popped, length = cleanup(code, probe)
            if popped:
                after = probe + length
                break
            probe += 2
        if not popped:
            cursor = stop
            continue
        out += advance(cursor - at) + bytes([0x0E]) + uleb(base + popped)  # arguments pushed
        out += advance(after - cursor) + bytes([0x0E]) + uleb(base)  # popped again
        at = cursor = after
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


def write_elf(code, functions, line, abbrev, info, frame=None, data_sections=()):
    """An ET_EXEC m68k ELF: `.text` (the code, at address 0), the DWARF
    sections, a symbol table of the functions, and a `(name, size, address)`
    section with no contents for each data hunk that has variables."""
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
    for section in sections + [(name,) for name, _, _ in data_sections] + [(".shstrtab",)]:
        names[section[0]] = len(shstr)
        shstr += cstr(section[0])
    shstrtab = (".shstrtab", 3, 0, shstr, 0, 0, 0)

    out = bytearray(52)
    headers = [struct.pack(">10I", 0, 0, 0, 0, 0, 0, 0, 0, 0, 0)]

    def emit(name, kind, flags, content, link, info_field, entsize):
        while len(out) % 4:
            out.append(0)
        offset = len(out)
        out.extend(content)
        headers.append(struct.pack(">10I", names[name], kind, flags, 0, offset, len(content), link, info_field, 1, entsize))

    for section in sections:
        emit(*section)
    for name, size, address in data_sections:  # SHT_NOBITS, ALLOC | WRITE
        headers.append(struct.pack(">10I", names[name], 8, 3, address, len(out), size, 0, 0, 4, 0))
    emit(*shstrtab)  # last: the header says so
    while len(out) % 4:
        out.append(0)
    shoff = len(out)
    out += b"".join(headers)
    ident = b"\x7fELF" + bytes([1, 2, 1, 0]) + bytes(8)
    out[0:52] = ident + struct.pack(">HHIIIIIHHHHHH", 2, 4, 1, 0, 0, shoff, 0, 52, 0, 0, 40, len(headers), len(headers) - 1)
    return bytes(out)


DATA_LINK_BASE = 0x10000000  # link-time address of the first data hunk's section
DATA_LINK_STEP = 0x01000000  # between the sections of successive hunks


def gdb_symbol(name):
    """`name` as gdb's expressions want a symbol: a plain identifier as it is
    (`'g'` would be a character constant), anything else (`@main`) quoted."""
    return name if re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", name) else f"'{name}'"


def gdb_script(elf, anchor, data_offsets):
    """The gdb commands that add `elf` as the symbol file at wherever volamos
    loaded the program: `anchor` is `(name, value)` of a symbol of the code
    hunk, and `data_offsets` maps the index of each data hunk with variables
    to its distance from the start of the code: volamos loads the hunks one
    after another."""
    text = [
        "# Generated by tools/hunk2dwarf.py. Run it after `target remote`: it adds",
        f"# {elf} as the symbol file for the program, anchored on a symbol of the hunk",
        "# file's own, which gdb has already moved to wherever volamos loaded it.",
        f"set $hunk2dwarf_text = (unsigned long)&{gdb_symbol(anchor[0])} - {anchor[1]}",
    ]
    sections = ""
    for index, distance in sorted(data_offsets.items()):
        text.append(f"set $hunk2dwarf_h{index} = $hunk2dwarf_text + {distance}")
        sections += f" -s .hunk{index} $hunk2dwarf_h{index}"
    text.append(f'add-symbol-file "{elf}" $hunk2dwarf_text{sections}')
    return "\n".join(text) + "\n"


def locate_globals(modules, hunks):
    """Where each module's file-scope variables are in the linked hunks.

    SRC6 gives a variable's offset in its module's data or BSS, which the
    linker has placed somewhere in the executable. The base comes from the
    HUNK_SYMBOL of any exported variable of the module (`_name`): symbol
    value minus offset. Statics have no symbol but share that base.

    Returns `[(global, types, hunk index, offset in that hunk)]`."""
    where = {}
    for index, hunk in enumerate(hunks):
        if hunk.kind != HUNK_CODE:
            for name, value in hunk.symbols:
                where.setdefault(name, (index, value))
    placed = []
    for module in modules:
        bases = {}  # in BSS? -> {(hunk index, base)}
        for var in module.globals:
            hit = None if var.static else where.get("_" + var.name)
            if hit is not None:
                bases.setdefault(var.bss, set()).add((hit[0], hit[1] - var.offset))
        for var in module.globals:
            found = bases.get(var.bss, set())
            if len(found) != 1:  # none to go by, or the module's variables disagree
                continue
            ((index, base),) = found
            placed.append((var, module.types, index, base + var.offset))
    return placed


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
    code.lines = [entry for entry in code.lines if entry[2] < code.size]
    if not code.lines:
        sys.exit(f"hunk2dwarf: {args.hunkfile}: no LINE debug data in the code hunk "
                 "(build with SAS/C DEBUG=LINE or DEBUG=FULL, and don't link with NODEBUG)")

    # SAS/C's SRC6 block names every function of the modules compiled with
    # DEBUG=SYMBOL or more, statics too, with their parameters and locals.
    # They take the place of the symbol table's entries at the same address.
    modules = []
    for payload in code.src6:
        try:
            module = sasc_src6.parse_src6(payload)
        except (struct.error, IndexError, ValueError) as e:
            print(f"hunk2dwarf: warning: skipping an SRC6 block I can't read ({e})", file=sys.stderr)
            continue
        if module is not None:
            modules.append(module)

    def strip(name):
        return name[1:] if not args.keep_underscore and name.startswith("_") and len(name) > 1 else name

    symbols = sorted((v, n) for n, v in code.symbols if v < code.size)
    starts = sorted({v for v, _ in symbols} | {m.base + f.offset for m in modules for f in m.functions})

    def next_start(after):
        """The next distinct start after `after`, else the end of the code: a
        function runs to it, so labels at one address (aliases) all get the
        whole size, not zero."""
        at = bisect.bisect_right(starts, after)
        return starts[at] if at < len(starts) else code.size

    src6 = []
    for m in modules:
        for f in m.functions:
            low = m.base + f.offset
            src6.append(Fn(f.name, low, min(m.base + f.end, next_start(low)), f.params, f.autos, f.frame, f.saved, m.types))
    covered = {f.low for f in src6}
    functions = [Fn(strip(n), v, next_start(v)) for v, n in symbols if v not in covered]
    functions = sorted(functions + src6, key=lambda f: (f.low, f.name))

    placed = locate_globals(modules, hunks)
    used = sorted({index for _, _, index, _ in placed})
    section_address = {i: DATA_LINK_BASE + i * DATA_LINK_STEP for i in used}
    data_offsets = {i: sum(hk.reserved for hk in hunks[:i]) for i in used}
    file_vars = [
        (g.name, g.type, types, section_address[index] + offset, not g.static)
        for g, types, index, offset in placed
        if index in section_address
    ]
    data_sections = []
    for index in sorted(section_address):
        ends = [offset for g, _, i, offset in placed if i == index]
        data_sections.append((f".hunk{index}", max(hunks[index].size, max(ends, default=0) + 0x100), section_address[index]))

    cu_name = map_path(code.lines[0][0], mappings)
    comp_dir = os.path.dirname(cu_name) or "."
    line = line_program(code.lines, code.size, mappings)
    abbrev, info = debug_info(cu_name, comp_dir, code.size, functions, 0, file_vars)
    frame = debug_frame(code.data, src6)
    elf = write_elf(code.data, functions, line, abbrev, info, frame, data_sections)

    output = args.output or args.hunkfile + ".elf"
    with open(output, "wb") as f:
        f.write(elf)
    # gdb relocates the hunk file's own symbols to the load address, and one of
    # them places the ELF too: `main` if the symbol table has one, else its
    # first. It has to be one of the hunk file's own symbols: SRC6's names
    # are not in gdb's view of the hunk file.
    from_symbols = [(v, strip(n)) for v, n in symbols]
    anchor = next(((v, n) for v, n in from_symbols if n == "main"), from_symbols[0] if from_symbols else None)
    variables = sum(len(f.params) + len(f.autos) for f in functions)
    print(f"{output}: {len(code.lines)} line entries, {len(functions)} functions, "
          f"{variables} local and {len(file_vars)} global variables from {len(modules)} SRC6 module(s)")
    if anchor is None:
        print("no HUNK_SYMBOL data to place the symbols by (link with ADDSYM): after "
              f"`target remote`, run `add-symbol-file {os.path.abspath(output)} ADDR`, "
              "where ADDR is the .text address `info files` shows")
        return
    script = output + ".gdb"
    with open(script, "w") as f:
        f.write(gdb_script(os.path.abspath(output), (anchor[1], anchor[0]), data_offsets))
    print(f"gdb script {script}: `source` it after `target remote`")


if __name__ == "__main__":
    main()
