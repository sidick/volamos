# extras

Programs and tools that are not part of the runtime but are kept with it: things to run on a real
Amiga to learn what the hardware does, so volamos can be checked against it, and the scripts that
compare the answers. Nothing here is built by `cargo` or shipped in a release.

| directory | what it is |
| --- | --- |
| [`cpuprobe/`](cpuprobe/README.md) | records how the CPU it runs on behaves (issue #668) |
| [`switchprobe/`](switchprobe/README.md) | measures the cost of switching between the 68k and the PowerPC (issue #742) |

`tools/` is for the harnesses that run in CI or against local checkouts; `fixtures/` is for the
small guest programs the tests run. `extras/` holds the programs meant for other people's
machines.
