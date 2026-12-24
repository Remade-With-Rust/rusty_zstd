//! Issue #43 (reported by rickeyski): decoding on a small heap must return
//! an `Error`, never panic, and must not ask for memory the frame cannot use.
//!
//! An infallible allocation that fails aborts the process, so a leftover one
//! fails this file loudly. The API used here is `alloc`-only: CI also runs it
//! with `--no-default-features --features alloc`, the reporter's build.

use rusty_zstd::{
    compress, compress_using_dict, decompress, decompress_using_dict, decompress_with_limit,
    Compressor, DecompressOptions, Decompressor, Dictionary, Error, Flush,
};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    static ARMED: Cell<bool> = const { Cell::new(false) };
    /// Allocations still granted before one is refused.
    static GRANT: Cell<usize> = const { Cell::new(usize::MAX) };
    /// How many requests have been refused.
    static REFUSED: Cell<usize> = const { Cell::new(0) };
    /// Bytes that may be live at once, and that are.
    static HEAP: Cell<usize> = const { Cell::new(usize::MAX) };
    static LIVE: Cell<usize> = const { Cell::new(0) };
    /// Refuse what only the wide Huffman table asks for: more than 8 KiB of
    /// four-byte entries.
    static NO_WIDE: Cell<bool> = const { Cell::new(false) };
}

struct Stingy;

// SAFETY: every granted request is forwarded to `System` unchanged; a refused
// one returns null, which `GlobalAlloc` allows. The thread-locals are
// const-initialised `Cell`s without destructors, so they never allocate.
unsafe impl GlobalAlloc for Stingy {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        if ARMED.get() {
            let live = LIVE.get() + l.size();
            // Once the grant runs out, everything is refused: a decoder that
            // retries at the exact size must not slip through either.
            let wide = NO_WIDE.get() && l.align() == 4 && l.size() > 8192;
            if GRANT.get() == 0 || live > HEAP.get() || wide {
                REFUSED.set(REFUSED.get() + 1);
                return std::ptr::null_mut();
            }
            GRANT.set(GRANT.get() - 1);
            LIVE.set(live);
        }
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        if ARMED.get() {
            LIVE.set(LIVE.get().saturating_sub(l.size()));
        }
        unsafe { System.dealloc(p, l) }
    }
}

#[global_allocator]
static A: Stingy = Stingy;

/// Run `f` with `grant` allocations and `heap` live bytes allowed; returns its
/// result and how many requests were refused.
fn stingy<T>(grant: usize, heap: usize, f: impl FnOnce() -> T) -> (T, usize) {
    GRANT.set(grant);
    HEAP.set(heap);
    LIVE.set(0);
    REFUSED.set(0);
    ARMED.set(true);
    let r = f();
    ARMED.set(false);
    (r, REFUSED.get())
}

fn json(n: usize) -> Vec<u8> {
    let mut x = 0x2545_F491_4F6C_DD1Du64;
    let mut v = Vec::new();
    while v.len() < n {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let s = ["temp", "humidity", "pressure", "lux"][(x % 4) as usize];
        let (id, val, ok) = (x >> 44, (x >> 20) % 12_500, x & 64 == 0);
        v.extend_from_slice(
            format!("{{\"id\":{id},\"sensor\":\"{s}\",\"value\":{val},\"ok\":{ok}}}\n").as_bytes(),
        );
    }
    v.truncate(n);
    v
}

/// A frame that does not declare its size, as `zstd < pipe` writes.
fn unsized_frame(src: &[u8], level: i32) -> Vec<u8> {
    let mut c = Compressor::new(level).unwrap();
    let mut out = vec![0u8; src.len() + 4096];
    let (mut i, mut o) = (0, 0);
    // `Continue` first: ending in the first call would let the encoder see the
    // whole input and declare its size.
    while i < src.len() {
        let e = (i + 10_000).min(src.len());
        let st = c
            .stream(&src[i..e], &mut out[o..], Flush::Continue)
            .unwrap();
        i += st.input_consumed;
        o += st.output_produced;
    }
    loop {
        let st = c.stream(&[], &mut out[o..], Flush::End).unwrap();
        o += st.output_produced;
        if st.done {
            break;
        }
    }
    out.truncate(o);
    assert_eq!(rusty_zstd::content_size(&out), Ok(None));
    out
}

/// Decode through the streaming API into `got`, which the caller sizes.
fn stream_decode(d: &mut Decompressor, z: &[u8], got: &mut Vec<u8>) -> Result<(), Error> {
    let mut buf = [0u8; 1024];
    let mut i = 0;
    loop {
        let e = (i + 700).min(z.len());
        let st = d.stream(&z[i..e], &mut buf, e == z.len())?;
        i += st.input_consumed;
        got.extend_from_slice(&buf[..st.output_produced]);
        if st.done {
            return Ok(());
        }
    }
}

/// Allow 0 allocations, then 1, ... until the decode needs no more. Returns
/// how many times a refusal came back as an error.
fn refuse_each(what: &str, want: &[u8], f: impl Fn(&mut Vec<u8>) -> Result<(), Error>) -> usize {
    let mut errors = 0;
    let mut got = Vec::with_capacity(want.len() + 1024);
    for grant in 0..10_000 {
        got.clear();
        let (r, refused) = stingy(grant, usize::MAX, || f(&mut got));
        match r {
            // A refused optimisation (an up-front reserve) may still succeed.
            Ok(()) => assert!(got == want, "{what}: wrong bytes at grant {grant}"),
            Err(e) => {
                assert!(refused > 0, "{what}: {e:?} with nothing refused");
                assert_eq!(e, Error::ContentSizeTooLarge, "{what}: grant {grant}");
                errors += 1;
            }
        }
        if refused == 0 {
            return errors;
        }
    }
    panic!("{what}: never ran to completion");
}

#[test]
fn every_refused_allocation_is_an_error() {
    let text = json(300_000);
    let noise: Vec<u8> = (0..60_000u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
        .collect();
    // Compressed, RLE and raw blocks in one frame.
    let mut mixed = text[..150_000].to_vec();
    mixed.resize(400_000, 7);
    mixed.extend_from_slice(&noise);

    let mut errors = 0;
    for (name, src) in [("text", &text), ("mixed", &mixed), ("noise", &noise)] {
        for level in [1, 3, 9] {
            for z in [compress(src, level).unwrap(), unsized_frame(src, level)] {
                errors += refuse_each(name, src, |got| {
                    *got = decompress(&z)?;
                    Ok(())
                });
                errors += refuse_each(name, src, |got| {
                    stream_decode(&mut Decompressor::new(), &z, got)
                });
            }
        }
    }
    let dict = Dictionary::from_bytes(&text[..8192]).unwrap();
    let z = compress_using_dict(&text[..50_000], &dict, 3).unwrap();
    errors += refuse_each("dictionary", &text[..50_000], |got| {
        *got = decompress_using_dict(&z, &dict)?;
        Ok(())
    });
    assert!(errors > 100, "only {errors} refusals reached the decoder");
}

/// A decoder asked to go on after an allocation error must stay in bounds.
#[test]
fn streaming_after_a_refusal_stays_safe() {
    let src = json(400_000);
    let z = compress(&src, 3).unwrap();
    let mut got = Vec::with_capacity(4 << 20);
    for grant in 0..40 {
        got.clear();
        let mut d = Decompressor::new();
        let (first, _) = stingy(grant, usize::MAX, || stream_decode(&mut d, &z, &mut got));
        if first.is_err() {
            let _ = stream_decode(&mut d, &z, &mut got);
        }
    }
}

/// The reporter's frame: 64 KiB of JSON, no declared size, 128 KiB blocks
/// allowed, a 128 KiB heap and a 64 KiB cap. It used to ask for 131,136 bytes.
#[test]
fn a_64_kib_output_fits_a_128_kib_heap() {
    let src = json(64 << 10);
    let opts = DecompressOptions::default();
    for z in [unsized_frame(&src, 3), compress(&src, 3).unwrap()] {
        let (got, _) = stingy(usize::MAX, 128 << 10, || {
            decompress_with_limit(&z, opts, 64 << 10)
        });
        assert!(got.expect("fits") == src);
    }
}

/// Bounding a block by the room left must not blur why it was refused.
#[test]
fn overruns_keep_their_own_errors() {
    let src = json(60_000);
    let opts = DecompressOptions::default();
    let z = unsized_frame(&src, 3);
    for cap in [0, 1, 100, 40_000, src.len() - 1] {
        let r = decompress_with_limit(&z, opts, cap);
        assert_eq!(r, Err(Error::ContentSizeTooLarge), "cap {cap}");
    }
    assert!(decompress_with_limit(&z, opts, src.len()).unwrap() == src);

    // Declare one byte less than the frame holds. Several blocks, so the
    // declared size (not the format's block maximum) is what the last one
    // overruns; sizes above 65,791 are stored as four plain bytes.
    let src = json(300_000);
    let mut lie = compress(&src, 3).unwrap();
    let at = (4..12)
        .find(|&i| lie[i..i + 4] == 300_000u32.to_le_bytes())
        .expect("four-byte content size");
    lie[at..at + 4].copy_from_slice(&299_999u32.to_le_bytes());
    assert_eq!(rusty_zstd::content_size(&lie), Ok(Some(299_999)));
    assert_eq!(decompress(&lie), Err(Error::ContentSizeMismatch));
    let mut got = Vec::new();
    let r = stream_decode(&mut Decompressor::new(), &lie, &mut got);
    assert_eq!(r, Err(Error::ContentSizeMismatch));
}

/// Reported by rickeyski: a frame that does not declare its size had its
/// output extrapolated from the first block's ratio, up to 64 MiB, whatever
/// the caller's cap. An 806-byte message with a 200 KB cap reserved 64 MiB.
#[test]
fn the_size_guess_respects_the_callers_cap() {
    let block = |last: u32, ty: u32, size: u32| (last | ty << 1 | size << 3).to_le_bytes();
    for (frame_len, cap) in [(806usize, 200_000usize), (8_006, 1_000_000)] {
        // Magic, no declared size, 128 KiB window; then RLE blocks of 128 KiB
        // (four bytes each) until the message has the reported length.
        let mut z = vec![0x28, 0xB5, 0x2F, 0xFD, 0x00, 0x38];
        while z.len() + 4 <= frame_len {
            let last = u32::from(z.len() + 8 > frame_len);
            z.extend_from_slice(&block(last, 1, 128 << 10)[..3]);
            z.push(b'x');
        }
        assert_eq!(rusty_zstd::content_size(&z), Ok(None));
        let opts = DecompressOptions::default();
        // Twice the cap covers buffer growth; 64 MiB would be refused, and the
        // decoder used to ignore that refusal, so count refusals too.
        let (r, refused) = stingy(usize::MAX, 2 * cap + 1024, || {
            decompress_with_limit(&z, opts, cap)
        });
        assert_eq!(r, Err(Error::ContentSizeTooLarge));
        assert_eq!(refused, 0, "{frame_len}-byte frame reserved past its cap");
    }
}

/// A section that reuses a dictionary's Huffman tree can be decoded with the
/// tables the dictionary brought. If there is no room for a quicker one, it is.
#[cfg(feature = "std")]
#[test]
fn a_dictionarys_tables_do_without_a_quicker_one() {
    let mut x = 0x2545_F491_4F6C_DD1Du64;
    // Letters with a skew and nothing to match: nearly all literals.
    let mut letters = |n: usize| -> Vec<u8> {
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        (0..n)
            .map(|_| b'a' + ((next() >> 40) % 26).min((next() >> 40) % 26) as u8)
            .collect()
    };
    let samples: Vec<Vec<u8>> = (0..200).map(|_| letters(1000)).collect();
    let refs: Vec<&[u8]> = samples.iter().map(|s| &s[..]).collect();
    let raw = rusty_zstd::train(&refs, Default::default()).unwrap();
    let dict = Dictionary::from_bytes(&raw).unwrap();
    let src = letters(7_000);
    let z = compress_using_dict(&src, &dict, 1).unwrap();
    // Block header, then the literals' type: 3 is "the tree from before".
    let flags = usize::from(z[4]);
    let single = flags >> 5 & 1;
    let content_size = [single, 2, 4, 8][flags >> 6];
    let header = 5 + (1 - single) + [0, 1, 2, 4][flags & 3] + content_size;
    assert_eq!(z[header] >> 1 & 3, 2, "a compressed block");
    assert_eq!(z[header + 3] & 3, 3, "treeless literals");

    NO_WIDE.set(true);
    let (got, refused) = stingy(usize::MAX, usize::MAX, || decompress_using_dict(&z, &dict));
    NO_WIDE.set(false);
    assert!(got.expect("decodes without it") == src);
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("avx2") && is_x86_feature_detected!("bmi2") {
        assert!(refused > 0, "the wide table was not asked for");
    }
    let _ = refused;
}
