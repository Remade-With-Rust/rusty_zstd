# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.5.11](https://github.com/Remade-With-Rust/rusty_zstd/compare/rusty_zstd-v0.5.10...rusty_zstd-v0.5.11) - 2026-12-31

Streams with a dictionary get much smaller at levels 1 and 2. With pull requests by
[@rickeyski](https://github.com/rickeyski) (#72, #74) and
[@Aws-Abdulsattar](https://github.com/Aws-Abdulsattar) (#71, #78). Thank you.

### Fixed

- *(encode)* streaming at levels 1 and 2 uses its dictionary. The positions were stored where
  the stream's lookups did not find them, so the dictionary was as good as ignored. Streamed
  messages with a trained dictionary, 60 from each of six Silesia files: 28% to 32% smaller at
  1 KiB, 25% to 28% at 4 KiB, 9% to 11% at 64 KiB. One-call frames of 16 MiB and up with a
  dictionary had the same fault. So had long streams without one, each time the window moved:
  0.5% to 4.4% smaller now on three 20 MiB inputs. All other output is unchanged

### Performance

- *(encode)* the repeat-offset step stays free of branches on AArch64
  ([@rickeyski](https://github.com/rickeyski), #74). Compressed output is unchanged. By
  @rickeyski's times, 3% to 9% less time at levels 1 and 3 on Graviton 5 and 2% to 5% less on a
  Raspberry Pi 5 compute module. Other processors keep the code they had

### Tests

- *(decode)* the assembly sequence loops are also checked with random streams against a
  bit-by-bit model ([@rickeyski](https://github.com/rickeyski), #72)

### Documentation

- fixed broken links between the plan documents
  ([@Aws-Abdulsattar](https://github.com/Aws-Abdulsattar), #71)

### CI

- internal links in the Markdown files are checked on every pull request
  ([@Aws-Abdulsattar](https://github.com/Aws-Abdulsattar), #78)

## [0.5.10](https://github.com/Remade-With-Rust/rusty_zstd/compare/rusty_zstd-v0.5.9...rusty_zstd-v0.5.10) - 2026-12-27

Four pull requests by [@rickeyski](https://github.com/rickeyski) (#67 to #70). Thank you. The
times below are @rickeyski's. Compressed output is unchanged.

### Performance

- *(decode)* the sequence loop in AArch64 assembly (#68), for Linux, macOS and Android with
  `std`. Large inputs decode in 49% to 70% of 0.5.9's time on a Raspberry Pi 5 and 44% to 63%
  on Graviton 4 and 5, which is 0.70 to 0.96 of C zstd 1.6.0's. Not timed on Apple chips.
  Windows on Arm and bare metal keep the Rust loop
- *(decode)* less work preparing each block: the literal buffer and the Huffman tables are no
  longer cleared before they are overwritten, and the table loops are tighter (#69). On top of
  #68, up to 4% less time on Graviton and up to 2% on a Raspberry Pi 5
- *(encode)* the first block at level 1 skips a repeat check that can only hit in a run of one
  byte (#70). 1% to 3% less time for messages of 100 B to 4 KiB on a Raspberry Pi 5
- *(esp32)* `esp32-iram` also runs the frame checksum from instruction RAM (#67, #62). About
  2% to 3% less time on a classic ESP32, for 3 KB more, now about 78 KB

Our own counts on x86-64, against 0.5.9: 2% to 3% fewer instructions to decode large inputs,
and 1.5% to 6% fewer to compress 100 B to 4 KiB at level 1. **Level 3 takes 0.1% to 0.3% more**
there: the compiler arranges an unchanged function differently. 30,000 compressed outputs are
identical, and 57,900 damaged frames are accepted or refused exactly as before.

## [0.5.9](https://github.com/Remade-With-Rust/rusty_zstd/compare/rusty_zstd-v0.5.8...rusty_zstd-v0.5.9) - 2026-12-26

Three pull requests by [@rickeyski](https://github.com/rickeyski) (#64 to #66), who also timed
the ESP32 features of 0.5.8 on a board (#62). Thank you.
Compressed bytes are the same as 0.5.8 on all 50,000 inputs of our comparison, 10,000 of them
through a build without `std`.

The ESP32 times below are @rickeyski's, on a classic ESP32 at 240 MHz, for messages of 100 B
to 4 KiB at levels 1 and 3. Each is one change against 0.5.8, run from flash.

### Performance

- *(fse)* the three predefined encode tables are compile-time statics (#65). Builds without
  `std` rebuilt them for every block. Heap calls per message there go from 7.7-19 to 5.6-13.
  On the ESP32, up to 8% less time up to 1 KiB, and 0.5% more at 4 KiB
- *(encode)* a frame's last block skips the statistics that only steer the next block (#64).
  On the ESP32, 2% to 8% less time
- *(xxh64)* 32-bit chips use the compact checksum loop, 1.6 KB less code on the ESP32 (#66).
  There, 3% to 9% less time from 256 B up. 64-bit targets and WebAssembly keep the unrolled
  loop

On x86-64 with `std` these change little: 9 to 133 fewer instructions per message (at most
0.4%).

### Documentation

- `esp32-iram` and `esp32-iram-small` have board timings in the README (#62)

## [0.5.8](https://github.com/Remade-With-Rust/rusty_zstd/compare/rusty_zstd-v0.5.7...rusty_zstd-v0.5.8) - 2026-12-26

A fix and an idea by [@rickeyski](https://github.com/rickeyski) (#63, #62). Thank you.
Compressed bytes are the same as 0.5.7 on all 60,000 inputs of our comparison.

### Fixed

- *(fse)* normalised counts always fill the table exactly (#63). A few common symbols over
  many rare ones could come out with more slots than the table has, for example 33 of 32.
  The encoder then dropped that table and used a costlier one; the frame stayed valid. With
  an offset code of 29 or more, which needs a window over 512 MiB, there is no other
  choice, and `compress` returned `Err(Corruption)` on valid input. The surplus now comes
  from the symbols that lose the fewest bits by it

### Added

- **`esp32-iram-small` and `esp32-iram`**, off by default: run the level 1, or level 1 to 3,
  compression path from instruction RAM on bare-metal Xtensa with `esp-hal` (#62). They take
  about 36 KB or 75 KB of it in a firmware built with LTO, and do nothing on other targets.
  @rickeyski measured small messages 2 to 4 times faster on a classic ESP32 with a linker
  script that moves nearly the same functions. **We have not timed these features on a
  board yet**; reports are welcome in #62

### Tests

- flat distributions over rare symbols at every table size the encoder uses, the forced
  offset table, and the all-"less than 1" table, alone and in a dictionary (#63)

## [0.5.7](https://github.com/Remade-With-Rust/rusty_zstd/compare/rusty_zstd-v0.5.6...rusty_zstd-v0.5.7) - 2026-12-25

Small messages compress up to twice as fast. Four pull requests by
[@rickeyski](https://github.com/rickeyski) (#58 to #61) are part of this release. Thank you.
**Compressed bytes change** for some small blocks (see Changed). The format does not, and
0.5.6 reads every one of the 60,000 test outputs.

### Fixed

- *(encode)* the previous block's offset table is never repeated for a block with an
  offset code that table cannot write

### Changed

- *(encode)* **a block with few sequences uses the predefined tables**, as in C zstd:
  under 72 sequences for literal and match lengths, under 36 for offsets, at the levels
  that do not use a lazy or optimal parser. It saves building three tables. On average
  1 KiB messages grow by 0.13% at level 1 and 0.21% at level 3; other sizes from 100 B to
  16 KiB by 0.03% or less. Very repetitive messages can grow more: eight generated 1 KiB
  rows in our tests went from 2,985 to 3,056 bytes (+2.4%). The most one of 60,000 inputs
  grew was 49 bytes

### Performance

- *(encode)* a small message no longer allocates its work buffers, writes only the
  literals section it keeps, and does no work for a next block that will not come. The
  Huffman weights go into a fixed buffer (#58), a short literals section is counted in one
  table (#59), and code words are built without a branch on absent bytes (#60, all three
  proposed by @rickeyski; where their code and ours overlapped, the faster one stayed). CPU
  cycles against 0.5.6 on x86-64, four files, range of two runs:

  | input | level 1 | level 3 |
  |---:|---:|---:|
  | 100 B | -49% to -50% | -50% |
  | 256 B | -48% | -47% to -48% |
  | 1 KiB | -42% to -44% | -38% to -39% |
  | 4 KiB | -15% to -17% | -15% to -16% |
  | 16 KiB | -5% to -9% | -3% to -6% |

  Against C zstd 1.5.7 with a reused context, that is 1.06 to 1.12 times its speed up to
  1 KiB at level 1, and 0.99 to 1.08 times at level 3. C is still ahead at 4 KiB (0.80 to
  0.86 times) and at 16 KiB at level 3 (0.84 to 0.87 times)
- *(encode)* the loops that write Huffman streams are compiled once instead of twice: the
  code is 7.7 KB smaller on ESP32, 12.9 KB on x86-64 and 5.5 KB on aarch64, as measured by
  the author (#61, by @rickeyski)

### Tests

- 60,000 inputs, and 15,000 of them again with dictionaries, compress to exactly the bytes
  of 0.5.6 with the few-sequences rule added, and decode with 0.5.6
- new tests for the predefined-table rule, for the repeated offset table, and for counting
  bytes in one table (the last by @rickeyski, adapted)

## [0.5.6](https://github.com/Remade-With-Rust/rusty_zstd/compare/rusty_zstd-v0.5.5...rusty_zstd-v0.5.6) - 2026-12-25

Six more pull requests by [@rickeyski](https://github.com/rickeyski): a crash on
ESP32, faster compression of small inputs, and a decoder that follows the latest
zstd format document. Thank you. Compressed output is byte-identical to 0.5.5.

### Fixed

- *(encode)* **on ESP32 (Xtensa), the first `compress` call could crash** in firmware
  built at `opt-level = "s"`. A compiler bug
  ([espressif/llvm-project#140](https://github.com/espressif/llvm-project/issues/140))
  is triggered by locals aligned to 64 bytes, and there are none on Xtensa now
  (#51, #55, by @rickeyski)
- *(decode)* a one-stream literal section of 0 bytes is read to its end, so a corrupt
  stream in it is refused (#50, #56, by @rickeyski)

### Changed

- *(decode)* **the decoder is stricter**: it follows the zstd format document up to
  0.4.9 (#57, by @rickeyski). It now refuses an FSE table with a single symbol, a
  table of Huffman weights that names a symbol above 11, an RLE block in a frame
  with a window of 0, and a match into the dictionary from a block that starts
  after `Window_Size` bytes. The two reserved values of `Frame_Content_Size` are
  refused by the header functions too. zstd's documentation says its compressor
  never wrote the first three. 18,720 files written by C zstd 1.5.7, 0.4.1 and
  0.5.5, most with small windows and a dictionary or prefix, all still decode. The
  README's new "Format reference" has the rules one by one
- *(encode)* building a Huffman table takes 1.6 to 2.75 KB more stack on ESP32
  targets, and four heap allocations fewer without `std`, as measured by the
  author (#52)

### Performance

- *(encode)* Huffman code lengths are built in one array instead of a tree (#52), and
  the literals of a small block are counted once instead of twice (#54, both by
  @rickeyski). CPU cycles against 0.5.5 on x86-64, mean of four files, range of two
  runs:

  | input | level 1 | level 3 |
  |---:|---:|---:|
  | 100 B | -14% | -13% to -14% |
  | 256 B | -18% to -19% | -18% |
  | 1 KiB | -20% to -21% | -17% to -19% |
  | 4 KiB | -11% to -12% | -9% to -11% |
  | 16 KiB | -7% to -9% | -3% |
  | 128 KiB | -3% to -6% | 0% |

  C zstd with a reused context is still ahead at every size: ours has 0.55 to 0.62
  times its speed up to 1 KiB, and 0.94 to 0.98 times at 128 KiB

### Tests

- *(decode)* the test of 58 extra bits in one sequence reaches the assembly loop,
  which it was meant to do and did not (#53, by @rickeyski)
- 60,180 inputs compress to the same bytes as in 0.5.5, and 6.3 million frames,
  most of them damaged, decode to the same bytes or fail in both

## [0.5.5](https://github.com/Remade-With-Rust/rusty_zstd/compare/rusty_zstd-v0.5.4...rusty_zstd-v0.5.5) - 2026-12-24

Six pull requests by [@rickeyski](https://github.com/rickeyski): a decoder that
can be reused, faster compression of small inputs and three fixes. Thank you.
With `std`, compressed output is byte-identical to 0.5.4.

### Added

- *(decode)* `Decompressor::decompress_into` and `decompress_into_with_limit`
  decode whole frames and keep the decoder's tables from call to call, as
  libzstd's reused `DCtx` does (#44, by @rickeyski)

### Fixed

- *(decode)* four-stream literal sections of 6 or 9 bytes, whose fourth stream is
  empty, were refused though they are valid; sections of 4 bytes, below the
  format's minimum of 6, were accepted. Both now agree with libzstd (#45, by
  @rickeyski)
- *(encode)* `no_std` builds take the same defaults as `std` builds: four had
  drifted. **Compressed output of `no_std` builds changes**, and at level 3 it can
  be larger: 86,237 bytes instead of 82,854 for 150 messages of 1 KiB (#46, by
  @rickeyski)
- *(profile)* the D10 and D11 decode arms, in `profile` builds only, refused
  valid frames (#47, by @rickeyski)

### Performance

- *(encode)* the codes of a Huffman tree are counted from their lengths instead of
  being read back from a decode table: 5% to 9% fewer instructions for inputs of
  100 B to 4 KiB, as measured by the author (#48, by @rickeyski)
- *(decode)* with `std`, the one-shot functions reuse their tables as well, one set
  a thread. CPU cycles against 0.5.4, mean of three files: -15% at 100 B, -11% at
  256 B, -9% at 1 KiB, -8% at 4 KiB, -5% at 16 KiB; with a dictionary -23% at 100 B
  and -6% at 4 KiB

### Changed

- *(decode)* memory kept between calls: with `std`, up to 64 KiB a thread after a
  one-shot call, freed when the thread ends; and a streaming `Decompressor` keeps
  its tables after a frame ends, where it used to free them

### Tests

- *(decode)* 58 extra bits in one sequence, at every alignment (#49, by @rickeyski)
- 1.5 million frames, most of them corrupted, gave the same bytes or the same error
  in 0.5.4 and 0.5.5, and so did 1.5 million on decoders that were reused

## [0.5.4](https://github.com/Remade-With-Rust/rusty_zstd/compare/rusty_zstd-v0.5.3...rusty_zstd-v0.5.4) - 2026-12-24

A new Huffman decoder for 64-bit x86. Compressed output, decoded output and every
error are the same as in 0.5.3.

### Performance

Decoding is 1.32 times as fast as C zstd 1.5.7 on average, from 1.22, and faster
in all 24 cells of the README's table. C's last win there, x-ray at L1, went from
0.81 to 1.47 times its speed. Against 0.5.3, whole frames of 8 MiB, CPU cycles on
two cores of an i7-14650HX:

| level | mean of six files | x-ray | the others |
|---|---:|---:|---:|
| L1 | +19% | +82% | +6% to +16% |
| L3 | +8% | +36% | +1% to +6% |
| L9 | +3% | +7% | +1% to +4% |
| L19 | +2% | +4% | **-1.4%** (samba) to +3% |

Frames of 4 KiB and more gain as well, up to 60% on x-ray. Pieces of x-ray of
1.5 KiB are **4% slower**.

- *(decode)* on 64-bit x86 with AVX2, BMI2 and `std`, literal sections of 1,536
  bytes or more are decoded by `hufasm.rs`: up to three symbols a lookup from a
  table of 11 to 13 bits, in assembly, where the Rust decoder and C have two
  symbols and 11 bits. The table is stamped out of smaller ones, in about half
  the time the two-symbol table took or less. Every other target and every
  smaller section keeps the Rust decoder
- *(decode)* on all targets, the description of a Huffman tree is read eight
  weights at a time, in about a third fewer cycles

Checked against 0.5.3 on 3 million frames, most of them corrupted: the same bytes
or the same error for every one. 1.2 million more ran with every buffer against
an inaccessible page.

### Changed

- *(decode)* where the new decoder is used, a decoder holds up to 81 KiB of
  Huffman table (it was 12 KiB): up to 23 KiB more heap for the README's sample
  frames. Builds without `std` need what they needed before. A section that
  reuses a dictionary's tree falls back to the dictionary's own tables if there
  is no room

## [0.5.3](https://github.com/Remade-With-Rust/rusty_zstd/compare/rusty_zstd-v0.5.2...rusty_zstd-v0.5.3) - 2026-12-24

Decoding on small heaps, and faster decoding. The first half starts from
[#43](https://github.com/Remade-With-Rust/rusty_zstd/issues/43), reported by
[@rickeyski](https://github.com/rickeyski) from an ESP32 with the failing
sizes, the inputs and the missing documentation all named. Thank you.
Compressed output, and decoded output for every valid frame that decoded before,
are byte-identical to 0.5.2.

### Fixed

- *(decode)* a failed allocation returns `Error::ContentSizeTooLarge` instead
  of panicking, in the one-shot and streaming decoders and
  `Dictionary::from_bytes` for raw dictionaries. A test refuses every
  allocation in turn, with and without `std` (#43, reported by @rickeyski)
- *(decode)* a compressed block no longer reserves the format's 128 KiB maximum
  when the frame or the caller's limit has less room left. The reporter's
  frame, 64 KiB of JSON with a 128 KiB window, now decodes on a 128 KiB heap;
  it needs 89 KiB, down from 153 KiB (#43, reported by @rickeyski)
- *(decode)* `decompress_with_limit` could reserve up to 64 MiB whatever the
  limit. For a frame that does not declare its size, the output was
  extrapolated from the first block's ratio, and the limit was not consulted:
  an 806-byte message with a 200 KB limit reserved 64 MiB. **Services that
  decode untrusted input with a limit should upgrade** (reported privately by
  @rickeyski)
- *(decode)* **on 32-bit targets, a crafted frame could make the decoder read
  outside its buffers.** Offsets just above 2^31 passed a combined range check
  whose differences wrap in 32 bits: with default options when the output so far
  is under 8 bytes and the frame is not the first or uses a dictionary, or
  anywhere if `window_max` was raised above 2 GiB. 64-bit targets were never
  affected
- *(stream)* on 32-bit targets, 8 bytes of input (a skippable frame of nearly
  4 GiB) made `Decompressor::stream` loop for ever
- *(stream)* a declared window near 2^64, with `window_max` raised to allow it,
  overflowed: a panic in builds with overflow checks
- *(decode)* two valid forms that encoders do not write were refused: a table
  whose symbols are all "less than one", and a sequence count of 0 in two bytes.
  A block that ends its sequences with a count of 0 and then has more bytes was
  accepted, and is now refused as libzstd refuses it

### Performance

Decoding is 2.4 times as fast as 0.5.2 on average, and 1.3 times as fast as C
zstd 1.5.7, which 0.5.2 was at 55% of. CPU cycles on one x86-64 core (Raptor
Lake), against C's official Windows library in the same process (gcc 14.2, its
own assembly included), 2 MiB silesia heads without checksums, two cores within
two points of each other:

| input | faster than 0.5.2 | share of C's speed |
|---|---:|---:|
| dickens, L3 / L19 | +217% / +214% | 132% / 139% |
| samba | +181% | 134% |
| xml | +168% | 138% |
| nci | +147% | 130% |
| mozilla | +107% | 114% |
| rows of 4 KiB / 1 KiB | +71% / +47% | 119% / 125% |

Over a wider set, six 8 MiB heads at L1, L3, L9 and L19, it is 1.22 times as fast
as C. C still wins on x-ray at L1 (we are at 81%), which is almost all
Huffman-coded literals; the README has every cell.

- *(decode)* on 64-bit x86 with BMI2, SSSE3 and `std`, the sequence loop's
  common cases are assembly (`seqasm.rs`). LLVM kept the bit reader and the
  table entries on the stack between sequences; here nothing leaves its
  register, and a common sequence takes 62 instructions. Anything unusual is
  handed back to the Rust loop, which is still the whole decoder on every other
  target. Checked against it and against 0.5.2 on millions of corrupted frames,
  and with every buffer against an inaccessible page
- *(decode)* sequence and Huffman-weight tables are built in one pass, straight
  from their description: no array of counts, no spreading walk. About 40% off
  table setup for small blocks
- *(decode)* the output buffer for a frame of undeclared size is guessed an
  eighth larger. The old guess was often a little short, and the last block then
  moved the whole output; that move was a fifth of the time on some files. It
  also lowers the heap such a frame needs, from 138 KiB to 110 KiB for the worst
  64 KiB sample
- *(decode)* the sequence loop reads bits without moving its 64-bit word, once
  refilled per sequence, not twice; carries table entries, not states; and
  keeps its limits as addresses, not running counts
- *(decode)* matches of up to 32 bytes copy inline, not 16, so fewer sequences
  mispredict their way off the fast path
- *(decode)* the single-symbol four-stream Huffman loop uses the same reader,
  and the two-symbol table is built by runs, not slot by slot
- *(decode)* the oversized reserve of #43 also made a frame whose last block was
  short reallocate and copy its whole output, and return it in a buffer twice
  the size

### Changed

- *(docs)* the README says how much heap decoding needs (#43)
- *(alloc)* the CLI, bench and ESP32-S3 firmware move to rusty_alloc 2.8.0 (was
  2.7.0), and the CLI to thoth 0.4.0 (was 0.3.0)

## [0.5.2](https://github.com/Remade-With-Rust/rusty_zstd/compare/rusty_zstd-v0.5.1...rusty_zstd-v0.5.2) - 2026-12-09

Compressed and decoded output are byte-identical to 0.5.1.

### Added

- `compat/zstd`: an unpublished package named `zstd` at `0.13.3` that serves
  the `zstd` crate's API from rusty_zstd, for `[patch.crates-io]`. With it,
  parquet and arrow-ipc 58 (and DataFusion 54+ above them) build with no
  `zstd-safe` or `zstd-sys` in the graph. zstd-compressed Parquet and Arrow
  IPC files written by the C-backed crates read back identically through it,
  and the reverse. Covers `bulk`, `Encoder`/`Decoder`, `encode_all`/`decode_all`,
  the level constants and `zstd_safe::get_frame_content_size`; `stream::raw`
  and `dict` are not provided (see `compat/zstd/README.md`)

### Changed

- *(alloc)* the CLI and bench binaries move to rusty_alloc 2.7.0 (were
  2.6.0), and the optional `rusty-alloc` feature resolves to it through
  `rusty_alloc_default` 0.1.6. rusty_alloc 2.7.0 needs Rust 1.88, so
  `rzstd-alloc`, `rusty_zstd-cli` and `rusty_zstd-bench` now declare 1.88. The
  library keeps its 1.85 floor in its default build

## [0.5.1](https://github.com/Remade-With-Rust/rusty_zstd/compare/rusty_zstd-v0.5.0...rusty_zstd-v0.5.1) - 2026-11-23

### Other

- bump rusty_alloc-api to 2.6.0 ([#41](https://github.com/Remade-With-Rust/rusty_zstd/pull/41))

## [0.5.0](https://github.com/Remade-With-Rust/rusty_zstd/compare/rusty_zstd-v0.4.2...rusty_zstd-v0.5.0) - 2026-11-08

The three issues held over from the 0.4.0 batch. Breaking: the campaign
setters leave default builds, trained dictionaries change, and one-shot
dictionary or prefix frames of long inputs change bytes after their first
window. Everything else is byte-identical to 0.4.2.

### Changed

- **Breaking** *(api)*: the `#[doc(hidden)]` campaign setters and counters,
  including the deprecated `set_hash_tight_arm`, exist only with the
  `bench-arms` feature. A default build has no way to move an arm off its
  shipping default, the same gate 0.4.1 put on the `RZSTD_*` environment
  variables. A `compile_fail` doctest keeps it that way (#33)
- **Breaking** *(train)*: `train` is a port of libzstd's FASTCOVER and COVER
  trainers (#25). Each d-mer is hashed or grouped once and each epoch is one
  sliding pass, so a build is linear in the training data:

  | samples (dickens, 1 KiB each) | 0.4.2 | 0.5.0 FASTCOVER | `zstd --train` | 0.5.0 COVER | `zstd --train-cover` |
  |---:|---:|---:|---:|---:|---:|
  | 32 KiB | 6.8 s | 0.034 s | 0.49 s | 0.012 s | 3.2 s |
  | 256 KiB | 287 s | 0.26 s | 0.46 s | 0.25 s | 4.2 s |
  | 8 MiB | -- | 0.44 s | 1.10 s | 2.9 s | 55 s |

  FASTCOVER content matches libzstd 1.5.7 byte for byte for the same samples
  and parameters (pinned by a unit test). COVER cannot match exactly, because
  libzstd's own result depends on the platform's `qsort` order; it counts the
  distinct samples per d-mer, as COVER intends. With the same parameters, these
  dictionaries compress their samples 0.2-2% smaller than libzstd's own. k is
  now chosen by the held-out samples' compressed size plus the dictionary's
  size (k from 50 to 2000 in `steps` steps), not by content length. Option
  changes: `TrainOptions::fastcover()` holds out 25% of samples for that
  search (`split: 0.75`, zstd's CLI default; was 1.0), and `split` applies only
  when k or d is searched; `steps: 0` means 40; `d: 0` searches {6, 8};
  `selectivity` is accepted but unused; `TrainAlgo::Legacy` is a single
  FastCover build. The entropy harvest codes at most ~600 samples for a
  110 KiB dictionary, an evenly spaced subset, because it re-primes the
  dictionary for every sample
- *(encode)* one-shot compression with a dictionary or prefix no longer copies
  the whole input (#32). An input of at least `2 x (window + 128 KiB)` is
  coded from a copy of its first `window + 128 KiB`, past which the prefix is
  out of reach. The tables are then re-primed over the input's own last
  window, as the streaming encoder does when it slides, and the rest is coded
  in place. Peak heap, L3: webster (41 MB) 79.6 -> 51.4 MiB, mozilla (51 MB)
  98.4 -> 67.4 MiB, samba 41.6 -> 25.6 MiB. Size changes stay within ±0.5% on
  36 silesia frames (dictionary and prefix, levels -1 to 19), and libzstd
  1.5.7 decodes all of them. Shorter inputs, including every row-sized
  message, are byte-identical to 0.4.2

### Fixed

- *(cli)* `--train-fastcover=k=...` dropped the first character of its
  parameter list, so it always failed with "unknown trainer option"
- *(cli)* `split=` is a percentage, as in zstd (`split=75`). It was read as a
  fraction, so `split=75` meant 1.0
- *(cli)* `--train` now shuffles its file list with zstd's seed, cuts files
  into `-B#`-byte samples, and truncates whole-file samples to 128 KiB, as
  `zstd --train` does. With the same files and fixed parameters, the trained
  FASTCOVER content is zstd's

## [0.4.2](https://github.com/Remade-With-Rust/rusty_zstd/compare/rusty_zstd-v0.4.1...rusty_zstd-v0.4.2) - 2026-11-07

Compressed and decoded output are byte-identical to 0.4.1.

### Added

- `compress_into_with(dst, src, opts)`: `compress_with` appending its frame
  to a caller's `Vec`, so a caller compressing many small payloads keeps one
  buffer instead of allocating and freeing a `compress_bound`-sized one per
  frame. On error `dst` is truncated back to its length on entry. From
  SpaceDB's instruction-count campaign (callgrind Ir per driver: ir_redb
  -889,181, ir_store -171,107, ir_crdt +44,602)

### Changed

- *(alloc)* the optional `rusty-alloc` feature now installs rusty_alloc
  2.4.0, through `rusty_alloc_default` 0.1.5 (was 0.1.2, which pinned 1.1.6);
  the CLI and bench binaries move to 2.4.0 as well (were 2.2.6)

## [0.4.1](https://github.com/Remade-With-Rust/rusty_zstd/compare/rusty_zstd-v0.4.0...rusty_zstd-v0.4.1) - 2026-10-16

Fixes for the twelve issues filed against 0.4.0 (#23-#34): eleven confirmed,
#29 documented as intended. Compressed output is byte-identical to 0.4.0
except where noted below: `--rsyncable`, streamed frame headers given a size
hint or a pledge, and dictionary frames 0.4.0 wrote invalid.

### Fixed

- *(encode)* a trained dictionary's repeat offsets larger than the window
  were still offered as matches after the frame's first Window_Size bytes,
  emitting frames our own decoder rejected as corrupt (#23)
- *(stream)* `Compressor::with_options`' size hint was also the pledge:
  written as Frame_Content_Size and enforced only after the last block, so a
  retried `End` returned `Ok(done)` on a frame no decoder accepts. The hint
  now only picks parameters (libzstd's `ZSTD_c_srcSizeHint`); a pledge is
  checked as input arrives and before the last block; errors are sticky
  until `reset()`; pledged frames are Single_Segment again (#24)
- *(rsyncable)* sync points now come from libzstd's 32-byte rolling hash,
  at least 128 KiB apart with a mean spacing of one job, and each ends a
  job, so output after an edit resynchronises as libzstd's does. The old
  cut rule could exceed `compress_bound`, cost 5-21% in size, and never
  resynchronised. The CLI no longer forces `--long` for `--rsyncable` (#26)
- *(frame)* a Dictionary_ID field holding 0 means no dictionary (#27), and
  the Frame_Header_Descriptor's unused bit is ignored (#28), as RFC 8878 and
  libzstd have it
- *(stream)* after `End`, the next `stream()` call with input starts a new
  frame, as `ZSTD_compressStream2` does; it used to report `done` forever
  and drop the input (#30)
- *(env)* the `RZSTD_*` environment variables are read only with the new
  `bench-arms` feature (implied by `profile`). They were read in every build,
  so a process's environment could change compressed bytes or lift the
  decoder's 8 MiB reserve cap on hostile headers (#33)

### Performance

- *(stream)* one large `Compressor::stream()` call now costs what the same
  input in 128 KiB chunks does (was 3.2x slower at L1, 1.9x at L3, for 128
  MiB), byte-identical (#31)
- *(encode)* a one-shot result gives back its unused `compress_bound`
  reservation: a 3.4 KB frame of a 32 MiB input held 32 MiB (#32)

### Added

- `Compressor::reset()` (`ZSTD_CCtx_reset(ZSTD_reset_session_only)`)
- feature `bench-arms`

### Deprecated

- `set_hash_tight_arm`: a process-wide bench arm, the one visible in the
  docs; it moves behind `bench-arms` in 0.5.0 with the hidden setters

### Documentation

- the READMEs said all `unsafe` lived in `simd.rs`; it is in 16 modules.
  `tools/unsafe_census.py` now writes the per-module count into the README
  and CI fails when it drifts (#34)
- `Decompressor::set_prefix` applies the prefix to every frame of the
  stream, like libzstd's one-shot `ZSTD_decompressDCtx`; libzstd's streaming
  decoder uses it for the first frame only (#29)

## [0.4.0](https://github.com/Remade-With-Rust/rusty_zstd/compare/rusty_zstd-v0.3.1...rusty_zstd-v0.4.0) - 2026-10-14

**Small frames decode 4-6x faster.** Rows of 96 B-1 KiB -- one frame per
database row, the SpaceDB shape -- spent most of their decode building tables
they never read. Decoded and compressed output are byte-identical to 0.3.1,
and the API is unchanged; the minor version marks the size of the change.

Decode time against 0.3.1, SpaceDB-shaped JSON rows at level 3 (one row per
frame, kept only if it shrank, `rusty_zstd::decompress`), rusty_alloc 2.2.6 as
the global allocator, pinned, global minimum over rotated rounds:

| row | 96 B | 128 B | 256 B | 512 B | 1 KiB | 2 KiB | 4 KiB | 16 KiB |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| speedup | 6.5x | 5.4x | 4.8x | 4.0x | 3.1x | 2.4x | 1.8x | 1.2x |

Instructions per decoded row (callgrind) fall 87% at 128 B, 84% at 256 B and
70% at 1 KiB; large files are unchanged within noise (-3.5% instructions).
Dictionary load is 35% cheaper. Against libzstd 1.5.7 in-process on the same
rows, `rusty_zstd::decompress` now beats `ZSTD_decompress` (one-shot) up to
512 B; libzstd with a reused `DCtx` is still 1.2-2x faster.

### Performance

- *(huf)* build the X2 (two-symbol) Huffman decode table only for sections
  that can use it, lazily for a treeless section reusing an X1-only table
- *(huf)* build X2 only from 4 KiB, and only when the decoder selection will
  use it (threshold chosen by an instruction and wall-clock sweep)
- *(fse)* the predefined sequence decode tables are built at compile time
- *(dict)* a dictionary's Huffman tree is read once, not three times
- *(bit)* skip the no-op rewind once the reader is at the stream's start
- *(decode)* the frame reserve includes the copy pad, so single-segment
  frames no longer reallocate their output on the first block
- *(fse)* tree weights decode four symbols per reload (libzstd's fast loop)

## [0.3.1](https://github.com/Remade-With-Rust/rusty_zstd/compare/rusty_zstd-v0.3.0...rusty_zstd-v0.3.1) - 2026-10-14

Compressed output is byte-identical to 0.3.0 for every in-range parameter
set, and every frame libzstd 1.5.7 produces still decodes.

### Security

- *(decode)* a Compressed block with zero sequences now has its literals
  bounded by Block_Maximum_Size, as libzstd does. They were flushed unchecked:
  a 14-byte frame regenerated 1 MiB through a 1 KiB window (SEC-01)
- *(decode)* the one-shot decoder no longer reserves the header's
  Frame_Content_Size verbatim -- a 14-byte header-only frame could commit
  32 GiB. The reserve is capped by what the remaining input can regenerate
  (SEC-02)
- *(decode)* every Huffman stream and every sequence bitstream must now be
  consumed exactly (`BIT_endOfDStream`). Corrupt frames that libzstd rejects
  were accepted with plausible output when they carried no checksum. In the
  4-stream Huffman case this is stricter than libzstd's fast decode loop,
  which skips the check; its portable path performs it (SEC-03)
- *(encode)* `CompressionParameters` from the caller are clamped to libzstd's
  bounds (`CompressionParameters::clamped`) before reaching a match finder.
  `min_match > 8` let DFast commit a match past its block's end, reaching an
  unchecked slice -- undefined behaviour from safe code, usually seen as a
  `capacity overflow` panic. The slice is now checked as well (SEC-04)
- *(decode, encode)* big-endian targets: the FSE decode-table read and the
  match-length counters assumed little-endian -- an out-of-bounds read while
  decoding valid frames, and silently corrupt frames from the encoder. NEON
  kernels are now limited to little-endian aarch64. Verified under Miri on
  s390x: encoder output byte-identical to x86 at L1-L19 (SEC-05)

### Added

- `decompress_with_limit` / `decompress_into_with_limit`: one-shot decoding
  with a caller-set output cap, failing with `ContentSizeTooLarge`
- `CompressionParameters::clamped`

## [0.3.0](https://github.com/Remade-With-Rust/rusty_zstd/compare/rusty_zstd-v0.2.5...rusty_zstd-v0.3.0) - 2026-10-08

**Encode is 1.8x faster.** On the standing board (dickens, samba, x-ray,
mozilla, nci and xml at L1/3/5/7/9/12, whole files, one core, best of five
alternating rounds) encode time against 0.2.5 is:

| L1 | L3 | L5 | L7 | L9 | L12 | geomean |
|---|---|---|---|---|---|---|
| 0.61x | 0.72x | 0.68x | 0.61x | 0.54x | 0.31x | **0.56x** |

**Compressed output changes at L4-L12** -- smaller, and still plain zstd
frames: libzstd 1.5.7 decodes them byte-for-byte. L1-L3 and L13 and up are
byte-identical to 0.2.5. Decoding is unchanged.

### Changed -- output

- *(rowfind)* L5-L12 move from the hash chain to libzstd's ROW match finder
  with its lazy parse: 16/32/64-slot rows by search log, 8-bit hash tags,
  the 8-ahead hash cache, rows that fill downward. L6 runs it for sources of
  1 MiB or more; L4 runs it where the level table makes L4 greedy (16-256
  KiB sources).
- Size, 18 corpora capped at 4 MiB, against 0.2.5: L5 -1.8%, L7 -2.8%, L9
  -2.9%, L12 -2.9% (reymont and dickens -9..-11%, nci and xml -9..-12%,
  versions -37%). One corpus grows: `smallmsg-8m`, +2.0..+3.6% at L5-L12
  (record-periodic messages; libzstd's own row greedy lands in the same
  place). Positions a repcode match covers are not indexed, a departure from
  libzstd measured on `versions-16m` (-74% at 1 MiB).

### Changed -- speed, byte-identical

- *(fast, dfast)* L1-L4: the Fast pair and pipelined routes run in their own
  scan loops with one multiply per key; DFast keeps candidates in the table's
  encoding and reuses the speculation's long candidate.
- *(huf)* literals are emitted in libzstd's shape (7 instructions per literal,
  from 16), coded straight into the output, with a length limiter that no
  longer rescans the alphabet per step.
- *(seq)* the sequence coder writes one merged extra-bits field per sequence
  from a fixed flush schedule, with branch-free repcode steps.
- *(dict)* a dictionary is primed once per (dictionary, parameters) and
  restored per call, instead of re-primed every call.
- *(alloc)* the CLI and bench binaries move to rusty_alloc 2.2.5 (from 2.0.5);
  measured neutral (0.98-1.00x). The optional `rusty-alloc` feature still
  installs 1.1.6 through `rusty_alloc_default` 0.1.2.
- *(encode)* `encode.rs` split into modules.

### Added

- `RZSTD_ROW*` environment arms and `set_row_*_arm` bench hooks for every
  row-finder decision above (hidden, no semver promise); `RZSTD_ROW=0`
  returns L5-L12 to the hash chain.

## [0.2.5](https://github.com/Remade-With-Rust/rusty_zstd/compare/rusty_zstd-v0.2.4...rusty_zstd-v0.2.5) - 2026-09-09

### Fixed

- *(no_std)* the census counters no longer cost the crate bare metal

## [0.2.4](https://github.com/Remade-With-Rust/rusty_zstd/compare/rusty_zstd-v0.2.3...rusty_zstd-v0.2.4) - 2026-09-09

### Added

- *(encode)* 1.08-1.27x faster matchfind at L3-L12, byte-identical

### Fixed

- *(bench,test)* two defects CI found the moment the files became visible

### Other

- Merge pull request #12 from Remade-With-Rust/perf/matchfind-campaign

## [0.2.3](https://github.com/Remade-With-Rust/rusty_zstd/compare/rusty_zstd-v0.2.2...rusty_zstd-v0.2.3) - 2026-08-28

### Added

- *(encode)* ship DFast back-extension, and trade ~1% size for up to 38% encode speed

### Other

- name the release 0.2.3, which is what release-plz actually cuts

## [0.2.2](https://github.com/Remade-With-Rust/rusty_zstd/compare/rusty_zstd-v0.2.1...rusty_zstd-v0.2.2) - 2026-08-28

### Fixed

- *(encode)* a dispatch that never fired, and a knob with no reader

## [0.2.1](https://github.com/Remade-With-Rust/rusty_zstd/compare/rusty_zstd-v0.2.0...rusty_zstd-v0.2.1) - 2026-08-28

### Added

- *(alloc)* opt-in rusty-alloc feature that installs rusty_alloc_default
