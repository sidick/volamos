#!/bin/sh
# Builds switchprobe with Bebbo's m68k-amigaos-gcc. The PowerPC code in it is raw words, so no
# PowerPC toolchain is needed. The binary is committed, so that someone with a real Amiga can run
# it without a toolchain.
set -e
cd "$(dirname "$0")"
export PATH=/opt/m68k-amigaos-gcc-16.2/bin:$PATH
m68k-amigaos-gcc -noixemul -O2 -m68020 -Wall -Wextra -s -o switchprobe switchprobe.c
