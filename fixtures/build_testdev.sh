#!/bin/sh
# Rebuilds fixtures/testdev from testdev.s and fixtures/testdev_slow, and fixtures/devclient, fixtures/devio and
# fixtures/devrace from devclient.c, devio.c and devrace.c. vasm and m68k-amigaos-gcc come from the AmigaPorts toolchain
# (https://github.com/AmigaPorts/m68k-amigaos-gcc); VASM and CC name them if
# they are not on the PATH.
set -e
cd "$(dirname "$0")"
"${VASM:-vasmm68k_mot}" -Fhunkexe -nosym -o testdev testdev.s
"${VASM:-vasmm68k_mot}" -Fhunkexe -nosym -DSLOW -o testdev_slow testdev.s
"${CC:-m68k-amigaos-gcc}" -O1 -m68000 -mcrt=nix20 -o devclient devclient.c
"${CC:-m68k-amigaos-gcc}" -O1 -m68000 -mcrt=nix20 -o devio devio.c
"${CC:-m68k-amigaos-gcc}" -O1 -m68000 -mcrt=nix20 -s -o devrace devrace.c
