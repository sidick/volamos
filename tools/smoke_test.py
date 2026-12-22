#!/usr/bin/env python3
"""Runs a built volamos binary on the machine it is for, and checks that it
works: its version, the fixture corpus of `compare_vamos.py`, and a loop hot
enough to be compiled, each with and without `--jit`.

The release builds every platform's binary on one Linux runner
(`.github/workflows/binaries.yml`), so this is the first time each is run.
It tests the file that is published, not a separate build of the same
source, and it needs nothing but Python and this repository. The unit and
end-to-end tests are `cargo test`'s and run in `ci.yml`; what can go wrong
here is the build and the platform: linking, code signing, executable
memory for the JIT, paths.

## Usage

    python3 tools/smoke_test.py --volamos PATH [--version X.Y.Z]

Exits non-zero if anything differs from what is expected.
"""

from __future__ import annotations

import argparse
import struct
import subprocess
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from compare_vamos import CORPUS, FIXTURES, normalize, run_one  # noqa: E402

# fixture name -> (stdout, exit code). `compare_vamos.py` checks these
# answers against another implementation; here they are only repeated.
EXPECTED = {
    "echoargs": ("foo bar \n", 0),
    "filetest": ("hello from filetest\n", 0),
    "dirtest": ("Beta.txt\nalpha.txt\ngamma\nsub", 0),
    "exectest": ("exec ok\n", 0),
    "systest": ("sys arg \nafter system\n", 42),
    "runcmdtest": ("run cmdafter runcommand\n", 43),
}

# Counts D0 up to 1,000,000 and returns its low 7 bits.
HOT_LOOP = [
    0x7000,  # MOVEQ #0,D0
    0x223C, 0x000F, 0x4240,  # MOVE.L #1000000,D1
    0x5280,  # ADDQ.L #1,D0
    0x5381,  # SUBQ.L #1,D1
    0x66FA,  # BNE.S *-4
    0x0280, 0x0000, 0x007F,  # ANDI.L #$7F,D0
    0x4E75,  # RTS
    0x4E71,  # NOP, to a whole longword
]  # fmt: skip
HOT_LOOP_RESULT = 1_000_000 & 0x7F


def write_hot_loop(path: Path) -> None:
    """`HOT_LOOP` as an executable of one code hunk."""
    longs = len(HOT_LOOP) // 2
    header = struct.pack(">8L", 0x3F3, 0, 1, 0, 0, longs, 0x3E9, longs)
    code = struct.pack(f">{len(HOT_LOOP)}H", *HOT_LOOP)
    path.write_bytes(header + code + struct.pack(">L", 0x3F2))


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--volamos", required=True, help="path to the binary to test")
    parser.add_argument("--version", help="the version it must report")
    args = parser.parse_args()

    binary = str(Path(args.volamos).resolve())
    failures = 0

    def check(name: str, run, expected) -> None:
        nonlocal failures
        # A binary that cannot be started, or hangs, is one failure in the
        # list and not the end of it.
        try:
            got = run()
        except (OSError, subprocess.SubprocessError, UnicodeDecodeError) as error:
            got = error
        if got == expected:
            print(f"PASS  {name}")
        else:
            failures += 1
            print(f"FAIL  {name}\n    expected: {expected!r}\n    got:      {got!r}")

    if args.version:
        check(
            "--version",
            lambda: subprocess.run(
                [binary, "--version"], capture_output=True, text=True, timeout=30
            ).stdout.strip(),
            f"volamos {args.version}",
        )

    for mode in ("--no-jit", "--jit"):
        command = [binary, "--no-config", mode]
        for fixture, guest_args, setup in CORPUS:
            with tempfile.TemporaryDirectory(prefix=f"smoke-{fixture}-") as tmp:
                test_dir = setup(Path(tmp)) if setup else None

                def run():
                    stdout, code = run_one(command, FIXTURES / fixture, guest_args, test_dir)
                    return normalize(fixture, stdout), code

                check(f"{fixture} {mode}", run, EXPECTED[fixture])
        with tempfile.TemporaryDirectory(prefix="smoke-hotloop-") as tmp:
            program = Path(tmp) / "hotloop"
            write_hot_loop(program)
            check(
                f"hot loop {mode}",
                lambda: run_one(command, program, [], None),
                ("", HOT_LOOP_RESULT),
            )

    if failures:
        print(f"\n{failures} failure(s)", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
