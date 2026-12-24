# cyclebench -- decode cycles, ours against C, in one process

`main.rs` times up to three builds of rusty_zstd (`a`, `b`, `c`) and C zstd
1.5.7 (its Windows DLL) on the same frames, taking turns, in CPU cycles of the
calling thread (`QueryThreadCycleTime`), so time lost to other programs does
not count. Build it as a scratch crate with three renamed path dependencies
(give each copy its own version number) and fix the paths at the top. Frames:
`zstd -3 --no-check -c < file`.

**Make `c` a second copy of `a` or `b`.** Two identical builds have read 10%
apart on a busy PC: cycles still move with cache and hyperthread neighbours. A
change is real when both copies agree and it repeats on another core.

## Decode against C, 2026-12-23 (2 MiB silesia heads, L3): about 81%

Measured and not kept, all with correct output:

| idea | result |
|---|---|
| decode 64 sequences, then copy them (two loops) | -10% |
| libzstd's 8-byte table entries | -7.5% with the above, +3.9% instructions |
| bit reader by value, out of memory | -4% |
| branch-free offset history | +16% nci, -12% dickens: a dispatch, not a win |
| hot loop with all bounds pre-checked, C's copy structure | +2% to +4% on a busy PC, -2% on a quiet one |
| long copies out of line; raw literals in place; no zeroing | inside the noise |

What is left is register allocation: LLVM keeps the bit word, its pointer and
the three table entries on the stack across a sequence, about 5 cycles a round
trip on the path the next sequence waits for. Rearranging the Rust moved the
spills and did not remove them. Next: hand-written assembly for that loop.
