//! 4-stream Huffman literals: the segment sizes RFC 8878 fixes.
//!
//! With four streams the literals header gives only the total
//! Regenerated_Size. Each of the first three streams decodes
//! `(Regenerated_Size + 3) / 4` bytes, and the fourth decodes the rest, "which
//! may be up to 3 bytes smaller". So the fourth segment is EMPTY when
//! Regenerated_Size is 6 or 9, and its stream must then hold no symbol.
//! facebook/zstd's format document (`doc/zstd_compression_format.md`, from
//! 0.3.8) also requires "a minimum of 6 bytes ... for the 4 streams mode", so
//! 4-stream sections of fewer than 6 literals are corrupt. RFC 8878 states no
//! minimum (its sizes run from 0); libzstd follows the document.
//!
//! The frames are built here from the RFC alone: one compressed block, no
//! sequences, and a two-symbol Huffman tree in direct representation ('@' and
//! 'A', one bit each). When a C oracle is on disk each frame is also run
//! through it, and it must agree on every one.
//!
//! Every case also runs as a treeless second block, after a first block of
//! 2048 literals with the same tree. A section that large gets the wide table
//! of `hufasm.rs` on a CPU it supports, and the treeless block then decodes its
//! four streams with that table too: the same segments, another decoder.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("crates/rusty_zstd -> repo root")
        .to_path_buf()
}

fn find_oracle() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("RUSTY_ZSTD_ORACLE") {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    let extracted = repo_root().join("third_party/zstd/extracted");
    walk(&extracted).ok()?.into_iter().find(|p| {
        p.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("zstd.exe") || n.eq_ignore_ascii_case("zstd"))
    })
}

fn walk(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for e in fs::read_dir(dir)? {
        let p = e?.path();
        if p.is_dir() {
            out.extend(walk(&p)?);
        } else {
            out.push(p);
        }
    }
    Ok(out)
}

/// The oracle's output for `frame`, or `None` if it rejects it.
fn c_decode(oracle: &Path, frame: &[u8], tag: &str) -> Option<Vec<u8>> {
    let path = std::env::temp_dir().join(format!("rzstd-4seg-{tag}-{}.zst", std::process::id()));
    fs::write(&path, frame).unwrap();
    let out = Command::new(oracle)
        .args(["-d", "-q", "-c"])
        .arg(&path)
        .output()
        .expect("spawn zstd");
    let _ = fs::remove_file(&path);
    out.status.success().then_some(out.stdout)
}

/// One Huffman stream for a run of '@' (code 0) and 'A' (code 1).
///
/// A stream is read backwards from its final-bit flag, so the first symbol
/// sits just below the flag and the last one in bit 0. `unread` puts that
/// many zero bits between the symbols and the flag: a stream with bits left
/// over, which a decoder must reject.
fn stream(syms: &[u8], unread: usize) -> Vec<u8> {
    let mut v: u64 = 0;
    let mut n = 0;
    for &c in syms.iter().rev() {
        assert!(c == b'@' || c == b'A');
        v |= u64::from(c == b'A') << n;
        n += 1;
    }
    n += unread;
    v |= 1 << n;
    v.to_le_bytes()[..n / 8 + 1].to_vec()
}

/// Huffman_Tree_Description, direct representation: 65 weights for symbols
/// 0..=64, all zero but '@' (64) at 1. The last symbol's weight is implied --
/// 'A' (65), 1 again -- so both codes are one bit, '@' = 0 and 'A' = 1.
fn tree() -> Vec<u8> {
    let mut w = [0u8; 66];
    w[64] = 1;
    let mut t = vec![127 + 65];
    t.extend(w.chunks(2).map(|p| (p[0] << 4) | p[1]));
    t
}

/// A compressed block of 4-stream literals and no sequences: Compressed (2),
/// with the tree, or Treeless (3), using the previous block's.
fn literals_block(treeless: bool, regen: usize, streams: [&[u8]; 4]) -> Vec<u8> {
    let mut body = if treeless { Vec::new() } else { tree() };
    for s in &streams[..3] {
        body.extend_from_slice(&u16::try_from(s.len()).unwrap().to_le_bytes());
    }
    for s in streams {
        body.extend_from_slice(s);
    }
    let kind = if treeless { 3 } else { 2 };
    let mut block = if regen < 1024 && body.len() < 1024 {
        // Size_Format 01: four streams, 10-bit sizes, a 3-byte header.
        (kind | (1 << 2) | (regen << 4) | (body.len() << 14)).to_le_bytes()[..3].to_vec()
    } else {
        // Size_Format 10: four streams, 14-bit sizes, a 4-byte header.
        assert!(regen < 1 << 14 && body.len() < 1 << 14);
        (kind | (2 << 2) | (regen << 4) | (body.len() << 18)).to_le_bytes()[..4].to_vec()
    };
    block.extend_from_slice(&body);
    block.push(0); // Number_of_Sequences = 0
    block
}

fn block_header(last: bool, block: &[u8]) -> [u8; 3] {
    let bh = usize::from(last) | (2 << 1) | (block.len() << 3);
    let b = bh.to_le_bytes();
    [b[0], b[1], b[2]]
}

/// Literals of the first block of a primed frame: '@' only, code 0, so each
/// of the four streams is 512 zero bits under its final-bit flag.
const PRIMER: usize = 2048;

/// A frame for one 4-stream literals section. Primed, the section is a
/// Treeless second block after `PRIMER` literals with the same tree.
fn frame_with(primed: bool, regen: usize, streams: [&[u8]; 4]) -> Vec<u8> {
    // No single segment and a 4 KiB window: a single-segment frame's window
    // is its content size, and a block may not be larger than the window.
    let mut f = vec![0x28, 0xB5, 0x2F, 0xFD, 0x00, 0x10];
    if primed {
        let mut zeros = vec![0u8; PRIMER / 4 / 8];
        zeros.push(1);
        let first = literals_block(false, PRIMER, [&zeros, &zeros, &zeros, &zeros]);
        f.extend_from_slice(&block_header(false, &first));
        f.extend_from_slice(&first);
    }
    let block = literals_block(primed, regen, streams);
    f.extend_from_slice(&block_header(true, &block));
    f.extend_from_slice(&block);
    f
}

/// A frame for `text` with the segments sized as the RFC sizes them.
fn split_frame(primed: bool, text: &[u8]) -> Vec<u8> {
    let seg = text.len().div_ceil(4);
    let s: Vec<Vec<u8>> = (0..4)
        .map(|i| {
            stream(
                &text[(i * seg).min(text.len())..((i + 1) * seg).min(text.len())],
                0,
            )
        })
        .collect();
    frame_with(primed, text.len(), [&s[0], &s[1], &s[2], &s[3]])
}

struct Case {
    name: &'static str,
    frame: Vec<u8>,
    /// `None`: the frame is corrupt and must be rejected.
    want: Option<Vec<u8>>,
}

fn cases(primed: bool) -> Vec<Case> {
    let prefix = if primed {
        vec![b'@'; PRIMER]
    } else {
        Vec::new()
    };
    let frame = |regen, streams| frame_with(primed, regen, streams);
    let valid = |name, text: &[u8]| Case {
        name,
        frame: split_frame(primed, text),
        want: Some([&prefix[..], text].concat()),
    };
    let corrupt = |name, frame| Case {
        name,
        frame,
        want: None,
    };
    let (a, at) = (&b"A"[..], &b"@"[..]);
    vec![
        // The fourth segment is empty.
        valid("r6 = 2+2+2+0", b"A@@AAA"),
        valid("r9 = 3+3+3+0", b"AA@@A@AAA"),
        // The fourth segment is short or full: these decoded before too.
        valid("r7 = 2+2+2+1", b"@A@AA@A"),
        valid("r8 = 2+2+2+2", b"A@A@@AA@"),
        valid("r10 = 3+3+3+1", b"AA@@A@AAA@"),
        valid("r12 = 3+3+3+3", b"A@AA@AA@@AAA"),
        // An empty fourth segment whose stream still holds data.
        corrupt(
            "r6, a symbol in the fourth stream",
            frame(
                6,
                [
                    &stream(b"A@", 0),
                    &stream(b"@A", 0),
                    &stream(b"AA", 0),
                    &stream(a, 0),
                ],
            ),
        ),
        corrupt(
            "r9, an unread bit in the fourth stream",
            frame(
                9,
                [
                    &stream(b"AA@", 0),
                    &stream(b"@A@", 0),
                    &stream(b"AAA", 0),
                    &stream(b"", 1),
                ],
            ),
        ),
        // Below the format document's 6-literal minimum for four streams.
        corrupt(
            "r4 = 1+1+1+1",
            frame(
                4,
                [&stream(a, 0), &stream(at, 0), &stream(a, 0), &stream(at, 0)],
            ),
        ),
        corrupt(
            "r3 = 1+1+1+0",
            frame(
                3,
                [
                    &stream(a, 0),
                    &stream(at, 0),
                    &stream(a, 0),
                    &stream(b"", 0),
                ],
            ),
        ),
        corrupt(
            "r5: three segments of 2 do not fit",
            frame(
                5,
                [
                    &stream(b"AA", 0),
                    &stream(b"@@", 0),
                    &stream(a, 0),
                    &stream(b"", 0),
                ],
            ),
        ),
        corrupt("r0", {
            let e = stream(b"", 0);
            frame(0, [&e, &e, &e, &e])
        }),
    ]
}

#[test]
fn four_stream_segment_sizes_follow_the_rfc() {
    check(false);
}

/// The same sections, treeless after a section large enough for the wide
/// table.
#[test]
fn four_stream_segment_sizes_after_a_large_section() {
    check(true);
}

fn check(primed: bool) {
    let oracle = find_oracle();
    if oracle.is_none() {
        eprintln!("no C oracle (RUSTY_ZSTD_ORACLE or third_party/zstd/extracted): rusty_zstd only");
    }
    for (i, c) in cases(primed).iter().enumerate() {
        if let Some(o) = &oracle {
            assert_eq!(
                c_decode(o, &c.frame, &format!("{}{i}", u8::from(primed))),
                c.want,
                "{}: the C oracle disagrees with the RFC reading here",
                c.name
            );
        }
        let got = rusty_zstd::decompress(&c.frame);
        match &c.want {
            Some(w) => assert_eq!(got.as_ref().ok(), Some(w), "{}: {got:?}", c.name),
            None => assert!(
                got.is_err(),
                "{}: accepted a corrupt frame: {got:?}",
                c.name
            ),
        }
    }
}
