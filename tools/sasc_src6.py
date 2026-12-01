#!/usr/bin/env python3
"""Decoder for the SAS/C 6.x `SRC6` debug block (issue #493).

SAS/C (6.58 checked) writes symbolic debug information as a `HUNK_DEBUG`
block tagged `SRC6`, alongside the `LINE` blocks, when compiled with
`DEBUG=SYMBOL` or above. The format is not documented anywhere public;
this was reverse engineered from compiler output, with SAS's own
`dumpobj -d` (V6.50) as the oracle. See userdocs/SAS-C-Debug-Format.md.

What is decoded: the module header, the function list, and each
function's parameters and locals (name, basic type, pointer, and where it
lives). Typedefs, struct tags and members, globals and arrays' lengths are
located but not decoded.

Block layout (the payload of one `HUNK_DEBUG`; all values big-endian):

    u32  base offset (of this module's code in the hunk, after linking)
    'SRC6'
    u32  code size of the module
    u32  symbol area size
    u32  length of the source file name, padded to a longword
    ...  the name
    ...  the symbol area (symbol area size bytes), described below

Offsets inside the symbol area are relative to its start. It begins with
a 20-byte header:

    u32  offset of the GIH      u32  offset of the string table
    u32  length of the strings  8    "ver6.00\\0"

The GIH ("global info header") is a presence mask and what it announces:

    u8   mask: bit 0 FUNC, 1 TAGS, 2 TDEFS, 3 STATS, 4 EXTS, 5 PPS
    u16  number of functions         (if bit 0)
    u32  offset of that list, in bit order, for each other bit set

The function map follows it: one 7-byte FMAP per function:
    u8   last line - first line,  u32  offset of the FUNC,  u16  first line

A FUNC is 26 bytes:
    u16  mask of what follows it (0x08 parameters, 0x80 locals, ...)
    u16  ?                    u16  name (offset into the strings)
    u32  attr                 u32  code offset in the module
    u16  ?   u16  frame size?   u16 ?   u16  parameter bytes
    u16  registers saved (bit n = D0-D7, A0-A7 as 0-15)   u16  FP registers

Its parameters then its locals follow as IDs, each chain ending at the
first ID without the "next" flag. An ID is 13 bytes:
    u8   flags: 0x02 next, 0x10 pointer to the type, 0x20 array
    u16  ?                    u16  name
    u32  attr: low byte the type, bit 0x20 of the top byte "in a register"
    i32  where: a register number (D0-D7 = 0-7, A0-A7 = 8-15), or an offset
         from the stack pointer *as it was on entry* (where the return
         address is): -4 is the first longword below it, +4 the first
         parameter on the stack. SAS/C has no frame pointer for these.

The frame, from the entry stack pointer down: the return address, the stack
locals, then the registers the function saves (lowest register at the
lowest address); `afstrt` in the FUNC is the size of locals and saved
registers together. Callers push arguments before a call and pop them
after, so the stack pointer at the call is lower than at the caller's own
frame.
"""

import struct

# Base types: attr & 0xFF, with 0x08 added for unsigned.
BASE_TYPES = {
    0x00: ("char", 1, "signed_char"),
    0x08: ("unsigned char", 1, "unsigned_char"),
    0x81: ("short", 2, "signed"),
    0x89: ("unsigned short", 2, "unsigned"),
    0x02: ("int", 4, "signed"),
    0x0A: ("unsigned int", 4, "unsigned"),
    0x82: ("long", 4, "signed"),
    0x8A: ("unsigned long", 4, "unsigned"),
    0x04: ("float", 4, "float"),
    0x05: ("double", 8, "float"),
}

ID_NEXT, ID_POINTER, ID_ARRAY = 0x02, 0x10, 0x20
FUNC_PARMS, FUNC_AUTOS = 0x08, 0x80
FUNC_SIZE, FMAP_SIZE, ID_SIZE = 26, 7, 13
ATTR_IN_REGISTER = 0x20  # in the attr's top byte


class Var:
    """A parameter or local: `type` is `(name, size, encoding)` or
    `("*", base)` for a pointer to one; `reg` a register number or None;
    `offset` its offset from the entry stack pointer when it is not in a
    register."""

    def __init__(self, name, type_, reg, offset):
        self.name, self.type, self.reg, self.offset = name, type_, reg, offset


class Function:
    def __init__(self, name, offset, first_line, last_line, params, autos, frame=0, saved=()):
        self.name = name
        self.offset = offset  # in the module's code
        self.first_line, self.last_line = first_line, last_line
        self.params, self.autos = params, autos
        self.frame = frame  # `afstrt`: bytes of stack below the return address
        self.saved = list(saved)  # numbers of the registers it saves, ascending
        self.end = None  # filled by Module: where the next function starts


class Module:
    def __init__(self, base, code_size, source, functions):
        self.base, self.code_size, self.source, self.functions = base, code_size, source, functions


def _u16(b, at):
    return struct.unpack_from(">H", b, at)[0]


def _u32(b, at):
    return struct.unpack_from(">I", b, at)[0]


def _string(table, offset):
    end = table.find(b"\0", offset)
    return table[offset : end if end >= 0 else len(table)].decode("latin-1")


def _read_ids(area, at, strings):
    """The chain of IDs from `at`, ending at the first without the next
    flag, and the offset after it, or None for the offset if the chain
    cannot be followed to its end (a record of a kind this doesn't know the
    length of): what follows it is then unknown too. Variables whose type
    isn't decoded (arrays, unknown codes) are left out."""
    out = []
    while at + ID_SIZE <= len(area):
        flags = area[at]
        name = _string(strings, _u16(area, at + 3))
        (attr,) = struct.unpack_from(">I", area, at + 5)
        (where,) = struct.unpack_from(">i", area, at + 9)
        at += ID_SIZE
        if flags & ~(ID_NEXT | ID_POINTER | ID_ARRAY):
            return out, None  # an aggregate or something with a longer record
        base = BASE_TYPES.get(attr & 0xFF)
        if base is not None and not flags & ID_ARRAY:
            type_ = ("*", base) if flags & ID_POINTER else base
            in_register = bool((attr >> 24) & ATTR_IN_REGISTER)
            out.append(Var(name, type_, where if in_register else None, None if in_register else where))
        if not flags & ID_NEXT:
            return out, at
    return out, None


def parse_src6(payload):
    """The `Module` in a `SRC6` block's payload (from its base offset word),
    or None if it is not one or not the version this understands."""
    if len(payload) < 20 or payload[4:8] != b"SRC6":
        return None
    base, code_size, sym_size = _u32(payload, 0), _u32(payload, 8), _u32(payload, 12)
    name_len = _u32(payload, 16)
    area_at = 20 + name_len
    area = payload[area_at : area_at + sym_size]
    if len(area) != sym_size or sym_size < 20 or area[12:19] != b"ver6.00":
        return None
    source = payload[20 : 20 + name_len].rstrip(b"\0").decode("latin-1")
    gih, strtab, strlen = struct.unpack_from(">III", area, 0)
    strings = area[strtab : strtab + strlen]

    mask = area[gih]
    at = gih + 1
    count = 0
    if mask & 0x01:
        count = _u16(area, at)
        at += 2
    at += 4 * bin(mask & 0x3E).count("1")  # the offsets of the other lists

    functions = []
    for i in range(count):
        d, off, first = struct.unpack_from(">BIH", area, at + FMAP_SIZE * i)
        func = area[off : off + FUNC_SIZE]
        if len(func) < FUNC_SIZE:
            return None
        has = _u16(func, 0)
        params, autos = [], []
        cursor = off + FUNC_SIZE
        if has & FUNC_PARMS:
            params, cursor = _read_ids(area, cursor, strings)
        if has & FUNC_AUTOS and cursor is not None:
            autos, cursor = _read_ids(area, cursor, strings)
        mask = _u16(func, 22)
        functions.append(
            Function(
                _string(strings, _u16(func, 4)), _u32(func, 10), first, first + d, params, autos,
                frame=_u16(func, 16), saved=[r for r in range(16) if mask & (1 << r)],
            )
        )
    functions.sort(key=lambda f: f.offset)
    for i, f in enumerate(functions):
        f.end = functions[i + 1].offset if i + 1 < len(functions) else code_size
    return Module(base, code_size, source, functions)
