# SAS/C Debug Information

What SAS/C 6.x writes into an executable's `HUNK_DEBUG` blocks, how volamos
uses it, and how to debug a SAS/C program with source lines, named static
functions and variables under [`--gdbserver`](CLI-Reference.md#-gdbserver-addrport).

The `LINE` block is documented in the RKRM (AmigaDOS, *Hunk Debug
Syntax*). The `SRC6` block, which carries the functions, parameters and
locals, **is not documented anywhere public that we could find**. What is
below was reverse engineered from SAS/C 6.58's output, with SAS's own
`dumpobj -d` (V6.50) as the oracle, and is the work of this project: if you
know a primary source, please say so in
[issue #493](https://github.com/sidick/volamos/issues/493).

## Debugging a SAS/C program in gdb

The `m68k-amigaos-gdb` of m68k-amigaos-gcc reads gcc's stabs and not these
blocks. `tools/hunk2dwarf.py` in the repository (Python 3, no dependencies)
converts them into an ELF with DWARF information that gdb loads as a symbol
file. Compile with `DEBUG=SYMBOL` or `FULL` for functions and variables
(`DEBUG=LINE` gives lines only), link with `ADDSYM` and without `NODEBUG`:

```console
$ sc prog.c DEBUG=FULL
$ slink LIB:c.o prog.o TO prog LIB LIB:sc.lib LIB:amiga.lib ADDSYM
$ tools/hunk2dwarf.py prog -o prog.elf --map WORK:=/home/me/src
prog.elf: 70 line entries, 56 functions, 4 variables from 1 SRC6 module(s)
$ volamos --gdbserver 2345 prog
```

and in another terminal:

```console
$ m68k-amigaos-gdb prog
(gdb) target remote :2345
(gdb) source prog.elf.gdb
(gdb) break triple
Breakpoint 1 at 0x38a4: file prog.c, line 2.
(gdb) continue
Breakpoint 1, triple (n=2) at prog.c:2
(gdb) bt
#0  triple (n=2) at prog.c:2
#1  0x000038e2 in main () at prog.c:11
(gdb) up
(gdb) info locals
i = 2
total = 3
```

That works for static functions (`triple` above is `static`, so it has no
`HUNK_SYMBOL`), `info args` and `info locals`, `print` of parameters and
locals, `backtrace`, `up`/`down`, `finish`, and `next`/`step` by source line.
It does not yet cover: structures, unions and arrays (a variable of such a
type is left out), typedefs and struct members, globals and statics
(gdb still has the program's `HUNK_SYMBOL` names for them), or
code optimised so that a variable moves between registers.

## The blocks

A `HUNK_DEBUG` is `$000003F1`, a size in longwords and a payload whose first
longword is a base offset (added by the linker to the module's offsets). SAS/C
puts a four-letter tag next; the ones it writes:

| Tag | Content |
| --- | --- |
| `LINE` | file name, then `(line, offset)` pairs: see below |
| `SRC6` | symbolic information, `DEBUG=SYMBOL` and above: see below |
| `HEAD` | a directory of the module's other debug blocks (`HEADDBGV01`) |
| `OPTS` | the compiler options (`sizeof(int)`, library code, math) |

A `LINE` block is the tag, the file name's length in longwords and the name,
then pairs of longwords. Each word is **a dummy byte and a 24-bit value**
(RKRM): mask the top byte. A SAS/C 6.50+ module can also carry a `LINE`
block with a zero base and zero first offsets (for a file named `c`, say),
which tools skip (FindHit does).

## The SRC6 block

All values are big-endian. After the base offset and the tag `SRC6`:

| Field | Size | |
| --- | --- | --- |
| code size | u32 | of the module |
| symbol area size | u32 | |
| name length | u32 | of the source file name, padded to a longword |
| name | | the file name as the compiler saw it |
| symbol area | | `symbol area size` bytes: the rest |

All the offsets below are **relative to the start of the symbol area**.

### Header, 20 bytes

| Offset | Size | |
| --- | --- | --- |
| 0 | u32 | offset of the GIH |
| 4 | u32 | offset of the string table |
| 8 | u32 | length of the string table |
| 12 | 8 | `ver6.00` and a NUL |

The string table is NUL-terminated names, starting with an empty one, so an
offset of 0 means "no name". It holds every name in the module in order of
appearance: typedefs, struct tags and members, globals, then the functions,
parameters and locals.

### GIH (global info header)

| Size | |
| --- | --- |
| u8 | mask: bit 0 FUNC, 1 TAGS, 2 TDEFS, 3 STATS, 4 EXTS, 5 PPS |
| u16 | the number of functions, if bit 0 is set |
| u32 each | the offset of that list, for each of bits 1 to 5 that is set, in bit order |

The function map follows immediately: one **FMAP** per function.

### FMAP, 7 bytes

| Size | |
| --- | --- |
| u8 | last line − first line |
| u32 | offset of the function's FUNC record |
| u16 | first line |

### FUNC, 26 bytes

| Offset | Size | |
| --- | --- | --- |
| 0 | u16 | what follows the record: `0x08` parameters, `0x80` locals (more bits for aggregates and others) |
| 2 | u16 | not yet understood |
| 4 | u16 | name (offset into the string table) |
| 6 | u32 | attr (`0x11200002` for an external function, `0x01200002` for a static one) |
| 10 | u32 | the function's code offset in the module |
| 14 | u16 | not yet understood |
| 16 | u16 | `afstrt` (dumpobj's name): the bytes of stack the function uses below its return address, the saved registers and the stack locals together (16 for four saved registers, 68 for 68 bytes of locals) |
| 18 | u16 | not yet understood |
| 20 | u16 | `prmsiz`: bytes of parameters on the stack |
| 22 | u16 | registers saved: bit *n* is D0-D7, A0-A7 as 0-15 |
| 24 | u16 | floating-point registers saved |

The parameters, then the locals, follow as **ID** records, each chain ending
at the first ID without the "next" flag.

### ID, 13 bytes

| Offset | Size | |
| --- | --- | --- |
| 0 | u8 | flags: `0x02` next, `0x10` pointer to the type, `0x20` array |
| 1 | u16 | not yet understood |
| 3 | u16 | name |
| 5 | u32 | attr: the **type** in the low byte, and bit `0x20` of the top byte if it **lives in a register** |
| 9 | i32 | the register number (D0-D7 = 0-7, A0-A7 = 8-15), or a signed offset from A5, the frame pointer |

Types (the attr's low byte; `0x08` is added for unsigned):

| Code | Type | Code | Type |
| --- | --- | --- | --- |
| `0x00` | char | `0x02` | int (32 bits) |
| `0x81` | short | `0x82` | long |
| `0x04` | float | `0x05` | double |

`int` and `long` are both 32 bits here but are distinct types. The `OPTS`
block records `sizeof(int)` for the module.

An ID that is an array is followed by a `CTX` record (5 bytes: a kind byte
and a u32 length) after its chain. An ID for a structure, and a `MEM` (struct
member), `TAG`, `PPS` and the global `ID`s have longer records (extra fields
for the aggregate, `aggr`, and `field`); they are located by the GIH offsets
but not decoded.

### Where the registers went

SAS/C passes the first parameters on the stack and loads them into registers in
the prologue, keeps locals in registers where it can (D7 downwards, then A5
and further), and uses `link a5` only for a function with stack locals.
A small function has no frame pointer at all: a stack check, then
`movem.l regs,-(sp)`, the body, `movem.l (sp)+,regs`, `rts`. gdb cannot find
the caller from that, so `hunk2dwarf.py` reads each function's prologue
(`link a5` and the register push) and writes the call-frame information that
describes it.

## Checking a build with dumpobj

SAS's own `dumpobj -d` prints all of this in readable form, and runs under
volamos:

```console
$ volamos -V WORK:. SC:c/dumpobj -d WORK:prog.o
H_DEBUG record   size = 104
Offset:0 Type: SRC6    Name: WORK:prog.c
Codesize:44  Symsize:128
   0--HEADER-- ver6.00  gih97  strtab114 strlen12

  97--GIH : FUNC:2
-FUNCTION LIST-
 100--FMAP: off32  flno3 llno4
  32--FUNC: two  parms attr0x1200002
          : afstrt4 prmsiz4 reg0x80 freg0x0
  58--ID  : n   attr0x28000002 offset7
 107--FMAP: off71  flno7 llno8
  71--FUNC: main attr0x11200002
          : afstrt0 prmsiz0 reg0x0 freg0x0
```

The numbers before each record are the offsets used above. Without `-d` it
lists only that a debug record exists.

## Sources and tests

- RKRM: AmigaDOS, *Hunk Debug Syntax* (the `LINE` block and the 24-bit
  words). Michael Sinz's `findhit.c` (Enforcer) reads `LINE` and the older SAS/C
  5.x `SRC ` block, and confirms the 24-bit masking and the 6.50 quirk.
- The `SRC6` layout: reverse engineered here, with `dumpobj -d` as the
  oracle. `tools/sasc_src6.py` is the decoder, and its tests
  (`tools/test_sasc_src6.py`) use real SAS/C 6.58 blocks and the values
  `dumpobj` printed for them.
- Not found anywhere public: a description of `SRC6`, `HEAD` or the
  symbolic records. amitools, vasm, vlink and the gcc tools handle `LINE` only.
