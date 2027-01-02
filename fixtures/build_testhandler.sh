#!/bin/sh
# Rebuilds the testhandler, handlerstart, packetcalls, iconcalls, buffills, flushargs, cmdline, syslines, systreams, sysfail, sysnone, sysmore, sysasync, sysshell, dircalls, assigncalls, runcalls and noscreen fixtures with m68k-amigaos-gcc
# (https://github.com/AmigaPorts/m68k-amigaos-gcc), which CC names if it is
# not on the PATH.
set -e
cd "$(dirname "$0")"
CC="${CC:-m68k-amigaos-gcc}"
"$CC" -O1 -m68000 -fno-toplevel-reorder -nostdlib -s -o testhandler testhandler.c -lgcc
"$CC" -O1 -m68000 -mcrt=nix20 -s -o handlerstart handlerstart.c
"$CC" -O1 -m68000 -mcrt=nix20 -s -o packetcalls packetcalls.c
"$CC" -O1 -m68000 -mcrt=nix20 -s -Wno-incompatible-pointer-types -o iconcalls iconcalls.c
"$CC" -O1 -m68000 -mcrt=nix20 -s -o buffills buffills.c
"$CC" -O1 -m68000 -mcrt=nix20 -s -o flushargs flushargs.c
"$CC" -O1 -m68000 -mcrt=nix20 -s -o cmdline cmdline.c
"$CC" -O1 -m68000 -mcrt=nix20 -s -o syslines syslines.c
"$CC" -O1 -m68000 -mcrt=nix20 -s -o systreams systreams.c
"$CC" -O1 -m68000 -mcrt=nix20 -s -o sysfail sysfail.c
"$CC" -O1 -m68000 -mcrt=nix20 -s -o sysnone sysnone.c
"$CC" -O1 -m68000 -mcrt=nix20 -s -o sysmore sysmore.c
"$CC" -O1 -m68000 -mcrt=nix20 -s -o sysasync sysasync.c
"$CC" -O1 -m68000 -mcrt=nix20 -s -o sysshell sysshell.c
"$CC" -O1 -m68000 -mcrt=nix20 -s -o dircalls dircalls.c
"$CC" -O1 -m68000 -mcrt=nix20 -s -o assigncalls assigncalls.c
"$CC" -O1 -m68000 -mcrt=nix20 -s -o runcalls runcalls.c
"$CC" -O1 -m68000 -mcrt=nix20 -s -o noscreen noscreen.c
