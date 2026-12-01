#!/usr/bin/env python3
"""Tests for sasc_src6.py (issue #493). The blocks are real SAS/C 6.58
output (sasc_src6_data.py); the expected values are what SAS's own
`dumpobj -d` printed for them. Run with `python3 tools/test_sasc_src6.py`.
"""

import os
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import sasc_src6 as s  # noqa: E402
import sasc_src6_data as data  # noqa: E402


def describe(var):
    kind = var.type[0] if var.type[0] != "*" else var.type[1][0] + "*"
    where = f"reg{var.reg}" if var.reg is not None else f"A5{var.offset:+d}"
    return f"{var.name}:{kind}@{where}"


class Src6(unittest.TestCase):
    def test_the_smallest_program_has_one_function_and_no_variables(self):
        m = s.parse_src6(data.A)
        self.assertEqual((m.base, m.code_size, m.source), (0, 12, "WORK:a.c"))
        (main,) = m.functions
        self.assertEqual((main.name, main.offset, main.end, main.first_line, main.last_line), ("main", 0, 12, 3, 4))
        self.assertEqual((main.params, main.autos), ([], []))

    def test_a_static_function_is_named_and_its_extent_runs_to_the_next(self):
        m = s.parse_src6(data.D)
        two, main = m.functions
        self.assertEqual((two.name, two.offset, two.end), ("two", 0, 0x16))
        self.assertEqual((main.name, main.offset, main.end), ("main", 0x16, 0x2C))
        self.assertEqual([describe(v) for v in two.params], ["n:int@reg7"])

    def test_register_variables_say_which_register(self):
        (main,) = s.parse_src6(data.G).functions
        self.assertEqual(
            [describe(v) for v in main.autos],
            ["c:char@reg7", "s:short@reg6", "l:long@reg5", "p:char*@reg13"],
        )

    def test_stack_variables_are_offsets_from_a5_and_every_basic_type_decodes(self):
        (main,) = s.parse_src6(data.T).functions
        self.assertEqual(
            [describe(v) for v in main.autos],
            [
                "c1:char@A5-4", "c2:unsigned char@A5-56", "s1:short@A5-60",
                "s2:unsigned short@A5-64", "i1:int@A5-68", "i2:unsigned int@A5-8",
                "l1:long@A5-12", "l2:unsigned long@A5-16", "f1:float@A5-20",
                "d1:double@A5-28", "p1:int*@A5-32", "p2:char*@A5-36",
            ],
            "the array `arr` is located but not decoded, so it is left out",
        )

    def test_something_that_is_not_a_version_6_block_is_not_decoded(self):
        self.assertIsNone(s.parse_src6(b"\0\0\0\0LINE" + bytes(40)))
        mangled = bytearray(data.A)
        mangled[mangled.index(b"ver6.00")] = ord("x")
        self.assertIsNone(s.parse_src6(bytes(mangled)))
        self.assertIsNone(s.parse_src6(data.A[:30]), "a truncated block")


if __name__ == "__main__":
    unittest.main()
