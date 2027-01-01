# switchprobe

A program that measures what it costs to switch between the 68k and the PowerPC, for issue #742:
volamos could then simulate that cost, which is high on a PowerPC card and should be low on a
PiStorm. It runs with any `powerpc.library`: WarpOS, the Sonnet library, PiStorm's (Emu68).

It runs on real hardware with PiStorm's library: see [Results](#results). Nobody has sent in a run on
a PowerPC card yet. It also runs under volamos, where a switch is a function call in the emulator, so
those times say nothing about an Amiga.

## Running it on a real Amiga

Copy `switchprobe` over, and from a Shell on an otherwise idle machine:

```
switchprobe >RAM:result.txt
```

It takes about a minute and a half. `switchprobe QUICK` takes a second or so, to see whether it
works; its times are less exact. Ctrl-C stops it after the current line.

Then send `result.txt` in (in issue #742, or as a PR adding it under `results/`), with what the
machine is: the Amiga, the card or PiStorm with its CPUs and clocks, and where its
`powerpc.library` is from.

It needs a 68020 or later, Kickstart 2.0 or later, and about 600 KB of memory. It changes no
settings, and allocates and calls only what any program with PowerPC code does.

## Reading the result

```
switchprobe 1
exec 40.68 attnflags 007f eclock 709379
powerpc.library 16.1 powerpc.library 16.1 (volamos)
ppc cpu 00010000 pvr 00090000 clock 0 bus 100000000 icache 1 dcache 1
first RunPPC     15.506 us
# test                   bytes    best us   worst us   rounds
RunPPC                       0      1.196      1.207     1024
Run68K                       0      0.569      0.598     2048
68k writes                1024      6.800      6.899      256
68k writes, RunPPC        1024      7.527      7.659      256
PPC writes                1024      0.835      0.865     2048
PPC writes, returns       1024      1.876      1.888     1024
PPC writes, Run68K        1024      1.380      1.393     1024
```

(from volamos, shortened). Times are microseconds for one round, the best and the worst of five
runs of `rounds` rounds each. A worst time far from the best means that something else was running.
A complete file ends with `# done`.

- `first RunPPC`: the very first call, for which the library makes a PowerPC task.
- `RunPPC`: a call of a PowerPC function that does nothing, there and back.
- `Run68K`: the same from PowerPC code, with a 68k function that does nothing.
- `68k writes`: the 68k writes to one longword in each 16 bytes of that many bytes.
  `68k writes, RunPPC` does that and then a `RunPPC` each round. The difference between the two,
  less a plain `RunPPC`, is what the modified data costs: the library has to write it back to
  memory, and the 68k has to fetch it again.
- `PPC writes`: PowerPC code writes to one longword in each 32 bytes. `PPC writes, returns` does so
  in a function called with `RunPPC` each round, and `PPC writes, Run68K` before a `Run68K`.

The buffers go from well within the caches to well beyond them. The time of a loop round the
calls is included; it is small beside a switch on a card, but not in an emulator.

`cpu`, `pvr`, `clock`, `bus` and the cache states are what `GetInfo` says, and some libraries leave
the clock at 0.

If a line says `failed`, a call returned an error; the other lines are still good.

## Results

| File | Machine | `RunPPC` | `Run68K` |
| --- | --- | --- | --- |
| [`emu68-pi500.txt`](results/emu68-pi500.txt) | Emu68 on a Raspberry Pi 500, `powerpc.library` 20.1 (commit `e2cd20b`) with its MMU support on, 1 January 2027 | 7.2 to 9.3 us | 8.0 to 9.5 us |

On the Pi 500, modified data costs next to nothing up to 128 KB, and about 4 us at 512 KB. That
library is still being worked on, the time of a switch with the MMU on in particular, so later
versions may differ. The result was copied from a photo of the screen.

## Building

```
./build.sh                       # needs m68k-amigaos-gcc
```

The binary is committed so that someone with a real Amiga can run it without a toolchain. The
PowerPC code is in `switchprobe.c` as instruction words, with the mnemonics beside them.
