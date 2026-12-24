# cyclebench -- decode cycles, ours against C, in one process

`main.rs` times up to three builds of rusty_zstd (`a`, `b`, `c`) and C zstd
1.5.7 (its Windows DLL) on the same frames, taking turns, in CPU cycles of the
calling thread (`QueryThreadCycleTime`), so time lost to other programs does
not count. Build it as a scratch crate with three renamed path dependencies
(give each copy its own version number) and fix the paths at the top. Frames:
`zstd -3 --no-check -c < file`.

**Make `c` a second copy of `b`, then run again with the two swapped.** Two
identical builds have read 10% apart on a busy PC: cycles still move with cache
and hyperthread neighbours. And slot `a` is about 1.3% faster than the others
whatever is in it, which copies in `b` and `c` cannot show. Timed one way round,
an idea worth 1.6% read as nothing and was dropped. The geometric mean of both
orders cancels it; a change is real when that repeats on another core.

## Decode against C, 2026-12-23 (2 MiB silesia heads, L3): 129%

0.5.2 was at 55%, the best Rust loop at 82%, the first `seqasm.rs` at 93%. C is
its official Windows DLL: gcc 14.2, its own Huffman assembly included.

**The README's decode table (122%)** is the same program with wider input: 8 MiB
heads of six files at L1, L3, L9 and L19, a 9 MiB output buffer, and the final
code in all three slots, averaged. The PC was busy, so instead of one long run
it is 14 runs of a few seconds on each of two cores, spread over 13 minutes,
keeping each decoder's best: other programs only add cycles. A single longer run
that evening had cells 21% apart between the cores; this way they are within 6%.

x-ray at L1 (81%) is 99.8% Huffman literals, one sequence per 3,000 bytes. It
times the four-stream Huffman loop against C's assembly and nothing else.

Measured in the Rust loop and not kept, all with correct output:

| idea | result |
|---|---|
| decode 64 sequences, then copy them (two loops) | -10% |
| libzstd's 8-byte table entries | -7.5% with the above, +3.9% instructions |
| bit reader by value, out of memory | -4% |
| branch-free offset history | +16% nci, -12% dickens: a dispatch, not a win |
| hot loop with all bounds pre-checked, C's copy structure | +2% to +4% on a busy PC, -2% on a quiet one |
| long copies out of line; raw literals in place; no zeroing | inside the noise |

The Rust loop was stuck on register allocation: LLVM kept the bit word, its
pointer and the three table entries on the stack across a sequence, about 5
cycles a round trip on the path the next sequence waits for. Assembly removed
that.

What then took `seqasm.rs` from 93% to 129% (each on its own, all files unless
named):

| change | gain |
|---|---|
| short lengths read from the code itself, offset history in one register, limits compared in memory | +16% |
| shorter chain between offset entries: 13 cycles to 11; loop start on 64 bytes | dickens +8% |
| output guess an eighth larger, so the last block does not move the output | dickens: a fifth of its time |
| tables in one pass, then straight from their description | rows about +10%, mozilla +4% |
| the loop runs to the end of the stream and of the literals | rows +5% |
| offsets 1 to 15 copied by a shuffle | rows +5%, samba +2% |
| a second body for long lengths, 64 bytes at once | +1.3%, nci +4% |
| table entries hold byte offsets | +0.5% |

And what did not:

| idea | result |
|---|---|
| all fields from one shift, a 10-cycle chain | dickens +2.5%, nci -2.8%, 0% on average: the length branch waits longer |
| that, with repeat codes marked in the entry | worse: dickens loses its gain |
| bit counts of all three tables added up beforehand | -1% to -2% |
| literals 32 at a time, last 16 first | rows -1% to -3% |

**The count of instructions is not the limit.** Large files are bound by the
chain above and by mispredicted branches, so a change is worth timing when it
shortens a chain or settles a branch sooner. What is left is outside the loop:
Huffman literals and per-frame setup are two thirds of a 1 KiB row.
