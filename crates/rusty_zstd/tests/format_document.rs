//! Rules of zstd's living format document (facebook/zstd,
//! `doc/zstd_compression_format.md`) that RFC 8878 does not state, or states
//! otherwise. RFC 8878 is the document's version 0.3.7; each test names the
//! version a rule comes from.
//!
//! The frames are built here from the document. Each one is decoded every way
//! this crate offers. When a C oracle is on disk, every frame the document
//! calls valid must decode there too, to the same bytes. Released libzstd
//! (1.6.0 and before) still accepts some of the corrupt frames, as the
//! document's companion `decompressor_permissive.md` lists, so those are not
//! put to it.

#![cfg(feature = "std")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use rusty_zstd::{Compressor, Decompressor, Dictionary, Error, Flush};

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

/// The oracle's output for `frame` (with `dict` as a raw-content
/// dictionary), or `None` if it rejects it.
fn c_decode(oracle: &Path, frame: &[u8], dict: Option<&[u8]>, tag: &str) -> Option<Vec<u8>> {
    let base = std::env::temp_dir().join(format!("rzstd-fdoc-{tag}-{}", std::process::id()));
    let (zst, dct) = (base.with_extension("zst"), base.with_extension("dict"));
    fs::write(&zst, frame).unwrap();
    let mut cmd = Command::new(oracle);
    cmd.args(["-d", "-q", "-c"]);
    if let Some(d) = dict {
        fs::write(&dct, d).unwrap();
        cmd.arg("-D").arg(&dct);
    }
    let out = cmd.arg(&zst).output().expect("spawn zstd");
    let _ = fs::remove_file(&zst);
    let _ = fs::remove_file(&dct);
    out.status.success().then_some(out.stdout)
}

const MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];

fn block_header(last: bool, kind: u32, size: usize) -> [u8; 3] {
    let h = ((size as u32) << 3) | (kind << 1) | u32::from(last);
    [h as u8, (h >> 8) as u8, (h >> 16) as u8]
}

/// A frame header with no Frame_Content_Size and a Window_Size of
/// `2^window_log`.
fn header(window_log: u32) -> Vec<u8> {
    let mut f = MAGIC.to_vec();
    f.extend_from_slice(&[0x00, ((window_log - 10) << 3) as u8]);
    f
}

fn push_block(f: &mut Vec<u8>, last: bool, kind: u32, body: &[u8]) {
    f.extend_from_slice(&block_header(last, kind, body.len()));
    f.extend_from_slice(body);
}

/// Bytes that differ from their neighbours.
fn pattern(n: usize, seed: u32) -> Vec<u8> {
    (0..n as u32)
        .map(|i| (i.wrapping_mul(0x9E37_79B1).wrapping_add(seed) >> 24) as u8)
        .collect()
}

/// A backward bitstream: the final-bit flag, then `fields` (value, bits) in
/// the order they are read.
fn backward(fields: &[(u32, u32)]) -> Vec<u8> {
    let (mut acc, mut n) = (1u128, 0);
    for &(v, bits) in fields {
        assert!(bits == 0 || v < 1 << bits);
        acc = (acc << bits) | u128::from(v);
        n += bits;
    }
    acc.to_le_bytes()[..(n as usize + 1).div_ceil(8)].to_vec()
}

/// An FSE table description of RFC 8878 4.1.1 for `dist`, which has no
/// zero probabilities (this writer has no repeat flags).
fn table_description(dist: &[i32], log: u32) -> Vec<u8> {
    let (mut bits, mut n) = (u64::from(log - 5), 4u32);
    let mut remaining = 1i32 << log;
    for &p in dist {
        assert!(p != 0 && remaining > 0);
        // Values 0 to remaining + 1; the first `low` of them take one bit fewer.
        let max = (remaining + 1) as u64;
        let width = 64 - max.leading_zeros();
        let low = (1u64 << width) - 1 - max;
        let v = (p + 1) as u64;
        let (code, used) = match v {
            v if v < low => (v, width - 1),
            v if v < 1 << (width - 1) => (v, width),
            v => (v + low, width),
        };
        bits |= code << n;
        n += used;
        remaining -= p.max(1);
    }
    assert_eq!(remaining, 0, "the distribution must fill the table");
    bits.to_le_bytes()[..n.div_ceil(8) as usize].to_vec()
}

/// The symbol of each state of a decoding table, spread as RFC 8878 4.1.1 says.
fn fse_symbols(dist: &[i32], log: u32) -> Vec<usize> {
    let size = 1usize << log;
    let mut sym = vec![usize::MAX; size];
    let mut high = size - 1;
    for (s, &p) in dist.iter().enumerate() {
        if p == -1 {
            sym[high] = s;
            high -= 1;
        }
    }
    let step = (size >> 1) + (size >> 3) + 3;
    let mut pos = 0usize;
    for (s, &p) in dist.iter().enumerate() {
        for _ in 0..p.max(0) {
            sym[pos] = s;
            pos = (pos + step) & (size - 1);
            while pos > high {
                pos = (pos + step) & (size - 1);
            }
        }
    }
    sym
}

// RFC 8878 3.1.1.3.2.2, the predefined distributions this file uses.
const ML_DIST: [i32; 53] = [
    1, 4, 3, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1, -1, -1,
];
const OF_DIST: [i32; 29] = [
    1, 1, 1, 1, 1, 1, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1,
];
const LL_DIST: [i32; 36] = [
    4, 3, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 1, 1, 1, 2, 2, 2, 2, 2, 2, 2, 2, 2, 3, 2, 1, 1, 1, 1, 1,
    -1, -1, -1, -1,
];

/// The Literals_Length code of `ll`, its extra bits and how many (RFC 8878
/// 3.1.1.3.2.1.1).
fn ll_code(ll: u32) -> (usize, u32, u32) {
    const BASE: [(u32, u32); 20] = [
        (16, 1),
        (18, 1),
        (20, 1),
        (22, 1),
        (24, 2),
        (28, 2),
        (32, 3),
        (40, 3),
        (48, 4),
        (64, 6),
        (128, 7),
        (256, 8),
        (512, 9),
        (1024, 10),
        (2048, 11),
        (4096, 12),
        (8192, 13),
        (16384, 14),
        (32768, 15),
        (65536, 16),
    ];
    if ll < 16 {
        return (ll as usize, 0, 0);
    }
    let i = BASE.iter().rposition(|&(b, _)| b <= ll).unwrap();
    let (base, bits) = BASE[i];
    assert!(ll - base < 1 << bits);
    (16 + i, ll - base, bits)
}

/// A compressed block of `lits` as Raw literals and ONE sequence
/// `(literals_length, match_length, offset_value)`, with a match length small
/// enough for a code without extra bits. `ll_table` is `None` for the
/// predefined Literals_Length table, or an FSE table description and its
/// distribution and accuracy log.
fn one_sequence_block(
    lits: &[u8],
    seq: (u32, u32, u32),
    ll_table: Option<(&[u8], &[i32], u32)>,
) -> Vec<u8> {
    let (ll, ml, ov) = seq;
    assert!((3..35).contains(&ml) && ov >= 1);
    let ((ll_code, ll_extra, ll_bits), ml_code) = (ll_code(ll), ml as usize - 3);
    let of_code = 31 - ov.leading_zeros();
    let state = |dist: &[i32], log: u32, code: usize| {
        fse_symbols(dist, log)
            .iter()
            .position(|&s| s == code)
            .expect("a state for the code") as u32
    };
    // Raw_Literals_Block, Size_Format 00 (5 bits of size) or 01 (12 bits).
    let mut body = match lits.len() {
        n if n < 32 => vec![(n << 3) as u8],
        n if n < 4096 => (((n << 4) | 0b0100) as u16).to_le_bytes().to_vec(),
        _ => unreachable!(),
    };
    body.extend_from_slice(lits);
    body.push(1); // Number_of_Sequences
    let (ll_log, ll_state) = match ll_table {
        None => {
            body.push(0x00); // all Predefined_Mode
            (6, state(&LL_DIST, 6, ll_code))
        }
        Some((desc, dist, log)) => {
            body.push(2 << 6); // Literals_Lengths_Mode FSE_Compressed_Mode
            body.extend_from_slice(desc);
            (log, state(dist, log, ll_code))
        }
    };
    body.extend_from_slice(&backward(&[
        (ll_state, ll_log),
        (state(&OF_DIST, 5, of_code as usize), 5),
        (state(&ML_DIST, 6, ml_code), 6),
        (ov - (1 << of_code), of_code),
        (ll_extra, ll_bits),
    ]));
    body
}

/// Every way to decode `frame`: one-shot, on a reused decoder, and streamed;
/// with `dict` as a dictionary and as a prefix where given.
fn decode_all(frame: &[u8], dict: Option<&[u8]>) -> Vec<(&'static str, Result<Vec<u8>, Error>)> {
    let streamed = |mut d: Decompressor| {
        let mut buf = vec![0u8; 1 << 16];
        d.stream(frame, &mut buf, true).map(|s| {
            assert!(s.done, "the stream did not finish the frame");
            buf[..s.output_produced].to_vec()
        })
    };
    let reused = |mut d: Decompressor| {
        let mut into = Vec::new();
        d.decompress_into(&mut into, frame).map(|_| into)
    };
    match dict {
        None => vec![
            ("decompress", rusty_zstd::decompress(frame)),
            ("decompress_into", reused(Decompressor::new())),
            ("stream", streamed(Decompressor::new())),
        ],
        Some(d) => {
            let with_dict = || {
                let mut x = Decompressor::new();
                x.set_dictionary(Dictionary::raw(d.to_vec()));
                x
            };
            let with_prefix = || {
                let mut x = Decompressor::new();
                x.set_prefix(d);
                x
            };
            vec![
                (
                    "decompress_using_dict",
                    rusty_zstd::decompress_using_dict(frame, &Dictionary::raw(d.to_vec())),
                ),
                (
                    "decompress_using_prefix",
                    rusty_zstd::decompress_using_prefix(frame, d),
                ),
                ("dictionary, decompress_into", reused(with_dict())),
                ("dictionary, stream", streamed(with_dict())),
                ("prefix, decompress_into", reused(with_prefix())),
                ("prefix, stream", streamed(with_prefix())),
            ]
        }
    }
}

/// `frame` decodes to `want` every way, and in the C oracle when there is one.
fn valid(name: &str, frame: &[u8], dict: Option<&[u8]>, want: &[u8]) {
    assert_eq!(
        rusty_zstd::find_frame_compressed_size(frame),
        Ok(frame.len()),
        "{name}"
    );
    for (how, got) in decode_all(frame, dict) {
        assert_eq!(got.as_deref(), Ok(want), "{name} ({how})");
    }
    if let Some(o) = find_oracle() {
        let tag: String = name.chars().filter(char::is_ascii_alphanumeric).collect();
        assert_eq!(
            c_decode(&o, frame, dict, &tag).as_deref(),
            Some(want),
            "{name}: the C oracle"
        );
    }
}

/// `frame` is rejected every way, with `err`.
fn corrupt(name: &str, frame: &[u8], dict: Option<&[u8]>, err: Error) {
    for (how, got) in decode_all(frame, dict) {
        assert_eq!(got.map(|v| v.len()), Err(err), "{name} ({how})");
    }
}

/// RFC 8878 4.1.1 and the document alike: "There must be two or more symbols
/// with non-zero probabilities." A table of one symbol is what `RLE_Mode` is
/// for; libzstd 1.6.0 and before decode one anyway.
#[test]
fn fse_table_of_one_symbol_is_corrupt() {
    // Accuracy_Log 5. One symbol: all 32 on Literals_Length code 0. Two: 31
    // on code 0 and 1 on code 1.
    let frame = |dist: &[i32]| {
        let mut f = header(10);
        push_block(&mut f, false, 0, b"abcd");
        // No literals; a match of 4 at offset 4.
        let desc = table_description(dist, 5);
        push_block(
            &mut f,
            true,
            2,
            &one_sequence_block(&[], (0, 4, 4 + 3), Some((&desc, dist, 5))),
        );
        f
    };
    valid("two symbols", &frame(&[31, 1]), None, b"abcdabcd");
    corrupt("one symbol", &frame(&[32]), None, Error::Corruption);
}

/// 0.4.5: "Both the `Block_Content` and the decompressed size of any block in
/// the frame must be no larger than `Block_Maximum_Size`." An RLE block's
/// content is its one byte, so it does not fit a `Block_Maximum_Size` of 0:
/// a Single_Segment frame whose Frame_Content_Size is 0.
#[test]
fn rle_block_content_counts_against_block_maximum_size() {
    let frame = |fcs: u8, kind: u32, size: usize, body: &[u8]| {
        let mut f = MAGIC.to_vec();
        f.extend_from_slice(&[0x20, fcs]); // Single_Segment, 1-byte Frame_Content_Size
        f.extend_from_slice(&block_header(true, kind, size));
        f.extend_from_slice(body);
        f
    };
    corrupt(
        "RLE block of 0 bytes, maximum 0",
        &frame(0, 1, 0, b"a"),
        None,
        Error::BlockTooLarge,
    );
    valid(
        "Raw block of 0 bytes, maximum 0",
        &frame(0, 0, 0, b""),
        None,
        b"",
    );
    valid(
        "RLE block of 1 byte, maximum 1",
        &frame(1, 1, 1, b"a"),
        None,
        b"a",
    );
    let mut f = header(10);
    f.extend_from_slice(&block_header(true, 1, 0));
    f.push(b'a');
    valid("RLE block of 0 bytes in a 1 KiB window", &f, None, b"");

    // Finding a frame's size walks its blocks without decoding them, and
    // checked no RLE block at all: not even one that regenerates too much.
    corrupt(
        "RLE block of 2 bytes, maximum 1",
        &frame(1, 1, 2, b"a"),
        None,
        Error::BlockTooLarge,
    );
    for (name, f) in [
        ("of 0 bytes, maximum 0", frame(0, 1, 0, b"a")),
        ("of 2 bytes, maximum 1", frame(1, 1, 2, b"a")),
    ] {
        assert_eq!(
            rusty_zstd::find_frame_compressed_size(&f),
            Err(Error::BlockTooLarge),
            "RLE block {name}"
        );
    }
}

/// 0.4.6: "all offsets leading to previously decoded data must be less than
/// or equal to `Window_Size`. In other words, an offset equal to
/// `Window_Size` is valid." And of a dictionary: "As long as the amount of
/// data decoded from this frame is less than `Window_Size`, sequence commands
/// may specify offsets longer than the total length of decoded output so far
/// to reference back to the dictionary, even parts of the dictionary with
/// offsets larger than `Window_Size`. Once `Window_Size` bytes have been
/// decoded from this frame, the dictionary is dropped".
///
/// The document does not say where in a block the dictionary goes. libzstd
/// 1.6.0 decides as a block starts: a block that starts short of
/// `Window_Size` may reach it all the way through. So does this crate.
#[test]
fn window_size_offsets_and_the_dictionary() {
    const WINDOW: usize = 1024;
    // `decoded` bytes in a Raw block, then a block of `lits` and one match.
    let frame = |decoded: &[u8], lits: &[u8], ml: u32, offset: u32| {
        let mut f = header(10);
        push_block(&mut f, false, 0, decoded);
        let seq = (lits.len() as u32, ml, offset + 3);
        push_block(&mut f, true, 2, &one_sequence_block(lits, seq, None));
        f
    };
    let full = pattern(WINDOW, 1);

    // Offsets up to Window_Size into this frame's output, without a dictionary.
    let at_window = [&full[..], &full[..4]].concat();
    valid(
        "offset = Window_Size",
        &frame(&full, &[], 4, 1024),
        None,
        &at_window,
    );
    corrupt(
        "offset = Window_Size + 1",
        &frame(&full, &[], 4, 1025),
        None,
        Error::Corruption,
    );

    // A block that starts with 1023 bytes decoded: a match of the
    // dictionary's last 3 bytes, at an offset past Window_Size, right away and
    // after 1000 literals.
    let dict = pattern(100, 2);
    let short = &full[..WINDOW - 1];
    let lits = pattern(1000, 3);
    let reach = [short, &dict[97..]].concat();
    valid(
        "into the dictionary from 1023",
        &frame(short, &[], 3, 1026),
        Some(&dict),
        &reach,
    );
    let reach = [short, &lits, &dict[97..]].concat();
    valid(
        "into the dictionary from 2023",
        &frame(short, &lits, 3, 2026),
        Some(&dict),
        &reach,
    );
    // A block that starts with Window_Size decoded: the same 3 bytes are out of reach.
    corrupt(
        "into the dictionary from 1024",
        &frame(&full, &[], 3, 1027),
        Some(&dict),
        Error::Corruption,
    );
    corrupt(
        "into the dictionary from 2024",
        &frame(&full, &lits, 3, 2027),
        Some(&dict),
        Error::Corruption,
    );
    // While this frame's own output stays in reach, up to Window_Size back.
    valid(
        "offset = Window_Size with a dictionary",
        &frame(&full, &[], 4, 1024),
        Some(&dict),
        &at_window,
    );
}

/// 0.4.8: "The values 2^64-2 and 2^64-1 are reserved, they are not valid
/// `Frame_Content_Size`. ... an encoder must not write them, and a decoder
/// must reject a frame that does." libzstd uses them as its "error" and
/// "unknown" sentinels.
#[test]
fn reserved_content_sizes_are_corrupt() {
    let frame = |fcs: u64| {
        let mut f = MAGIC.to_vec();
        f.extend_from_slice(&[0xC0, 0x00]); // an 8-byte Frame_Content_Size, a 1 KiB window
        f.extend_from_slice(&fcs.to_le_bytes());
        push_block(&mut f, true, 0, b"ABC");
        f
    };
    for fcs in [u64::MAX, u64::MAX - 1] {
        corrupt(
            &format!("Frame_Content_Size {fcs}"),
            &frame(fcs),
            None,
            Error::Corruption,
        );
        assert_eq!(
            rusty_zstd::content_size(&frame(fcs)),
            Err(Error::Corruption),
            "{fcs}"
        );
    }
    // The next value down is a size like any other: only too large to be right here.
    let below = frame(u64::MAX - 2);
    assert_eq!(rusty_zstd::content_size(&below), Ok(Some(u64::MAX - 2)));
    assert!(rusty_zstd::decompress(&below).is_err());
    valid("Frame_Content_Size 3", &frame(3), None, b"ABC");

    // The encoder will not write them: a pledge of either fails before any output.
    for pledge in [u64::MAX, u64::MAX - 1] {
        let mut c = Compressor::new(3).unwrap();
        c.set_pledged_src_size(pledge);
        let mut out = [0u8; 64];
        assert_eq!(
            c.stream(b"ABC", &mut out, Flush::Continue)
                .map(|s| s.output_produced),
            Err(Error::ContentSizeTooLarge),
            "pledge {pledge}"
        );
    }
    let mut c = Compressor::new(3).unwrap();
    c.set_pledged_src_size(3);
    let mut out = [0u8; 64];
    let s = c.stream(b"ABC", &mut out, Flush::End).unwrap();
    assert!(s.done);
    assert_eq!(
        rusty_zstd::decompress(&out[..s.output_produced]).as_deref(),
        Ok(&b"ABC"[..])
    );
}

/// 0.4.9: of the FSE table that compresses Huffman weights, "the maximum
/// symbol value is 11": weights go from 0 to 11, so a table naming symbol 12
/// or above is corrupt. RFC 8878 left it at 255, which libzstd 1.6.0 and
/// before still accept.
#[test]
fn huffman_weights_table_stops_at_symbol_11() {
    // Two weights, both 1, for literals 0 and 1; literal 2's weight is 2 by
    // completion (RFC 8878 4.2.1). Codes: 0 is 00, 1 is 01, 2 is 1.
    let frame = |dist: &[i32]| {
        let log = 5;
        let symbols = fse_symbols(dist, log);
        let ones: Vec<u32> = (0..symbols.len())
            .filter(|&s| symbols[s] == 1)
            .map(|s| s as u32)
            .collect();
        // State1, then State2, and no bits after: State1's update has none to
        // read, so the stream ends with State2's symbol (4.2.1.2).
        let weights = backward(&[(ones[0], log), (ones[1], log)]);
        let mut tree = table_description(dist, log);
        tree.extend_from_slice(&weights);
        tree.insert(0, tree.len() as u8); // headerByte: FSE, compressed size
        let literals = [2u8, 0, 1, 2, 2];
        let stream = backward(&[(1, 1), (0, 2), (1, 2), (1, 1), (1, 1)]);
        let csize = tree.len() + stream.len();
        let h = 2u32 | ((literals.len() as u32) << 4) | ((csize as u32) << 14);
        let mut body = vec![h as u8, (h >> 8) as u8, (h >> 16) as u8];
        body.extend_from_slice(&tree);
        body.extend_from_slice(&stream);
        body.push(0); // Number_of_Sequences
        let mut f = header(10);
        push_block(&mut f, true, 2, &body);
        (f, literals)
    };
    // Symbols 0 to 11, each present.
    let mut upto11 = [1i32; 12];
    (upto11[0], upto11[1]) = (11, 11);
    let (f, want) = frame(&upto11);
    valid("weights table up to symbol 11", &f, None, &want);
    // The same, with a point of symbol 0's moved to symbol 12.
    let mut upto12 = [1i32; 13];
    (upto12[0], upto12[1]) = (10, 11);
    corrupt(
        "weights table up to symbol 12",
        &frame(&upto12).0,
        None,
        Error::Corruption,
    );
}

/// A compressed block of Huffman-coded literals and no sequences. `tree` is a
/// Huffman tree description; with four streams the jump table is written
/// from the first three.
fn huffman_literals_block(regen: usize, tree: &[u8], streams: &[&[u8]]) -> Vec<u8> {
    let four = streams.len() == 4;
    let mut payload = tree.to_vec();
    if four {
        for s in &streams[..3] {
            payload.extend_from_slice(&(s.len() as u16).to_le_bytes());
        }
    }
    for s in streams {
        payload.extend_from_slice(s);
    }
    // Compressed_Literals_Block, Size_Format 00 (one stream) or 01 (four),
    // both sizes in 10 bits.
    let h = 2 | (u32::from(four) << 2) | ((regen as u32) << 4) | ((payload.len() as u32) << 14);
    let mut body = vec![h as u8, (h >> 8) as u8, (h >> 16) as u8];
    body.extend_from_slice(&payload);
    body.push(0); // Number_of_Sequences
    body
}

/// Weights 1 and 1 for literals 0 and 1, given directly (headerByte 127 + 2,
/// then one nibble each); literal 2's weight is 2 by completion. Codes: 0 is
/// 00, 1 is 01, 2 is 1.
const TREE_1_1: [u8; 2] = [0x81, 0x11];

/// 0.3.9: "`Compressed_Size` can never be `==0`. Even in single-stream
/// scenario, assuming an empty content, it must be `>=1`, since it contains
/// at least the final end bit flag", and "`Stream4_Size` is necessarily
/// `>= 1`". A stream that decodes no literal still holds that byte.
#[test]
fn huffman_streams_hold_their_end_bit_byte() {
    let frame = |regen, streams: &[&[u8]]| {
        let mut f = header(10);
        push_block(
            &mut f,
            true,
            2,
            &huffman_literals_block(regen, &TREE_1_1, streams),
        );
        f
    };
    // Six literals in four streams: 2 + 2 + 2, and none in the fourth.
    let two = backward(&[(1, 1), (1, 1)]);
    let flag = backward(&[]);
    valid(
        "fourth stream of the flag alone",
        &frame(6, &[&two, &two, &two, &flag]),
        None,
        &[2; 6],
    );
    corrupt(
        "fourth stream of 0 bytes",
        &frame(6, &[&two, &two, &two, &[]]),
        None,
        Error::Corruption,
    );
    // One stream and no literals.
    valid(
        "one stream of the flag alone",
        &frame(0, &[&flag]),
        None,
        &[],
    );
    corrupt(
        "one stream of 0 bytes",
        &frame(0, &[&[]]),
        None,
        Error::Corruption,
    );
}

/// 0.3.8: the last weight is deduced "by completing to the nearest power of
/// 2. It's necessarily non 0. If it's not possible to reach a clean power of
/// 2 with a single `Weight` value, the Huffman Tree Description is considered
/// invalid." And "the least frequent symbol receives a `Weight` of 1.
/// Consequently, the `Weight` 1 is necessarily present."
#[test]
fn huffman_last_weight_completes_to_a_power_of_2() {
    // Literals 2, 0, 1 under codes 1, 00, 01.
    let stream = backward(&[(1, 1), (0, 2), (1, 2)]);
    let frame = |tree: &[u8]| {
        let mut f = header(10);
        push_block(
            &mut f,
            true,
            2,
            &huffman_literals_block(3, tree, &[&stream]),
        );
        f
    };
    valid("weights 1, 1 (and 2)", &frame(&TREE_1_1), None, &[2, 0, 1]);
    // 4 + 1 = 5: the next power of 2 is 8, and 3 is no single weight's share.
    corrupt(
        "weights 3, 1",
        &frame(&[0x81, 0x31]),
        None,
        Error::Corruption,
    );
    // 2 + 2 = 4 completes with a weight of 3 to 8, but no weight is 1: the
    // same code lengths as weights 1, 1 and 2, one step up. libzstd 1.5.7,
    // 1.6.0 and `dev` reject it too.
    corrupt(
        "weights 2, 2 (and 3)",
        &frame(&[0x81, 0x22]),
        None,
        Error::Corruption,
    );
    // 0: nothing to complete.
    corrupt(
        "weights 0, 0",
        &frame(&[0x81, 0x00]),
        None,
        Error::Corruption,
    );
}

/// 0.4.7: "raw content dictionaries have no minimum size, a dictionary
/// smaller than 8 bytes is always raw content", even one that starts with
/// the dictionary magic number.
#[test]
fn raw_dictionaries_under_8_bytes() {
    let magic_led = [0x37, 0xA4, 0x30, 0xEC, b'x', b'y', b'z'];
    for dict in [&b"abcdef"[..], &magic_led[..]] {
        let d = Dictionary::from_bytes(dict).expect("raw content");
        assert_eq!((d.id(), d.content()), (0, dict), "{dict:?}");
        // One match of the whole dictionary.
        let n = dict.len() as u32;
        let mut f = header(10);
        push_block(
            &mut f,
            true,
            2,
            &one_sequence_block(&[], (0, n, n + 3), None),
        );
        valid("a match of the whole dictionary", &f, Some(dict), dict);
        assert_eq!(
            rusty_zstd::decompress_using_dict(&f, &d).as_deref(),
            Ok(dict)
        );
    }
}
