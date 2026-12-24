# Small-message encode

Compressing messages of 100 B to 4 KiB, one call each, on a reused output
buffer (`compress_into_with`), with `std`. At these sizes the match finder is
not the whole cost: the literals section (counting, the Huffman lengths, the
codes, the tree description) and the sequence tables are built per message,
whatever the message's length.

Every change here leaves the compressed bytes as they were. That is checked on
each one, and the boards below give the time and the counts, not the size.

## How the boards were measured

- **Host:** a Raspberry Pi CM5 (four Cortex-A76 cores at 2.4 GHz, Ubuntu 26.04,
  Linux 7.0, aarch64). It was cross-built for `aarch64-unknown-linux-gnu`, with
  the default target CPU and no extra flags.
- **Pinning and conditions:** each run was pinned to CPU 3. A sampler on CPU 0
  recorded temperature, CPU 3's clock and the load every 2 s. CPU 3 ran at
  2.4 GHz in every sample, and the temperature stayed between 62 and 74 °C.
  Each cell started with a one-minute load below 0.3.
- **Arms:** every arm of a board ran in the same session, in a shuffled order
  each round, for 31 rounds of about 0.15 s each. One warm-up run per arm was
  discarded.
- **Null arm:** 0.5.5 against itself stayed within ±0.3% (±0.4% on the
  random board).
- **Time:** the median of the per-round ratios to the base, with a 95%
  bootstrap interval.
- **Counters:** `perf_event_open`, user space only, opened around the timed
  loop alone (no file I/O, no setup). They report instructions, branch
  misses, and L1 data-cache read misses per message, as the median over the
  rounds. None of them was multiplexed.
- **Corpus:** 150 generated messages for each size: 50 API-style JSON
  objects, 50 runs of log lines and 50 binary records, each exactly its size.
  The random board has 150 messages of uniformly random bytes for each size,
  which every arm stores raw, libzstd included.
- **Same bytes:** 117 large frames (13 files of 2 MiB at levels -5, 1, 3, 5,
  7, 12, 16, 19 and 22). Also the 900 small messages at -1, 1, 3 and 19,
  with and without a trained dictionary.

## In-place Huffman code lengths (P9)

`huffman_nbits` built each literals table's code lengths with a node arena
(four leased `Vec`s; ALLOC-3 in the [allocation census](finished/allocation-census.md)),
a sort, the two-queue merge, a recursive walk of the tree, and then
`limit_nbits`. It now uses Moffat and Katajainen's in-place algorithm (WADS
1995) on one array, with the same tie rule, so the tree is the same, node for
node. The leaves are sorted by a stable radix sort on the count's bytes.
`limit_nbits` runs only when the tree is deeper than 11 bits.

Against 0.5.5:

| Size, level | Time | Instructions | Branch misses | L1D read misses |
|---|---|---|---|---|
| 100 B, L1 | 0.910 [0.908, 0.911] | 35,455 -> 32,346 (-8.8%) | 84 -> 69 (-17.8%) | 21 -> 8 (-63.8%) |
| 100 B, L3 | 0.910 [0.908, 0.911] | 40,631 -> 37,283 (-8.2%) | 102 -> 85 (-16.7%) | 23 -> 8 (-62.4%) |
| 256 B, L1 | 0.868 [0.866, 0.869] | 65,961 -> 58,244 (-11.7%) | 267 -> 195 (-27.2%) | 54 -> 26 (-52.7%) |
| 256 B, L3 | 0.908 [0.907, 0.910] | 59,805 -> 55,696 (-6.9%) | 163 -> 132 (-18.8%) | 48 -> 28 (-41.4%) |
| 1 KiB, L1 | 0.873 [0.871, 0.875] | 127,505 -> 113,072 (-11.3%) | 536 -> 430 (-19.8%) | 254 -> 124 (-51.3%) |
| 1 KiB, L3 | 0.886 [0.886, 0.888] | 156,521 -> 142,118 (-9.2%) | 564 -> 457 (-19.0%) | 334 -> 139 (-58.4%) |
| 4 KiB, L1 | 0.936 [0.931, 0.938] | 259,188 -> 244,244 (-5.8%) | 839 -> 727 (-13.4%) | 849 -> 586 (-30.9%) |
| 4 KiB, L3 | 0.940 [0.938, 0.940] | 355,601 -> 338,368 (-4.8%) | 971 -> 868 (-10.7%) | 1,286 -> 1,024 (-20.4%) |

The L1 data-cache misses halve because the four scratch `Vec`s are gone: the
arrays live on the stack instead. That costs stack. `huffman_nbits`' frame is
5,200 bytes on both ESP32 targets:

- **Xtensa (ESP32):** 0.5.5's frame was 2,448 bytes, plus 48 bytes for each
  level of the recursive walk.
- **RISC-V (ESP32-P4):** 0.5.5's frame was 2,432 bytes, plus 32 bytes per
  level.

A 128 KiB block's tree is at most 24 levels deep, since a deeper one needs a
total count above 2^17. So on Xtensa 0.5.5 used 2,448 to 3,600 bytes there,
and this change adds 1.6 to 2.75 KB. The frame no longer grows with the tree,
either: dictionary training's counts can build deeper trees than a block's. Without `std` the four
`Vec`s were four fresh heap allocations per literals table, and those are gone
too.

**Refuted: the merge's picks as masks.** The merge chooses between the two
queue heads twice per node. As branch-free selects, the picks ran no
mispredicts under cachegrind, but they were slower by the clock. On 20,000
distinct histograms from the corpus, timing the builder alone:

| Window | Masks against branches (Pi) |
|---|---|
| 100 B | 1.033 |
| 256 B | 1.033 |
| 1 KiB | 1.032 |
| 4 KiB | 1.017 |

They were also about 20-30% slower on an x86-64 laptop (WSL2, noisier). The
branches are well predicted, and both versions carry the same serial chain
through the queue indices. The masked version adds a store into the queue
array on every pick, ahead of the next pick's load from it.

## Count a literals section once (P10)

A literals section of 64 to 1,024 literals was counted twice: once by the
sample that decides whether Huffman is worth trying (stride 1 below 2,048
literals, so every literal), then again for the table. The table's histograms
now come first, and for those sections the same test runs on their sum. The
four segments of a 4-stream section are counted in lockstep, each into its own
table, which replaces four sub-tables per segment. A second commit stops
sampling each section's most frequent byte unless the `profile` feature is on,
since only the block taps read it.

Both commits, on top of P9:

| Size, level | Time | Instructions | Branch misses | L1D read misses |
|---|---|---|---|---|
| 100 B, L1 | 0.958 [0.957, 0.960] | 32,346 -> 30,602 (-5.4%) | 69 -> 69 (-0.1%) | 8 -> 8 (+10.5%) |
| 100 B, L3 | 0.966 [0.965, 0.968] | 37,283 -> 35,647 (-4.4%) | 85 -> 85 (-0.2%) | 8 -> 8 (+0.0%) |
| 256 B, L1 | 0.929 [0.926, 0.931] | 58,244 -> 52,686 (-9.5%) | 195 -> 195 (+0.3%) | 26 -> 19 (-24.5%) |
| 256 B, L3 | 0.948 [0.947, 0.950] | 55,696 -> 51,668 (-7.2%) | 132 -> 133 (+0.6%) | 28 -> 27 (-2.9%) |
| 1 KiB, L1 | 0.900 [0.899, 0.901] | 113,072 -> 98,738 (-12.7%) | 430 -> 428 (-0.6%) | 124 -> 126 (+2.0%) |
| 1 KiB, L3 | 0.925 [0.924, 0.926] | 142,118 -> 129,176 (-9.1%) | 457 -> 453 (-1.0%) | 139 -> 147 (+6.1%) |
| 4 KiB, L1 | 0.964 [0.963, 0.969] | 244,244 -> 237,321 (-2.8%) | 727 -> 730 (+0.4%) | 586 -> 613 (+4.5%) |
| 4 KiB, L3 | 0.974 [0.972, 0.974] | 338,368 -> 331,444 (-2.0%) | 868 -> 861 (-0.8%) | 1,024 -> 1,033 (+0.9%) |

The second commit alone, measured on 0.5.5 (the first commit without and with
it):

| Size, level | Time | Instructions |
|---|---|---|
| 100 B, L1 | 0.978 [0.976, 0.980] | 34,839 -> 33,708 (-3.2%) |
| 100 B, L3 | 0.986 [0.984, 0.988] | 40,064 -> 38,992 (-2.7%) |
| 256 B, L1 | 0.971 [0.970, 0.971] | 62,971 -> 60,415 (-4.1%) |
| 256 B, L3 | 0.969 [0.967, 0.970] | 58,089 -> 55,785 (-4.0%) |
| 1 KiB, L1 | 0.982 [0.981, 0.984] | 116,088 -> 113,175 (-2.5%) |
| 1 KiB, L3 | 0.986 [0.985, 0.987] | 146,500 -> 143,583 (-2.0%) |
| 4 KiB, L1 | 0.990 [0.989, 0.991] | 255,182 -> 252,265 (-1.1%) |
| 4 KiB, L3 | 0.996 [0.994, 0.997] | 351,591 -> 348,674 (-0.8%) |

Random bytes: every section goes out raw, so P9's builder never runs, and
counting is most of the literal work left. P10 on 0.5.5:

| Size, level | Time | Instructions |
|---|---|---|
| 100 B, L1 | 0.882 [0.877, 0.883] | 8,219 -> 7,025 (-14.5%) |
| 100 B, L3 | 0.904 [0.902, 0.905] | 12,453 -> 11,259 (-9.6%) |
| 256 B, L1 | 0.830 [0.828, 0.832] | 15,067 -> 12,157 (-19.3%) |
| 256 B, L3 | 0.898 [0.897, 0.899] | 27,538 -> 24,628 (-10.6%) |
| 1 KiB, L1 | 0.922 [0.916, 0.923] | 31,972 -> 29,062 (-9.1%) |
| 1 KiB, L3 | 0.959 [0.958, 0.959] | 67,213 -> 64,303 (-4.3%) |

Built without `std` (`alloc` only, on the same host), both changes give the
same ratios on this board, 0.82 to 0.96.

## Against libzstd 1.6.0

The same messages through `ZSTD_compressCCtx` on one reused context (no
checksum, as above). libzstd was built by its own Makefile (`make -C lib
libzstd.a`, so its default `-O3`) with `zig cc` for aarch64. Time is
rusty_zstd's over libzstd's:

| Size, level | 0.5.5 | With P9 and P10 | Instructions, libzstd -> P9 and P10 | Branch misses |
|---|---|---|---|---|
| 100 B, L1 | 1.373 | 1.197 | 26,608 -> 30,602 | 33 -> 69 |
| 100 B, L3 | 1.372 | 1.206 | 30,803 -> 35,647 | 36 -> 85 |
| 256 B, L1 | 1.896 | 1.528 | 38,156 -> 52,686 | 67 -> 195 |
| 256 B, L3 | 1.479 | 1.274 | 41,450 -> 51,668 | 71 -> 133 |
| 1 KiB, L1 | 2.105 | 1.654 | 64,643 -> 98,738 | 140 -> 428 |
| 1 KiB, L3 | 2.172 | 1.781 | 73,370 -> 129,176 | 192 -> 453 |
| 4 KiB, L1 | 1.679 | 1.515 | 157,691 -> 237,321 | 372 -> 730 |
| 4 KiB, L3 | 1.938 | 1.772 | 180,561 -> 331,444 | 455 -> 861 |

Instructions per cycle are close (2.41 against 2.61 at 1 KiB, L1), so most
of what is left is instructions, then branch misses.
