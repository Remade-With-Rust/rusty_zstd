# guardfuzz -- the decoder with every buffer against an inaccessible page

`main.rs` (Windows) replaces the allocator: each allocation of a decode ends
right before a page that may not be touched, or starts right after one, in
turn. A read or write one byte outside crashes at once. Miri and the
sanitizers cannot see into `seqasm.rs` and `hufasm.rs`; this can. Of the four
Huffman streams it sees only strays past the section and 16 bytes: they lie side
by side in one buffer. Their own bounds are tested in `hufasm.rs`.

Build it as a scratch crate with rusty_zstd as the dependency `new`, then
`guard <seconds>`. `guard 1 selftest` reads one byte too far on purpose and
must crash. 2026-12-23: 343,957 frames of the final 0.5.3 loop, half of them
corrupted, dictionaries and streaming included, no stray access. 2026-12-24, with
`hufasm.rs`: 809,687 frames, likewise. x-ray is in the list for its long literal
sections: without it hardly any gets the widest Huffman table.

`low.rs` puts the output at the lowest addresses Windows gives out and offers
offsets larger than those addresses. The match source then wraps below zero,
which an unsigned compare takes for a high address: the loop's first version
read there and crashed. All 192 frames must be refused.

On 32-bit targets offsets and sizes wrap in the Rust code as well:
`tests/format_corners.rs`, which CI also runs as an i686 program.
