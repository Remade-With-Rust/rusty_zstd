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

**The README's decode table (122% for 0.5.3, 132% for 0.5.4)** is the same program with wider input: 8 MiB
heads of six files at L1, L3, L9 and L19, a 9 MiB output buffer, and the final
code in all three slots, averaged. The PC was busy, so instead of one long run
it is 14 runs of a few seconds on each of two cores, spread over 13 minutes,
keeping each decoder's best: other programs only add cycles. A single longer run
that evening had cells 21% apart between the cores; this way they are within 6%.

x-ray at L1 is 99.8% Huffman literals, one sequence per 3,000 bytes. It times
the four-stream Huffman loop against C's assembly and nothing else: 81% for
0.5.3, 147% for 0.5.4. How is at the end of this file.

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

## Huffman literals, 2026-12-24 (`hufasm.rs`)

A stream's next lookup waits for a shift, a load and a shift: 7.2 cycles measured
with one lane, 7.5 with four, 7.7 with all the work of a decoder added. So a loop
that does one step a lane every 8 cycles is done, and only two things are left to
gain: symbols per step, and the wait for a refill.

Cycles per literal byte on real sections, tables ready, one quiet P-core. "Late"
loads the refill when the bits are used up, as C does; "early" loads the bytes
below the window, whose address is known a group before.

| literals of | 11 bits, 2 symbols, late | early | 11 bits, 3 | 12 bits, 3 | 13 bits, 3 | 14 bits, 3 |
|---|---:|---:|---:|---:|---:|---:|
| x-ray L1 | 2.37 | 2.23 | 2.32 | 1.98 | **1.58** | 1.52 |
| x-ray L19 | 2.63 | **2.32** | 2.33 | 2.38 | 2.45 | 3.04 |
| dickens L1 | 1.45 | 1.25 | 1.19 | 1.18 | **1.08** | 1.18 |
| mozilla L1 | 2.22 | 1.97 | 1.95 | **1.85** | **1.85** | 2.05 |
| samba L1 | 1.69 | 1.48 | 1.44 | **1.32** | 1.36 | 1.49 |
| nci L1 | 1.43 | 1.28 | 1.10 | **1.00** | 1.12 | 1.41 |
| xml L1 | 1.49 | 1.34 | 1.31 | **1.22** | 1.24 | 1.42 |

That is the loop. From L3 up a section has 1,400 to 6,000 literals and its table
costs as much as its streams, so the rest of the gain is in the build:

| change | effect |
|---|---|
| table stamped out of smaller ones, never slot by slot | 2,500 to 8,500 cycles a table; the two-symbol table took 11,000 to 16,000 |
| counting sort of the symbols in four lanes | part of the above: about 500 cycles, was 1,000 |
| eight weights a reload when the tree is read | 7 cycles a weight, was 11 |
| the lane of a stream that has ended doubles another; fewer branches in the tail | mozilla L1: tails 12,088 cycles a section to 3,235, of about 50,000 |
| width by section size and bits per symbol, not one for all | within 4% of the best width on every file |

In whole frames, 0.5.3 against 0.5.4 in one program, best of 3 short runs on each
of two cores: +19% at L1 (x-ray +82%), +8% at L3 (x-ray +36%), +3% at L9, +2% at
L19, where samba lost 1.4%. Frames of 4 KiB to 16 KiB gain up to 60%, those up to
3 KiB 0% to 16%; x-ray cut into 1,536 bytes loses 4%.

What did not pay:

| idea | result |
|---|---|
| 14 bits | the last column; only x-ray L1 gains |
| prefetching input, or input and output | 0% to -5% |
| a narrower table on cores with 32 KiB of L1 data cache | x-ray L1 on such a core: 1.86 with 13 bits, 2.13 with 12 |
| the wide table below 1,536 literals | x-ray rows of 1 KiB lose 9% |

**A shift by a 64-bit immediate is slow on Golden Cove.** `mov rbx, 3` in its
64-bit form makes every `shrx`/`shlx` by `rbx` take 3 cycles, not 1, until `rbx`
is written again. `mov ebx, 3` does not, nor does a load. `add rbx, 1` on a good
register brings it back, and a copy of a bad register is bad too. C's Huffman
loop pays this once a symbol. `seqasm.rs` never did: its counts are loaded.
