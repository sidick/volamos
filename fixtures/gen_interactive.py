#!/usr/bin/env python3
r"""Generates fixtures/interactive: which standard handles are a console.

The exit code is the sum of 1 if `IsInteractive(Output())`, 2 if
`IsInteractive(Input())`, 4 if `IsInteractive()` of an `Open("*")`, and 8 if
that one's `Close` fails. It
writes "out\n" to `Output()`, "star\n" to the handle of `*`, closes that, and
writes "end\n" to `Output()`.

Run directly to (re)write fixtures/interactive:

    python3 fixtures/gen_interactive.py
"""

import pathlib
import sys

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from amiga_asm import CodeBuilder, DataBuilder, build_hunk_executable  # noqa: E402

HERE = pathlib.Path(__file__).resolve().parent
OUT_PATH = HERE / "interactive"

LVO_OPENLIBRARY = -552
LVO_OPEN = -30
LVO_CLOSE = -36
LVO_WRITE = -48
LVO_INPUT = -54
LVO_OUTPUT = -60
LVO_ISINTERACTIVE = -216

MODE_OLDFILE = 1005

A6 = 6
D0, D1, D2, D3, D4, D6 = 0, 1, 2, 3, 4, 6


def build_program() -> bytes:
    data = DataBuilder()
    data.cstr("dosname", "dos.library")
    data.cstr("star", "*")
    data.cstr("outtxt", "out\n")
    data.cstr("startxt", "star\n")
    data.cstr("endtxt", "end\n")

    code = CodeBuilder()

    def write(text: str, length: int) -> None:
        """Writes to the handle in D4."""
        code.move_l_d_to_d(D1, D4)
        code.move_l_label_to_d(D2, text)
        code.moveq(D3, length)
        code.jsr_disp16_a(A6, LVO_WRITE)

    def add_if_interactive(value: int) -> None:
        """D6 += value if the handle in D4 is interactive."""
        code.move_l_d_to_d(D1, D4)
        code.jsr_disp16_a(A6, LVO_ISINTERACTIVE)
        code.tst_l_d(D0)
        code.branch(CodeBuilder.BEQ, f"not{value}")
        code.moveq(D1, value)
        code.add_l_d_to_d(D6, D1)
        code.label(f"not{value}")

    code.label("start")
    code.moveq(D6, 0)
    code.move_l_abs4_to_a(A6)
    code.move_l_label_to_a(1, "dosname")
    code.moveq(D0, 0)
    code.jsr_disp16_a(A6, LVO_OPENLIBRARY)
    code.move_l_d_to_a(A6, D0)

    code.jsr_disp16_a(A6, LVO_OUTPUT)
    code.move_l_d_to_d(D4, D0)
    add_if_interactive(1)
    write("outtxt", 4)

    code.jsr_disp16_a(A6, LVO_INPUT)
    code.move_l_d_to_d(D4, D0)
    add_if_interactive(2)

    code.move_l_label_to_d(D1, "star")
    code.move_l_imm_to_d(D2, MODE_OLDFILE)
    code.jsr_disp16_a(A6, LVO_OPEN)
    code.move_l_d_to_d(D4, D0)
    add_if_interactive(4)
    write("startxt", 5)
    code.move_l_d_to_d(D1, D4)
    code.jsr_disp16_a(A6, LVO_CLOSE)
    code.tst_l_d(D0)
    code.branch(CodeBuilder.BNE, "closed")
    code.moveq(D1, 8)
    code.add_l_d_to_d(D6, D1)
    code.label("closed")

    code.jsr_disp16_a(A6, LVO_OUTPUT)
    code.move_l_d_to_d(D4, D0)
    write("endtxt", 4)

    code.move_l_d_to_d(D0, D6)
    code.rts()
    return build_hunk_executable(code, data)


def main() -> None:
    program = build_program()
    OUT_PATH.write_bytes(program)
    print(f"wrote {OUT_PATH} ({len(program)} bytes)")


if __name__ == "__main__":
    main()
