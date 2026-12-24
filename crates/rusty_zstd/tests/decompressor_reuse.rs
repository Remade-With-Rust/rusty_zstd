//! `Decompressor::decompress_into` keeps its tables' allocations from one
//! frame to the next. It must decode exactly what the one-shot functions
//! decode, and an earlier frame's tables must never serve a later frame:
//! `Repeat_Mode` and treeless literals in a frame's first block are corrupt
//! however many frames came before.
//!
//! The hostile frames here would decode, to the bytes of the frame before
//! them, if a kept table were read as a live one, so a leak cannot hide
//! behind some other error. They are built from RFC 8878 alone; when a C
//! oracle is on disk each one is also run through it.
#![cfg(feature = "std")]

use rusty_zstd::{
    compress, compress_using_dict, decompress, decompress_into_with_limit, decompress_using_dict,
    train, DecompressOptions, Decompressor, Dictionary, Error, TrainOptions,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn find_oracle() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("RUSTY_ZSTD_ORACLE") {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let extracted = root.parent()?.parent()?.join("third_party/zstd/extracted");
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
    let path = std::env::temp_dir().join(format!("rzstd-reuse-{tag}-{}.zst", std::process::id()));
    fs::write(&path, frame).unwrap();
    let out = Command::new(oracle)
        .args(["-d", "-q", "-c"])
        .arg(&path)
        .output()
        .expect("spawn zstd");
    let _ = fs::remove_file(&path);
    out.status.success().then_some(out.stdout)
}

/// A frame of one compressed, last block. No single segment and a 1 KiB
/// window, so the block may be any size up to 1 KiB.
fn frame(block: &[u8]) -> Vec<u8> {
    let bh = 1 | (2 << 1) | (block.len() << 3);
    let mut f = vec![0x28, 0xB5, 0x2F, 0xFD, 0x00, 0x00];
    f.extend_from_slice(&bh.to_le_bytes()[..3]);
    f.extend_from_slice(block);
    f
}

/// Raw literals "abcd" and one sequence: literal length 4 (code 4), offset
/// repeat 1 (code 0, so 1 at the start of a frame), match length 3 (code 0):
/// "abcdddd". Every code takes 0 extra bits and every table is RLE, so the
/// bitstream is its end mark alone, whatever the modes. `modes` is the
/// Symbol_Compression_Modes byte; `tables` holds an RLE byte for each code
/// in RLE mode.
fn sequence_block(modes: u8, tables: &[u8]) -> Vec<u8> {
    let mut b = vec![4 << 3];
    b.extend_from_slice(b"abcd");
    b.push(1); // Number_of_Sequences
    b.push(modes);
    b.extend_from_slice(tables);
    b.push(1); // the bitstream: its end mark
    b
}

/// '@' and 'A' both at one bit ('@' = 0): a direct-representation tree of
/// 65 weights, '@' (64) at 1 and the implied last one, 'A' (65), at 1 too.
fn tree() -> Vec<u8> {
    let mut w = [0u8; 66];
    w[64] = 1;
    let mut t = vec![127 + 65];
    t.extend(w.chunks(2).map(|p| (p[0] << 4) | p[1]));
    t
}

/// Literals "@A@@A" in one Huffman stream and no sequences. Treeless, the
/// block has no tree description and must use the previous block's tree.
fn huffman_block(treeless: bool) -> Vec<u8> {
    let text = b"@A@@A";
    // Read backwards from the end mark: the first symbol just below it.
    let mut v = 0u32;
    for (i, &c) in text.iter().rev().enumerate() {
        v |= u32::from(c == b'A') << i;
    }
    v |= 1 << text.len();
    let stream = [v as u8];
    let mut body = if treeless { Vec::new() } else { tree() };
    body.extend_from_slice(&stream);
    // Size_Format 00: one stream, 10-bit Regenerated_Size and Compressed_Size.
    let kind = if treeless { 3 } else { 2 };
    let lit = kind | (text.len() << 4) | (body.len() << 14);
    let mut b = lit.to_le_bytes()[..3].to_vec();
    b.extend_from_slice(&body);
    b.push(0); // Number_of_Sequences
    b
}

/// A frame that leaves tables behind, and frames whose first block uses
/// those tables without a previous block: each would decode to the first
/// frame's bytes if the tables were still live.
fn leaky_cases() -> Vec<(&'static str, Vec<u8>, Vec<u8>, &'static [u8])> {
    let rle = frame(&sequence_block(0b01_01_01_00, &[4, 0, 0]));
    let huf = frame(&huffman_block(false));
    vec![
        (
            "all three codes in Repeat_Mode",
            rle.clone(),
            frame(&sequence_block(0b11_11_11_00, &[])),
            b"abcdddd",
        ),
        (
            "literal lengths in Repeat_Mode",
            rle.clone(),
            frame(&sequence_block(0b11_01_01_00, &[0, 0])),
            b"abcdddd",
        ),
        (
            "offsets in Repeat_Mode",
            rle.clone(),
            frame(&sequence_block(0b01_11_01_00, &[4, 0])),
            b"abcdddd",
        ),
        (
            "match lengths in Repeat_Mode",
            rle,
            frame(&sequence_block(0b01_01_11_00, &[4, 0])),
            b"abcdddd",
        ),
        (
            "treeless literals",
            huf,
            frame(&huffman_block(true)),
            b"@A@@A",
        ),
    ]
}

#[test]
fn an_earlier_frames_tables_never_serve_a_later_frame() {
    let oracle = find_oracle();
    for (i, (name, good, bad, text)) in leaky_cases().into_iter().enumerate() {
        assert_eq!(
            decompress(&good).as_deref(),
            Ok(text),
            "{name}: valid frame"
        );
        let fresh = decompress(&bad);
        assert!(fresh.is_err(), "{name}: a fresh decoder accepts it");
        if let Some(o) = &oracle {
            assert_eq!(c_decode(o, &good, &format!("g{i}")).as_deref(), Some(text));
            assert_eq!(
                c_decode(o, &bad, &format!("b{i}")),
                None,
                "{name}: C accepts it"
            );
        }

        // One call per frame, on one decompressor: the bad frame fails as it
        // does fresh, and the decompressor is still good afterwards.
        let mut d = Decompressor::new();
        let mut out = Vec::new();
        for _ in 0..3 {
            out.clear();
            assert_eq!(d.decompress_into(&mut out, &good), Ok(text.len()), "{name}");
            assert_eq!(out, text, "{name}");
            out.clear();
            assert_eq!(
                d.decompress_into(&mut out, &bad).map(|_| ()),
                fresh.as_ref().map(|_| ()).map_err(|e| *e),
                "{name}: after a frame that left tables"
            );
        }

        // Both frames in one input, in one call and through `stream`.
        let both = [good.as_slice(), bad.as_slice()].concat();
        assert!(decompress(&both).is_err(), "{name}");
        out.clear();
        assert!(
            d.decompress_into(&mut out, &both).is_err(),
            "{name}: one call"
        );
        let mut s = Decompressor::new();
        let mut buf = vec![0u8; 64];
        let mut rest = both.as_slice();
        let streamed: Result<(), Error> = loop {
            match s.stream(rest, &mut buf, true) {
                Err(e) => break Err(e),
                Ok(st) => {
                    rest = &rest[st.input_consumed..];
                    if st.input_consumed == 0 && st.output_produced == 0 {
                        break Ok(());
                    }
                }
            }
        };
        assert!(streamed.is_err(), "{name}: stream");
    }
}

fn xorshift(seed: u64, n: usize) -> Vec<u8> {
    let mut x = seed;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 32) as u8
        })
        .collect()
}

fn text(seed: u64, n: usize) -> Vec<u8> {
    let words = [
        "alpha ", "beta ", "gamma ", "delta ", "{\"id\":", "},", "row ", "\n",
    ];
    xorshift(seed, n)
        .chunks(1)
        .flat_map(|b| words[usize::from(b[0] & 7)].bytes())
        .take(n)
        .collect()
}

/// Frames that between them use predefined, RLE, compressed and repeated
/// sequence tables, Huffman and treeless literals, raw and RLE blocks, and
/// several blocks in one frame.
fn frames() -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut inputs = vec![
        b"hello".to_vec(),
        text(1, 100),
        text(2, 1024),
        text(3, 4096),
        xorshift(4, 1024),
        vec![0u8; 5000],
        [text(5, 3000), vec![7u8; 2000], xorshift(6, 500)].concat(),
        text(7, 150_000),
    ];
    inputs.push(inputs.concat());
    let mut out = Vec::new();
    for src in inputs {
        for level in [-5, 1, 3, 19] {
            out.push((compress(&src, level).unwrap(), src.clone()));
        }
    }
    out
}

#[test]
fn decodes_what_the_one_shot_functions_decode() {
    let frames = frames();
    let mut d = Decompressor::new();
    let mut out = Vec::new();
    // Forwards, backwards and forwards again: every frame follows frames of
    // other shapes.
    let order = (0..frames.len())
        .chain((0..frames.len()).rev())
        .chain(0..frames.len());
    for i in order {
        let (f, src) = &frames[i];
        out.clear();
        assert_eq!(d.decompress_into(&mut out, f), Ok(src.len()));
        assert!(out == *src, "frame {i}");
    }
    // Appends, as `decompress_into` does.
    out.clear();
    out.extend_from_slice(b"kept");
    let n = d.decompress_into(&mut out, &frames[1].0).unwrap();
    assert_eq!(n, frames[1].1.len());
    assert_eq!(&out[..4], b"kept");
    assert_eq!(&out[4..], frames[1].1);
    // All of them as one input.
    let all: Vec<u8> = frames.iter().flat_map(|(f, _)| f.clone()).collect();
    let want: Vec<u8> = frames.iter().flat_map(|(_, s)| s.clone()).collect();
    out.clear();
    assert_eq!(d.decompress_into(&mut out, &all), Ok(want.len()));
    assert!(out == want);
}

#[test]
fn the_output_cap_is_the_one_shot_cap() {
    let mut d = Decompressor::new();
    let opts = DecompressOptions::default();
    let mut out = Vec::new();
    for (f, src) in frames() {
        for cap in [src.len(), src.len().saturating_sub(1), 0] {
            let mut want = Vec::new();
            let w = decompress_into_with_limit(&mut want, &f, opts, cap);
            out.clear();
            let got = d.decompress_into_with_limit(&mut out, &f, cap);
            assert_eq!(got, w, "cap {cap} of {}", src.len());
            if got.is_ok() {
                assert!(out == src);
            } else {
                assert_eq!(got, Err(Error::ContentSizeTooLarge));
            }
        }
    }
}

#[test]
fn dictionary_frames() {
    let samples: Vec<Vec<u8>> = (0..40)
        .map(|i| format!("{{\"id\":{i},\"kind\":\"row\",\"name\":\"s-{}\"}}", i * 7).into_bytes())
        .collect();
    let refs: Vec<&[u8]> = samples.iter().map(Vec::as_slice).collect();
    let dict = Dictionary::from_bytes(&train(&refs, TrainOptions::default()).unwrap()).unwrap();
    let msgs: Vec<Vec<u8>> = (100..140)
        .map(|i| format!("{{\"id\":{i},\"kind\":\"row\",\"name\":\"s-{}\"}}", i * 3).into_bytes())
        .collect();
    let mut d = Decompressor::new();
    d.set_dictionary(dict.clone());
    let mut out = Vec::new();
    for level in [1, 3, 19] {
        for m in &msgs {
            let f = compress_using_dict(m, &dict, level).unwrap();
            assert_eq!(decompress_using_dict(&f, &dict).as_ref(), Ok(m));
            out.clear();
            assert_eq!(d.decompress_into(&mut out, &f), Ok(m.len()));
            assert!(out == *m);
        }
    }
}

/// A frame's own Huffman table can carry decoding state built for its
/// sections (the wide table of `hufasm.rs`, for large ones). A dictionary's
/// table starts each frame without any, also when it is copied over that
/// earlier table's memory: frames that use the dictionary's tree after a frame
/// with a large literal section must decode as they do fresh.
#[test]
fn dictionary_tables_after_a_large_section() {
    let row = |i: u64| {
        let tag: String = xorshift(i, 24)
            .iter()
            .map(|b| char::from(b'a' + b % 26))
            .collect();
        format!("{{\"id\":{i},\"kind\":\"row\",\"tag\":\"{tag}\"}}\n")
    };
    let samples: Vec<Vec<u8>> = (0..400)
        .map(|i| {
            (0..8)
                .map(|j| row(i * 8 + j))
                .collect::<String>()
                .into_bytes()
        })
        .collect();
    let refs: Vec<&[u8]> = samples.iter().map(Vec::as_slice).collect();
    let dict = Dictionary::from_bytes(&train(&refs, TrainOptions::default()).unwrap()).unwrap();
    // Literal-heavy: letters at random, a section of thousands of literals.
    let large: Vec<u8> = xorshift(0xB16, 24_000)
        .iter()
        .map(|b| b'a' + b % 26)
        .collect();
    let msgs: Vec<Vec<u8>> = (0..12u64)
        .map(|k| {
            (0..(4 + 6 * k))
                .map(|j| row(10_000 + k * 100 + j))
                .collect::<String>()
                .into_bytes()
        })
        .collect();
    let mut d = Decompressor::new();
    d.set_dictionary(dict.clone());
    let mut out = Vec::new();
    for level in [1, 3, 19] {
        let big = compress_using_dict(&large, &dict, level).unwrap();
        for m in &msgs {
            let f = compress_using_dict(m, &dict, level).unwrap();
            assert_eq!(decompress_using_dict(&f, &dict).as_ref(), Ok(m));
            for frame in [&big, &f] {
                out.clear();
                let got = d.decompress_into(&mut out, frame);
                let want = decompress_using_dict(frame, &dict).unwrap();
                assert_eq!(got, Ok(want.len()), "level {level}, {} bytes", m.len());
                assert!(out == want, "level {level}, {} bytes", m.len());
            }
        }
    }
}
