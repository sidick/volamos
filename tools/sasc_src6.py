#!/usr/bin/env python3
"""Decoder for the SAS/C 6.x `SRC6` debug block (issue #493).

SAS/C (6.58 checked) writes symbolic debug information as a `HUNK_DEBUG`
block tagged `SRC6`, alongside the `LINE` blocks, when compiled with
`DEBUG=SYMBOL` or above. The format is not documented anywhere public;
this was reverse engineered from compiler output, with SAS's own
`dumpobj -d` (V6.50) as the oracle. See userdocs/SAS-C-Debug-Format.md.

What is decoded: the module header, the function list, the file-scope
variables (globals and statics, with where in the module's data or BSS they
live), and each function's parameters and locals: name, where it lives, and its type: the basic types,
pointers, arrays, structures (their members), and typedefs of these. Not
decoded: unions, bit-fields and member arrays, globals and function types; a
variable of a type this can't decode is left out.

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
first ID without the "next" flag. An ID is 13 bytes, plus 4 if it names a
structure or a typedef, plus a 5-byte CTX if it is an array:
    u8   flags: 0x02 next, 0x04 structure (u32 offset of its TAG follows the
         name), 0x08 "aggrn" (typedefs: the structure is the TAG right after),
         0x10 pointer to the type, 0x20 array (a CTX follows), 0x40 typedef
         (u32 offset of the typedef's ID follows the name)
    u16  ?                    u16  name
    u32  attr: low byte the type, bit 0x20 of the top byte "in a register"
    i32  where: a register number (D0-D7 = 0-7, A0-A7 = 8-15), or an offset
         from the stack pointer *as it was on entry* (where the return
         address is): -4 is the first longword below it, +4 the first
         parameter on the stack. SAS/C has no frame pointer for these.
A CTX is: u8 kind (4 = array), u32 length (0xFFFFFFFF if unspecified).

The STATS and EXTS lists the GIH locates are chains of IDs, like a
function's: the file-scope `static` variables, and the global ones (those this
module defines and those it only declares `extern`). An ID's attr tells them
apart: top byte bit 0x01 defined here, 0x02 declared only, 0x10 external
linkage, 0x80 in BSS (else in the data hunk). The ID's last field is the
variable's offset in the module's data or BSS, not a stack offset. After
linking, the module's data and BSS may sit anywhere in the executable's
hunks, and these offsets are unchanged: the base comes from the `HUNK_SYMBOL`
of an exported variable (symbol value minus offset).

A TAG is an ID-shaped record (u8 flags, u16, u16 name, u32 attr, u32 *size*)
for a structure, followed, if bit 0x10 of its flags is set, by its members.
A MEM is u8 flags (0x01 structure: u32 TAG offset follows the name, 0x04
pointer, 0x10 next), u16, u16 name, [u32], u32 attr (the type, as in an ID),
u32 byte offset in the structure.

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

ID_NEXT, ID_AGGR, ID_AGGRN, ID_POINTER, ID_ARRAY, ID_TDEF = 0x02, 0x04, 0x08, 0x10, 0x20, 0x40
ID_KNOWN = ID_NEXT | ID_AGGR | ID_AGGRN | ID_POINTER | ID_ARRAY | ID_TDEF
MEM_AGGR, MEM_POINTER, MEM_NEXT = 0x01, 0x04, 0x10
TAG_MEMBERS = 0x10
CTX_ARRAY, CTX_SIZE = 4, 5
FUNC_PARMS, FUNC_AUTOS = 0x08, 0x80
FUNC_SIZE, FMAP_SIZE, ID_SIZE = 26, 7, 13
ATTR_IN_REGISTER = 0x20  # in the attr's top byte


class Unsupported(Exception):
    """A record of a kind this doesn't know how to read."""


class Var:
    """A parameter or local. `type` is one of: `(name, size, encoding)` for a
    basic type; `("*", type)`; `("[]", type, length)` (length 0xFFFFFFFF if
    unspecified); `("struct", offset)` or `("typedef", offset)`, which
    `Types.struct` and `Types.typedef` resolve. `reg` is a register number or
    None; `offset` its offset from the entry stack pointer when it is not in
    a register."""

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


class Global:
    """A variable at file scope that this module defines: `bss` says which of
    the module's two data areas `offset` is in, `static` whether it has
    internal linkage (so no `HUNK_SYMBOL`)."""

    def __init__(self, name, type_, bss, offset, static):
        self.name, self.type, self.bss, self.offset, self.static = name, type_, bss, offset, static


class Module:
    def __init__(self, base, code_size, source, functions, types=None, globals_=()):
        self.base, self.code_size, self.source, self.functions = base, code_size, source, functions
        self.types = types  # resolves ("struct", offset) and ("typedef", offset)
        self.globals = list(globals_)


def _u16(b, at):
    return struct.unpack_from(">H", b, at)[0]


def _u32(b, at):
    return struct.unpack_from(">I", b, at)[0]


def _string(table, offset):
    end = table.find(b"\0", offset)
    return table[offset : end if end >= 0 else len(table)].decode("latin-1")


class Types:
    """Structures and typedefs of one module, read from the symbol area on
    demand; `check` says whether a type can be fully described."""

    def __init__(self, area, strings):
        self.area, self.strings = area, strings
        self._structs, self._typedefs = {}, {}

    def _read(self, at, member=False, tag=False):
        """One ID, TAG or MEM record at `at`: `(flags, name, extra, attr,
        last, length, array_length)` where `extra` is the u32 after the name
        if the flags say there is one and `length` the record's size,
        including a following CTX."""
        area = self.area
        if at + ID_SIZE > len(area):
            raise Unsupported("record past the end of the symbol area")
        flags = area[at]
        extra_flag = MEM_AGGR if member else ID_AGGR | ID_TDEF
        if tag:  # a TAG's flags mean something else: no extra word, no CTX
            extra_flag = 0
        elif flags & ~(MEM_AGGR | MEM_POINTER | MEM_NEXT if member else ID_KNOWN):
            raise Unsupported(f"flags {flags:#x}")
        name = _string(self.strings, _u16(area, at + 3))
        p = at + 5
        extra = None
        if flags & extra_flag:
            extra = _u32(area, p)
            p += 4
        attr = _u32(area, p)
        (last,) = struct.unpack_from(">i", area, p + 4)
        p += 8
        count = None
        if not member and not tag and flags & ID_ARRAY:
            if p + CTX_SIZE > len(area) or area[p] != CTX_ARRAY:
                raise Unsupported("array context")
            count = _u32(area, p + 1)
            p += CTX_SIZE
        return flags, name, extra, attr, last, p - at, count

    def _type(self, flags, attr, extra, count, member, following):
        """The type an ID or MEM record describes."""
        aggr, pointer, array, tdef, aggrn = (
            (MEM_AGGR, MEM_POINTER, 0, 0, 0) if member else (ID_AGGR, ID_POINTER, ID_ARRAY, ID_TDEF, ID_AGGRN)
        )
        if tdef and flags & tdef:
            t = ("typedef", extra)
        elif flags & aggr:
            t = ("struct", extra)
        elif aggrn and flags & aggrn:
            t = ("struct", following)  # a typedef of the structure that follows it
        else:
            t = BASE_TYPES.get(attr & 0xFF)
            if t is None:
                raise Unsupported(f"type code {attr & 0xFF:#x}")
        if flags & pointer and array and flags & array:
            raise Unsupported("array of pointers")
        if flags & pointer:
            t = ("*", t)
        if array and flags & array:
            t = ("[]", t, count)
        return t

    def variable(self, at):
        """`(Var-ready fields, length)` for the ID at `at`."""
        flags, name, extra, attr, where, length, count = self._read(at)
        t = self._type(flags, attr, extra, count, False, at + length)
        self.check(t)
        return flags, name, attr, where, t, length

    def typedef(self, offset):
        """`(name, type)` of the typedef ID at `offset`."""
        if offset not in self._typedefs:
            flags, name, extra, attr, _, length, count = self._read(offset)
            self._typedefs[offset] = (name, self._type(flags, attr, extra, count, False, offset + length))
        return self._typedefs[offset]

    def struct(self, offset):
        """`(name, size, [(member name, type, byte offset), ...])` of the TAG at `offset`."""
        if offset in self._structs:
            return self._structs[offset]
        flags, name, _, _, size, length, _ = self._read(offset, tag=True)
        members = []
        at = offset + length
        while flags & TAG_MEMBERS:
            mflags, mname, extra, attr, moffset, mlength, _ = self._read(at, member=True)
            members.append((mname, self._type(mflags, attr, extra, None, True, 0), moffset))
            at += mlength
            if not mflags & MEM_NEXT:
                break
        self._structs[offset] = (name, size, members)
        return self._structs[offset]

    def check(self, t, seen=None):
        """Raises Unsupported unless `t` and everything it refers to decodes."""
        seen = seen if seen is not None else set()
        if t[0] in ("*", "[]"):
            self.check(t[1], seen)
        elif t[0] in ("struct", "typedef") and t not in seen:
            seen.add(t)  # structures can contain pointers to themselves
            if t[0] == "struct":
                for _, member_type, _ in self.struct(t[1])[2]:
                    self.check(member_type, seen)
            else:
                self.check(self.typedef(t[1])[1], seen)


def _read_ids(types, area, at, strings):
    """The chain of IDs from `at`, ending at the first without the next
    flag, and the offset after it, or None for the offset if the chain
    cannot be followed to its end (a record of a kind this doesn't know the
    length of): what follows it is then unknown too. Variables whose type
    this can't describe are left out."""
    out = []
    while True:
        try:
            flags, name, attr, where, t, length = types.variable(at)
        except (Unsupported, struct.error):
            # Is it at least a record whose length is known? Then skip it
            # and go on; otherwise the rest of the chain is lost.
            try:
                flags, _, _, _, _, length, _ = types._read(at)
            except (Unsupported, struct.error):
                return out, None
            at += length
            if not flags & ID_NEXT:
                return out, at
            continue
        at += length
        in_register = bool((attr >> 24) & ATTR_IN_REGISTER)
        out.append(Var(name, t, where if in_register else None, None if in_register else where))
        if not flags & ID_NEXT:
            return out, at


ATTR_DEFINED, ATTR_EXTERNAL, ATTR_BSS = 0x01, 0x10, 0x80  # bits of an ID's top attr byte
GIH_STATS, GIH_EXTS = 0x08, 0x10


def _read_globals(types, area, at, static):
    """The file-scope variables defined by the chain of IDs at `at`."""
    out = []
    while True:
        try:
            flags, name, attr, offset, t, length = types.variable(at)
        except (Unsupported, struct.error):
            try:
                flags, _, _, _, _, length, _ = types._read(at)
            except (Unsupported, struct.error):
                return out
            at += length
            if not flags & ID_NEXT:
                return out
            continue
        at += length
        top = attr >> 24
        if top & ATTR_DEFINED:
            out.append(Global(name, t, bool(top & ATTR_BSS), offset, static))
        if not flags & ID_NEXT:
            return out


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
    lists = {}
    for bit in (0x02, 0x04, 0x08, 0x10, 0x20):  # TAGS, TDEFS, STATS, EXTS, PPS, in this order
        if mask & bit:
            lists[bit] = _u32(area, at)
            at += 4

    types = Types(area, strings)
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
            params, cursor = _read_ids(types, area, cursor, strings)
        if has & FUNC_AUTOS and cursor is not None:
            autos, cursor = _read_ids(types, area, cursor, strings)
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
    globals_ = []
    for bit, static in ((GIH_STATS, True), (GIH_EXTS, False)):
        if bit in lists:
            globals_ += _read_globals(types, area, lists[bit], static)
    return Module(base, code_size, source, functions, types, globals_)
