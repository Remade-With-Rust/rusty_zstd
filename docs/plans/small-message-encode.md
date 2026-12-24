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
- **Null arm:** 0.5.5 against itself stayed within ±0.3%.
- **Time:** the median of the per-round ratios to the base, with a 95%
  bootstrap interval.
- **Counters:** `perf_event_open`, user space only, opened around the timed
  loop alone (no file I/O, no setup). They report instructions, branch
  misses, and L1 data-cache read misses per message, as the median over the
  rounds. None of them was multiplexed.
- **Corpus:** 150 generated messages for each size: 50 API-style JSON
  objects, 50 runs of log lines and 50 binary records, each exactly its size.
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
