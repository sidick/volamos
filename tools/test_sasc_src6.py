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
    where = f"reg{var.reg}" if var.reg is not None else f"sp{var.offset:+d}"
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
                "c1:char@sp-4", "c2:unsigned char@sp-56", "s1:short@sp-60",
                "s2:unsigned short@sp-64", "i1:int@sp-68", "i2:unsigned int@sp-8",
                "l1:long@sp-12", "l2:unsigned long@sp-16", "f1:float@sp-20",
                "d1:double@sp-28", "p1:int*@sp-32", "p2:char*@sp-36",
            ],
            "the array `arr` is located but not decoded, so it is left out",
        )

    def test_frame_size_and_saved_registers_come_from_the_function_record(self):
        (main,) = s.parse_src6(data.G).functions
        self.assertEqual((main.frame, main.saved), (16, [5, 6, 7, 13]))
        two, main = s.parse_src6(data.D).functions
        self.assertEqual((two.frame, two.saved, main.frame, main.saved), (4, [7], 0, []))
        (t_main,) = s.parse_src6(data.T).functions
        self.assertEqual((t_main.frame, t_main.saved), (68, []), "stack locals, no saved registers")

    def test_an_id_of_a_kind_with_a_longer_record_ends_the_chain_and_what_follows(self):
        area_at = 20 + 8  # the base word, tag, sizes, name length and the 8-byte name
        mangled = bytearray(data.D)
        id_at = area_at + 58  # `two`'s parameter `n`
        self.assertEqual(mangled[id_at] & 0xFF, 0)
        mangled[id_at] |= 0x40  # a flag this doesn't know
        two, main = s.parse_src6(bytes(mangled)).functions
        self.assertEqual((two.params, two.autos), ([], []), "left out, not decoded as something else")
        self.assertEqual(main.name, "main", "the other function is still found")

    def test_something_that_is_not_a_version_6_block_is_not_decoded(self):
        self.assertIsNone(s.parse_src6(b"\0\0\0\0LINE" + bytes(40)))
        mangled = bytearray(data.A)
        mangled[mangled.index(b"ver6.00")] = ord("x")
        self.assertIsNone(s.parse_src6(bytes(mangled)))
        self.assertIsNone(s.parse_src6(data.A[:30]), "a truncated block")


if __name__ == "__main__":
    unittest.main()
