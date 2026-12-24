//! Hand-made frames at the corners of the format: valid ones that encoders do
//! not write, and hostile ones whose sizes only wrap with 32-bit addresses. Run
//! the second kind on a 32-bit target too (`--target i686-pc-windows-msvc`).
#![cfg(feature = "std")]

use rusty_zstd::{
    decompress, decompress_using_dict, decompress_with, DecompressOptions, Decompressor,
    Dictionary, Error,
};

const MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];

/// A frame of one compressed block; 1 KiB window unless `window` says more.
fn frame(window: u8, block: &[u8]) -> Vec<u8> {
    let head = (block.len() as u32) << 3 | 2 << 1 | 1;
    let mut z = MAGIC.to_vec();
    z.extend_from_slice(&[0, window]);
    z.extend_from_slice(&head.to_le_bytes()[..3]);
    z.extend_from_slice(block);
    z
}

/// The streaming decoder's result; a stream that never gets done is cut short.
fn stream(mut d: Decompressor, z: &[u8]) -> Result<Vec<u8>, Error> {
    let (mut out, mut buf) = (Vec::new(), [0u8; 64]);
    let mut input = z;
    loop {
        let s = d.stream(input, &mut buf, true)?;
        input = &[];
        out.extend_from_slice(&buf[..s.output_produced]);
        if s.done {
            return Ok(out);
        }
        if s.output_produced == 0 {
            return Err(Error::UnexpectedEof);
        }
    }
}

fn any_window() -> DecompressOptions {
    DecompressOptions {
        window_max: u64::MAX,
        ..DecompressOptions::default()
    }
}

/// Every symbol of the offset table "less than one": 32 of them fill its 32
/// states and nothing is left to spread.
#[test]
fn a_table_of_only_rare_symbols_is_valid() {
    let mut block = vec![0x20, b'a', b'b', b'c', b'd', 1, 0x64, 4];
    block.extend_from_slice(&[0; 15]);
    block.extend_from_slice(&[0, 0xF5]);
    let z = frame(0, &block);
    assert_eq!(decompress(&z).as_deref(), Ok(&b"abcdcdc"[..]));
    assert_eq!(
        stream(Decompressor::new(), &z).as_deref(),
        Ok(&b"abcdcdc"[..])
    );
}

/// "No sequences" is one byte 0 or, as libzstd reads it, the two-byte form of
/// the same number; and it ends the block.
#[test]
fn no_sequences_in_either_form() {
    for (tail, want) in [
        (&[0u8][..], Ok(b"xxx".to_vec())),
        (&[0x80, 0], Ok(b"xxx".to_vec())),
        (&[0, 0xAA], Err(Error::Corruption)),
        (&[0x80, 0, 0], Err(Error::Corruption)),
    ] {
        let mut block = vec![0x19, b'x'];
        block.extend_from_slice(tail);
        let z = frame(0x38, &block);
        assert_eq!(decompress(&z), want, "{tail:x?}");
    }
}

/// Offsets around 2^31, where 32-bit differences change sign. Beyond the
/// window and before the output: refused, wherever the frame stands.
#[test]
fn offsets_around_two_gib_are_refused() {
    let tiny = [&MAGIC[..], &[0, 0, 0x09, 0, 0, b'a']].concat();
    let dict = Dictionary::from_bytes(b"a raw dictionary, not very long").unwrap();
    for extra in (0..40u32).chain([1 << 30, (1 << 31) - 1]) {
        for window in [0, 0xA9] {
            // 20 literals from one byte; one sequence, each table one symbol:
            // literal length 1, offset code 31, match length 3.
            let mut block = vec![0xA1, b'x', 1, 0x54, 1, 31, 0];
            block.extend_from_slice(&(1u32 << 31 | extra).to_le_bytes());
            let z = frame(window, &block);
            let second = [&tiny[..], &z].concat();
            for z in [&z, &second] {
                assert!(decompress(z).is_err());
                assert_eq!(decompress_with(z, any_window()), Err(Error::Corruption));
                assert!(decompress_using_dict(z, &dict).is_err());
                assert!(stream(Decompressor::new(), z).is_err());
                let d = Decompressor::with_options(any_window());
                assert_eq!(stream(d, z), Err(Error::Corruption));
            }
        }
    }
}

/// A skippable frame's size plus its header must not wrap to nothing.
#[test]
fn the_largest_skippable_frames_are_not_skipped_in_place() {
    for size in 0xFFFF_FFF0..=0xFFFF_FFFFu32 {
        let mut z = 0x184D_2A50u32.to_le_bytes().to_vec();
        z.extend_from_slice(&size.to_le_bytes());
        assert!(decompress(&z).is_err());
        assert!(stream(Decompressor::new(), &z).is_err(), "{size:#x}");
    }
}

/// A declared size of 2^64 - 1, for a caller who accepts any window.
#[test]
fn the_largest_window_does_not_overflow() {
    let z = [&MAGIC[..], &[0xE0], &[0xFF; 8]].concat();
    let d = Decompressor::with_options(any_window());
    assert!(stream(d, &z).is_err());
    assert!(decompress_with(&z, any_window()).is_err());
}
