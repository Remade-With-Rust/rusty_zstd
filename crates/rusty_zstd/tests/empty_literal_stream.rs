//! A one-stream Huffman literals section with Regenerated_Size 0.
//!
//! RFC 8878 4.2.2: "If a bitstream is not entirely and exactly consumed,
//! hence reaching exactly its beginning position with all bits consumed, the
//! decoding process is considered faulty." A stream that decodes no symbol
//! must therefore hold nothing but its final-bit flag. 0.5.5 and earlier
//! skipped the stream when there was nothing to decode, and accepted a stream
//! with bits left over, or with a whole symbol in it, as empty literals.
//! libzstd 1.5.7 and 1.6.0 reject those.
//!
//! The frames are built here from the RFC alone: one compressed block, no
//! sequences, and a two-symbol Huffman tree in direct representation ('@' and
//! 'A', one bit each). When a C oracle is on disk each frame is also run
//! through it, and it must agree on every one. Every case also runs as a
//! treeless second block, after a first block large enough for the wide table
//! of `hufasm.rs` on a CPU it supports.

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
    let path = std::env::temp_dir().join(format!("rzstd-lit0-{tag}-{}.zst", std::process::id()));
    fs::write(&path, frame).unwrap();
    let out = Command::new(oracle)
        .args(["-d", "-q", "-c"])
        .arg(&path)
        .output()
        .expect("spawn zstd");
    let _ = fs::remove_file(&path);
    out.status.success().then_some(out.stdout)
}

/// One Huffman stream for a run of '@' (code 0) and 'A' (code 1), with
/// `unread` zero bits between the symbols and the final-bit flag.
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

/// A compressed block of literals and no sequences: Compressed (2), with the
/// tree, or Treeless (3), using the previous block's. One stream unless
/// `four` is given.
fn literals_block(treeless: bool, regen: usize, one: &[u8], four: Option<[&[u8]; 4]>) -> Vec<u8> {
    let mut body = if treeless { Vec::new() } else { tree() };
    let kind = if treeless { 3 } else { 2 };
    let mut block = match four {
        None => {
            body.extend_from_slice(one);
            // Size_Format 00: one stream, 10-bit sizes, a 3-byte header.
            assert!(regen < 1024 && body.len() < 1024);
            (kind | (regen << 4) | (body.len() << 14)).to_le_bytes()[..3].to_vec()
        }
        Some(streams) => {
            for s in &streams[..3] {
                body.extend_from_slice(&u16::try_from(s.len()).unwrap().to_le_bytes());
            }
            for s in streams {
                body.extend_from_slice(s);
            }
            // Size_Format 10: four streams, 14-bit sizes, a 4-byte header.
            assert!(regen < 1 << 14 && body.len() < 1 << 14);
            (kind | (2 << 2) | (regen << 4) | (body.len() << 18)).to_le_bytes()[..4].to_vec()
        }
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

/// A frame for one one-stream literals section of `regen` literals. Primed,
/// the section is a Treeless second block after `PRIMER` literals with the
/// same tree.
fn frame(primed: bool, regen: usize, stream: &[u8]) -> Vec<u8> {
    // No single segment and a 4 KiB window: a single-segment frame's window
    // is its content size, and a block may not be larger than the window.
    let mut f = vec![0x28, 0xB5, 0x2F, 0xFD, 0x00, 0x10];
    if primed {
        let mut zeros = vec![0u8; PRIMER / 4 / 8];
        zeros.push(1);
        let first = literals_block(false, PRIMER, &[], Some([&zeros, &zeros, &zeros, &zeros]));
        f.extend_from_slice(&block_header(false, &first));
        f.extend_from_slice(&first);
    }
    let block = literals_block(primed, regen, stream, None);
    f.extend_from_slice(&block_header(true, &block));
    f.extend_from_slice(&block);
    f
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
    let valid = |name, text: &[u8]| Case {
        name,
        frame: frame(primed, text.len(), &stream(text, 0)),
        want: Some([&prefix[..], text].concat()),
    };
    let corrupt = |name, regen, s: Vec<u8>| Case {
        name,
        frame: frame(primed, regen, &s),
        want: None,
    };
    vec![
        valid("r0, the flag alone", b""),
        // The builder is right: these decoded before too.
        valid("r1", b"A"),
        valid("r5", b"A@@AA"),
        corrupt("r0, an unread bit", 0, stream(b"", 1)),
        corrupt("r0, 16 unread bits", 0, stream(b"", 16)),
        corrupt("r0, a symbol in the stream", 0, stream(b"A", 0)),
        corrupt("r0, eight symbols in the stream", 0, stream(b"A@AA@@@A", 0)),
        corrupt("r2, an unread bit", 2, stream(b"@A", 1)),
    ]
}

#[test]
fn empty_literal_stream_is_consumed_exactly() {
    check(false);
}

/// The same sections, treeless after a section large enough for the wide
/// table.
#[test]
fn empty_literal_stream_after_a_large_section() {
    check(true);
}

fn check(primed: bool) {
    let oracle = find_oracle();
    if oracle.is_none() {
        eprintln!("no C oracle (RUSTY_ZSTD_ORACLE or third_party/zstd/extracted): rusty_zstd only");
    }
    let mut reused = rusty_zstd::Decompressor::new();
    for (i, c) in cases(primed).iter().enumerate() {
        if let Some(o) = &oracle {
            assert_eq!(
                c_decode(o, &c.frame, &format!("{}{i}", u8::from(primed))),
                c.want,
                "{}: the C oracle disagrees with the RFC reading here",
                c.name
            );
        }
        // One-shot, on a reused decoder, and streamed.
        let one = rusty_zstd::decompress(&c.frame);
        let mut into = Vec::new();
        let kept = reused.decompress_into(&mut into, &c.frame).map(|_| into);
        let mut buf = vec![0u8; 8192];
        let streamed = rusty_zstd::Decompressor::new()
            .stream(&c.frame, &mut buf, true)
            .map(|s| {
                assert!(s.done, "{}: the stream did not finish the frame", c.name);
                buf[..s.output_produced].to_vec()
            });
        for (how, got) in [
            ("decompress", one),
            ("decompress_into", kept),
            ("stream", streamed),
        ] {
            match &c.want {
                Some(w) => assert_eq!(got.as_ref().ok(), Some(w), "{} ({how}): {got:?}", c.name),
                None => assert!(
                    got.is_err(),
                    "{} ({how}): accepted a corrupt frame as {:?} bytes",
                    c.name,
                    got.map(|v| v.len())
                ),
            }
        }
    }
}
