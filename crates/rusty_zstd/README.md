> **In the wild** — [RAG Converter](https://ragconverter.com) uses `rusty_zstd` for compression.
> It makes personal and work files AI-readable without them leaving the machine:
> the whole conversion runs as WebAssembly in the browser tab, with nothing
> uploaded and nothing to install.

# rusty_zstd

[![crates.io](https://img.shields.io/crates/v/rusty_zstd?logo=rust)](https://crates.io/crates/rusty_zstd)
[![docs.rs](https://img.shields.io/docsrs/rusty_zstd?logo=docsdotrs)](https://docs.rs/rusty_zstd)
[![CI](https://github.com/Remade-With-Rust/rusty_zstd/actions/workflows/ci.yml/badge.svg)](https://github.com/Remade-With-Rust/rusty_zstd/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue)](https://github.com/Remade-With-Rust/rusty_zstd#license)
[![Remade With Rust](https://img.shields.io/badge/Remade%20With-Rust-000?logo=rust&logoColor=fff)](https://github.com/Remade-With-Rust)
[![By Mata Network](https://img.shields.io/badge/by-Mata%20Network-5b2be0)](https://www.mata.network/)

> **A ground-up, pure-Rust [Zstandard](https://facebook.github.io/zstd/)
> ([RFC 8878](https://datatracker.ietf.org/doc/html/rfc8878)) compressor and
> decompressor.** `#![deny(unsafe_code)]` at the root, with `unsafe` opted into
> item by item in the hot loops — every site counted per module in the
> [repository README](https://github.com/Remade-With-Rust/rusty_zstd#where-unsafe-is-used) —
> **zero dependencies**, no C, no `*-sys` crate, no FFI. Every frame it emits
> decompresses in facebook/zstd v1.5.7 and every frame that emits decompresses
> here — dual-gated on the Silesia corpus every commit.

Part of **[Remade With Rust](https://github.com/Remade-With-Rust)** by
**[Mata Network](https://www.mata.network/)**.
Full README, benchmark boards and methodology:
**[the repository](https://github.com/Remade-With-Rust/rusty_zstd)**.

---

## Install

```sh
cargo add rusty_zstd
```

```toml
[dependencies]
rusty_zstd = "0.5"

# …or for embedded / wasm targets with no `std`:
rusty_zstd = { version = "0.5", default-features = false, features = ["alloc"] }
```

The minimum supported configuration is `no_std + alloc` — every entry point
returns or fills a `Vec`, so `alloc` is required. MSRV is **1.85**.

### Heap needed to decode on a small target

An allocation that fails while decoding returns an error
(`Error::ContentSizeTooLarge`), never a panic. The exceptions are the calls
that cannot return one: `Dictionary::raw`, `Decompressor::set_dictionary` and
`Decompressor::set_prefix`.

What a frame needs depends mostly on its **output size** and on whether it
**declares that size**, not on its window. A frame without a declared size
makes the output buffer grow as it goes, and the old and new buffers are both
live while it is copied. `zstd file` declares the size; `zstd < pipe` does not.

| JSON, `zstd -3` | one-shot | streaming `Decompressor` |
|---|---:|---:|
| 16 KiB, size declared | 24 KiB | 28 KiB |
| 16 KiB, not declared | 72 KiB with a 64 KiB limit, 136 KiB without | 140 KiB |
| 64 KiB, size declared | 89 KiB | 105 KiB |
| 64 KiB, not declared, 128 KiB window | 89 KiB with a 64 KiB limit | 169 KiB |
| 64 KiB, not declared, 1-16 KiB window | 70-88 KiB with a 64 KiB limit, 75-110 KiB without | 151-166 KiB |

These are the smallest heaps that worked for one sample of each, on a 64-bit
host with a capped allocator, in a build without `std`. Other data needs more or
less, and a real heap fragments, so leave a margin. With `std` on x86-64 the
decoder trades memory for speed: up to 23 KiB more for these frames, and up to
81 KiB of Huffman table for others. With `std`, a thread also keeps up to 64 KiB
between one-shot calls. A streaming `Decompressor` keeps its tables from frame to
frame, `std` or not. To need the least: declare the size, use the
one-shot API, and pass the most you accept to `decompress_with_limit`, which
also bounds what is reserved.

| Feature | Default | What it adds |
|---|:--:|---|
| `std` | ✅ | `std::io`-shaped streaming, multi-threading, the trainer, runtime ISA dispatch |
| `alloc` | ✅ | implied by `std`; the minimum supported configuration |
| `profile` | | the in-process stage profiler and its counters (off = zero overhead) |
| `bench-arms` | | the repository's A/B arms: reads the `RZSTD_*` environment variables and exports the `#[doc(hidden)]` setters and counters, for benchmark harnesses only (implied by `profile`); without it nothing can move the codec off its shipping defaults |

### Faster compression on the classic ESP32

On a classic ESP32, compressing small messages mostly waits for code to load
from flash. Two opt-in features run that code from instruction RAM instead,
with the same output:

```toml
rusty_zstd = { version = "0.5", default-features = false, features = ["alloc", "esp32-iram"] }
```

| Feature | Moves | Instruction RAM |
|---|---|---|
| `esp32-iram-small` | the five largest level 1 functions | about 36 KB |
| `esp32-iram` | the level 1-3 compression path and the frame checksum | about 78 KB |

Sizes are from a firmware built with `opt-level = "s"` and fat LTO.
[@rickeyski](https://github.com/rickeyski) timed 0.5.8 with each feature on a
classic ESP32 at 240 MHz. Times faster than the same version run from flash,
median of 8 function orders:

| Message | `esp32-iram-small` L1 | `esp32-iram-small` L3 | `esp32-iram` L1 | `esp32-iram` L3 |
|---|---|---|---|---|
| 100 B | 2.1x | 1.9x | 3.4x | 3.4x |
| 256 B | 2.0x | 1.7x | 3.8x | 3.8x |
| 1 KiB | 1.7x | 1.5x | 2.9x | 2.8x |
| 4 KiB | 1.3x | 1.2x | 1.8x | 1.8x |

What stays in flash still depends on how the linker orders it. With
`esp32-iram-small` that can decide much of the gain, so measure your own
firmware ([full results](https://github.com/Remade-With-Rust/rusty_zstd/issues/62)).

The features are off by default because instruction RAM is small and WiFi uses
much of it: a firmware that runs out no longer links. They need `esp-hal`, whose linker
script provides the `.rwtext` section, and do nothing on other architectures or
under ESP-IDF.

## Quick start

```rust
use rusty_zstd::{compress, decompress, DEFAULT_CLEVEL};

let data = b"the quick brown fox jumps over the lazy dog ".repeat(64);

let packed = compress(&data, DEFAULT_CLEVEL)?;   // level 3, as libzstd defaults
assert!(packed.len() < data.len());
assert_eq!(decompress(&packed)?, data);          // lossless, always
# Ok::<(), rusty_zstd::Error>(())
```

Levels run **−7…22** with all nine libzstd strategies behind them.
`compress_with` takes a `CompressOptions` for the checksum flag, content size and
dictionary ID; `compress_with_advanced` exposes the full `AdvancedOptions` —
window log, strategy, LDM, workers, job size, overlap.

Streaming, for data that does not fit in memory. The pump is libzstd-shaped: hand
it an input slice and an output buffer, and it reports what it consumed and
produced.

```rust
use rusty_zstd::{compress_stream_out_size, Compressor, Flush};

let mut enc = Compressor::new(3)?;
let mut out = Vec::new();
let mut buf = vec![0u8; compress_stream_out_size()];

for chunk in [b"first chunk ".as_slice(), b"second chunk".as_slice()] {
    let mut fed = 0;
    while fed < chunk.len() {
        let st = enc.stream(&chunk[fed..], &mut buf, Flush::Continue)?;
        fed += st.input_consumed;
        out.extend_from_slice(&buf[..st.output_produced]);
    }
}
loop {
    let st = enc.stream(&[], &mut buf, Flush::End)?;
    out.extend_from_slice(&buf[..st.output_produced]);
    if st.done {
        break;
    }
}
assert_eq!(rusty_zstd::decompress(&out)?, b"first chunk second chunk");
# Ok::<(), rusty_zstd::Error>(())
```

Dictionaries, trained from your own samples — the win that matters for many small
records:

```rust
use rusty_zstd::{compress_using_dict, decompress_using_dict, train, Dictionary, TrainOptions};

let samples: Vec<Vec<u8>> = (0..256)
    .map(|i| format!("{{\"event\":\"click\",\"id\":{i},\"session\":\"abc123\"}}").into_bytes())
    .collect();
let refs: Vec<&[u8]> = samples.iter().map(|s| s.as_slice()).collect();

let raw = train(&refs, TrainOptions::default())?;    // fastcover, d=8 steps=4
let dict = Dictionary::from_bytes(&raw)?;

let packed = compress_using_dict(&samples[0], &dict, 3)?;
assert_eq!(decompress_using_dict(&packed, &dict)?, samples[0]);
# Ok::<(), rusty_zstd::Error>(())
```

## What is in here

| Area | Surface |
|---|---|
| **One-shot** | `compress`, `decompress`, `decompress_into`, `compress_bound`, `content_size`, `find_frame_compressed_size` |
| **Reused context** | `Decompressor::decompress_into` and `decompress_into_with_limit`: one-shot decoding that keeps its tables from call to call, for many small frames |
| **Options** | `CompressOptions`, `AdvancedOptions`, `DecompressOptions`, `CompressionParameters`, `Strategy` |
| **Streaming** | `Compressor`, `Decompressor`, `Flush`, `StreamStatus`, and the four recommended-buffer-size helpers |
| **Dictionaries** | `Dictionary`, `compress_using_dict`, `decompress_using_dict`, `compress_using_prefix` (patch-from), `train` + `TrainOptions` / `TrainAlgo` |
| **Long-range** | `LdmParams`, `DEFAULT_LONG_WINDOW_LOG` |
| **Seekable** | `compress_seekable`, `decompress_frame_at`, `parse_seek_table`, `SeekTable`, `SeekEntry` |
| **Multi-thread** | `compress_mt`, `default_nb_workers`, `resolve_job_size`, `overlap_size` |
| **Inspection** | `get_frame_header`, `FrameHeader`, `FrameKind`, `inspect_frames`, `ListedFrame` |
| **Checksum** | `xxh64` — the frame content hash, usable on its own |

Items marked `#[doc(hidden)]` are campaign instrumentation for the repository's
own benchmark harness. Since 0.5.0 they exist only with the `bench-arms`
feature; they carry **no semver promise** and may be renamed or removed in any
release.

## Performance

**0.5.4: decoding is 1.3× as fast as C zstd 1.5.7** on 64-bit x86 with AVX2,
BMI2 and `std`. (0.5.3 had made it 2.4× as fast as 0.5.2.) Both decoders in one process on the
same frames (six silesia files capped at 8 MiB), our speed relative to C's:

| decode | dickens | samba | x-ray | mozilla | nci | xml |
|---|---:|---:|---:|---:|---:|---:|
| L1 | **1.32×** | **1.31×** | **1.47×** | **1.19×** | **1.32×** | **1.34×** |
| L3 | **1.37×** | **1.33×** | **1.39×** | **1.19×** | **1.33×** | **1.37×** |
| L9 | **1.41×** | **1.32×** | **1.36×** | **1.16×** | **1.27×** | **1.32×** |
| L19 | **1.46×** | **1.31×** | **1.42×** | **1.22×** | **1.33×** | **1.33×** |

Since 0.5.10 the sequence loop is assembly on AArch64 too (Linux, macOS,
Android). [@rickeyski](https://github.com/rickeyski) measured large inputs at
0.70 to 0.96 of C zstd 1.6.0's time on a Raspberry Pi 5 and on Graviton 4 and 5
([#68](https://github.com/Remade-With-Rust/rusty_zstd/pull/68)). Other targets
use Rust loops and gain less. The method for the table is in the
[repository README](https://github.com/Remade-With-Rust/rusty_zstd#decode-in-the-codec);
the tables further down are from 0.4.0.

**0.5.5: calls in a row share their tables.** The one-shot functions no longer
allocate them anew for each frame (`std` builds), and a `Decompressor` can decode whole frames
too, for callers that keep one; that API is [@rickeyski](https://github.com/rickeyski)'s.
CPU cycles, mean of 100-frame sets cut from `xml`, `dickens` and `x-ray` at level 3:

| frame | one-shot, against 0.5.4 | against `ZSTD_decompress` | our reused `Decompressor` against a reused `DCtx` |
|---:|---:|---:|---:|
| 100 B | -15% | 1.75× its speed | **0.94×** |
| 256 B | -11% | 1.37× | **0.84×** |
| 1 KiB | -9% | 1.26× | **0.85×** |
| 4 KiB | -8% | 1.23× | 1.00× |
| 16 KiB | -5% | 1.31× | 1.21× |

With a dictionary, C's reused context stays well ahead on small frames: ours has
0.57× its speed at 100 B and 0.78× at 4 KiB.

**0.5.7: small messages compress up to twice as fast**, and up to 1 KiB that is
level with C zstd or ahead of it. Our one-shot `compress_with` against libzstd 1.5.7 with a
reused context, our speed relative to C's:

| message | L1, 0.5.6 | **L1, 0.5.7** | L1 size vs C | L3, 0.5.6 | **L3, 0.5.7** | L3 size vs C |
|---:|---:|---:|---:|---:|---:|---:|
| 100 B | 0.53× | **1.06×** | 0% | 0.53× | **1.07×** | -0.6% |
| 256 B | 0.57× | **1.10×** | +2.6% | 0.56× | **1.06×** | +0.3% |
| 1 KiB | 0.60× | **1.06×** | +5.6% | 0.60× | 0.99× | +2.4% |
| 4 KiB | 0.71× | 0.84× | +6.3% | 0.67× | 0.80× | +2.6% |
| 16 KiB | 0.94× | 0.99× | +6.4% | 0.80× | 0.84× | +2.9% |

C still leads at 4 KiB, and at 16 KiB at level 3, and its output is smaller in most
rows. Part of the work is [@rickeyski](https://github.com/rickeyski)'s.

100 messages each from four silesia files, no checksum, CPU cycles, the lower of two
runs. The method is in the repository README.

**0.4.0: small frames decode 4–6× faster.** For data compressed one row per
frame (SpaceDB-shaped JSON rows at level 3), decode time per row against 0.3.1
and against libzstd 1.5.7 in-process:

| row | **0.4.0** | 0.3.1 | libzstd `ZSTD_decompress` | libzstd, reused `DCtx` |
|---:|---:|---:|---:|---:|
| 128 B | **1.32 µs** | 7.14 µs | 1.80 µs | 0.92 µs |
| 256 B | **1.61 µs** | 7.66 µs | 1.95 µs | 1.07 µs |
| 512 B | **2.02 µs** | 8.17 µs | 2.14 µs | 1.22 µs |
| 1 KiB | **2.91 µs** | 8.91 µs | 2.42 µs | 1.48 µs |
| 4 KiB | **7.08 µs** | 12.41 µs | 4.50 µs | 3.48 µs |

Up to 512 B, 0.4.0 beat libzstd's one-shot API; libzstd with a reused
decompression context was 1.2–2× faster. Pinned, global
minimum over 10 rotated rounds, rusty_alloc 2.2.6 as the global allocator,
identical output on every arm. Method and the refuted alternatives:
[`docs/plans/small-frame-decode.md`](https://github.com/Remade-With-Rust/rusty_zstd/blob/main/docs/plans/small-frame-decode.md).

Both CLIs at their real defaults — `zstd -<lvl> <files>` against
`rzstd -<lvl> <files>`, no flags beyond the level, one invocation per run over
19 corpus files capped at 8 MiB each (143.9 MB), 10 alternating runs per arm,
pinned to one core, each arm decoding the other's output as the cross-check.
Ratios are C's time over ours: **above 1× we are faster.**

| level | encode vs C | decode vs C | size vs C |
|---|---:|---:|---:|
| L1 | **1.34×** | **2.14×** | +2.00% |
| L3 (default) | **1.08×** | **1.81×** | +1.76% |
| L9 | **1.09×** | **2.04×** | +0.29% |
| L19 | **1.30×** | **2.48×** | +3.82% |

Measured for 0.4.0 against the official zstd 1.5.7 binary; each cell is C's
fastest run over ours (the paired medians agree within 0.13). **Size** is the
full, uncapped corpus (355,593,492 bytes) and is deterministic. It was not
measured again for 0.5.7, which changes some small blocks.

**These are whole-program numbers (read + codec + write), and C's CLI is slow
at writing files on this host — the decode column is mostly that.** In the
codec alone (in-process, no checksum, no I/O, against `zstd -b -T1` on six
silesia files capped at 8 MiB) our encode runs at 0.89–1.30× of C's speed at
L1, 0.75–0.94× at L3, 0.90–1.09× at L9 and 1.17–1.49× at L19. Judge
end-user experience from the tables; judge codec work from
[`docs/plans/m7-anatomy.md`](https://github.com/Remade-With-Rust/rusty_zstd/blob/main/docs/plans/m7-anatomy.md).

**0.3.0 made encode 1.8× faster than 0.2.5** (geometric mean over six silesia
files at L1/3/5/7/9/12: 0.61× / 0.72× / 0.68× / 0.61× / 0.54× / 0.31× of the
0.2.5 time). L1–L3 output is byte-identical to 0.2.5; L4–L12 move to
libzstd's row match finder and emit smaller output (−1.8% to −2.9% over 18
corpora), with one corpus (`smallmsg-8m`) growing 2–3.6%. Details in the
[changelog](https://github.com/Remade-With-Rust/rusty_zstd/blob/main/crates/rusty_zstd/CHANGELOG.md).

## Correctness

Gated against facebook/zstd **v1.5.7** as an external process, in both
directions, every commit: C compresses → this decompresses bit-exact, and this
compresses → C's `zstd -t` and `zstd -d` accept it. The XXH64 checksum is gated
against the published vectors, and every SIMD kernel against its scalar twin.

## License

**MIT OR Apache-2.0**, at your option. No GPL/LGPL and no C anywhere in the
dependency tree — CI-enforced with `cargo-deny`.
