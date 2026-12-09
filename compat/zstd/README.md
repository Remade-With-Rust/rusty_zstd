# `zstd` compat shim (not published)

A package named `zstd` at version `0.13.3` that serves the `zstd` crate's API
from rusty_zstd. Patch it in, and anything depending on `zstd ^0.13` (parquet,
arrow-ipc and the DataFusion stack above them) compresses and decompresses
through rusty_zstd. `zstd-safe` and `zstd-sys` (C) leave the graph.

```toml
[patch.crates-io]
zstd = { git = "https://github.com/Remade-With-Rust/rusty_zstd", tag = "rusty_zstd-v0.5.2" }
```

Then confirm the swap took. A stale lockfile makes cargo skip a patch with only
a warning:

```sh
cargo update -p zstd
cargo tree -i zstd          # names .../rusty_zstd/compat/zstd
cargo tree | grep zstd-sys  # empty
```

Patching `zstd` to rusty_zstd itself does not work: cargo matches a patch on
the package name and the dependent's version requirement, so this package
carries upstream's name and version. That is also why it is never published;
the `zstd` name on crates.io belongs to upstream. rusty_zlib's
`compat/zlib-rs` uses the same pattern.

## What it covers

| `zstd` API | Here |
|---|---|
| `bulk::{Compressor, Decompressor}`: `new`, `with_dictionary`, `compress`, `decompress(data, capacity)`, `*_to_buffer`, `set_compression_level`, `include_checksum` | yes. `decompress` refuses to produce more than `capacity`, as libzstd does |
| `bulk::{compress, decompress}` | yes |
| `Encoder` / `Decoder` (`stream::write` / `stream::read`) over `std::io`, `auto_finish`, `single_frame`, `with_dictionary` | yes |
| `encode_all`, `decode_all` | yes |
| `DEFAULT_COMPRESSION_LEVEL`, `compression_level_range()` | yes; the range is rusty_zstd's -7..=22 |
| `zstd_safe::get_frame_content_size`, `compress_bound`, `min_c_level`, `max_c_level`, `CLEVEL_DEFAULT` | yes |
| `stream::raw` (the `Operation` trait async-compression drives), `dict` (training), advanced parameters | **no**. A dependent that needs them fails to compile, loudly |

Behaviour follows libzstd's library defaults, not the CLI's:

- there is no content checksum unless asked for;
- one-shot frames record their content size;
- level 0 means the default (3);
- levels outside -7..=22 are clamped, as libzstd clamps outside its own range.

Every upstream feature (`zstdmt`, `experimental`, `legacy`, ...) is accepted,
so a dependent's `features = [...]` list resolves, but none of them changes
anything.

## Checked against

parquet 58.4.2 and arrow-ipc 58.4.2, which are what DataFusion 54+ pulls in:

- the patched graph contains no `zstd-safe` and no `zstd-sys`;
- Parquet and Arrow IPC files written by the C-backed crates read back
  identically through the shim, and files written through the shim read back
  identically in the C-backed crates.
