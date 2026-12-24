//! `no_std + alloc` builds must write the same bytes as `std` builds.
//!
//! The encoder's campaign knobs (`RZSTD_*`) are read from the environment
//! only in `std` builds with `bench-arms`; everywhere else each one is
//! supposed to take its shipping default. A `no_std` build compiles a second
//! copy of each default, and four of those copies had drifted from the
//! shipping value, so the same input compressed to different bytes on an
//! embedded target than on a host:
//!
//! - `RZSTD_DFAST_STEP` (levels 3 and 4): a fixed search density instead of
//!   the dispatch;
//! - `RZSTD_PRIME_BT_TREE` (a prefix or dictionary at the binary-tree levels):
//!   a primed tree instead of heads only;
//! - `RZSTD_OPT_FILL` (the optimal parser): the jump back-fill off;
//! - `RZSTD_OPT_LIT` (the optimal parser): the literal price fixed at 6 bits
//!   instead of raised for costly literals.
//!
//! Each case below depends on one of them (each moves when its knob is set
//! to the old `no_std` value in a `bench-arms` build). The fingerprints were
//! taken from a `std` build. CI runs this file in both configurations, so a
//! `no_std` default that drifts again fails here, and a deliberate change to
//! the encoder's output updates these values in the same commit.

use rusty_zstd::{
    compress_using_prefix, compress_with, decompress, decompress_using_prefix, CompressOptions,
};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// Small text records from a small vocabulary, each led by `key` random
/// bytes (costly literals), with a run copied from earlier every
/// `copy_every` records on average (0: never).
fn records(seed: u64, n: usize, key: usize, copy_every: u64) -> Vec<u8> {
    let mut r = Rng(seed);
    let words = [
        "status=ok ",
        "status=retry ",
        "user=",
        "region=eu-west ",
        "region=us-east ",
        "bytes=",
        "\n",
    ];
    let mut v = Vec::with_capacity(n + 1024);
    while v.len() < n {
        for _ in 0..key {
            v.push(r.next() as u8);
        }
        for _ in 0..4 {
            v.extend_from_slice(words[(r.next() % words.len() as u64) as usize].as_bytes());
            v.extend_from_slice((r.next() % 1000).to_string().as_bytes());
        }
        if copy_every != 0 && r.next() % copy_every == 0 && v.len() > 4096 {
            let len = 64 + (r.next() % 512) as usize;
            let from = (r.next() as usize) % (v.len() - len);
            v.extend_from_within(from..from + len);
        }
    }
    v.truncate(n);
    v
}

/// Words from a synthetic vocabulary of `vocab` words, skewed toward the
/// first ones, with a long run (300 to 1,799 bytes) copied from far back
/// every `copy_every` words on average: long matches that are rarely at a
/// repeat offset.
fn prose(seed: u64, n: usize, vocab: usize, copy_every: u64) -> Vec<u8> {
    let mut r = Rng(seed);
    let syll = [
        "ka", "lo", "mi", "ten", "ar", "sho", "ve", "dra", "un", "pi", "or", "el",
    ];
    let words: Vec<String> = (0..vocab)
        .map(|_| {
            let k = 1 + (r.next() % 3) as usize;
            (0..k)
                .map(|_| syll[(r.next() % syll.len() as u64) as usize])
                .collect()
        })
        .collect();
    let mut v = Vec::with_capacity(n + 2048);
    while v.len() < n {
        let a = r.next() % vocab as u64;
        let b = r.next() % vocab as u64;
        v.extend_from_slice(words[(a * b / vocab as u64) as usize].as_bytes());
        v.push(if r.next() % 11 == 0 { b'.' } else { b' ' });
        if r.next() % copy_every == 0 && v.len() > 8192 {
            let len = 300 + (r.next() % 1500) as usize;
            let from = (r.next() as usize) % (v.len() - len);
            v.extend_from_within(from..from + len);
        }
    }
    v.truncate(n);
    v
}

fn fnv(h: &mut u64, b: &[u8]) {
    for &x in b {
        *h = (*h ^ u64::from(x)).wrapping_mul(0x100_0000_01b3);
    }
}

fn opts(level: i32) -> CompressOptions {
    CompressOptions {
        level,
        checksum: false,
    }
}

/// FNV-1a of the frames, and their total size.
fn fingerprint(frames: &[Vec<u8>]) -> (u64, usize) {
    let mut h = 0xcbf2_9ce4_8422_2325;
    for f in frames {
        fnv(&mut h, f);
    }
    (h, frames.iter().map(Vec::len).sum())
}

#[track_caller]
fn check(case: &str, got: (u64, usize), want: (u64, usize)) {
    assert_eq!(
        got, want,
        "{case}: fingerprint and size {got:x?}, expected {want:x?} as a std build writes"
    );
}

#[test]
fn level_3_rows_dfast_step() {
    let rows: Vec<Vec<u8>> = (0..8).map(|i| records(0x5EED + i, 1024, 0, 0)).collect();
    let frames: Vec<Vec<u8>> = rows
        .iter()
        .map(|r| compress_with(r, opts(3)).unwrap())
        .collect();
    for (f, r) in frames.iter().zip(&rows) {
        assert_eq!(decompress(f).unwrap(), *r);
    }
    check(
        "L3, eight 1 KiB rows",
        fingerprint(&frames),
        (0xa3c1_dcf9_d20d_40b6, 2985),
    );
}

#[test]
fn level_19_prefix_prime_bt_tree() {
    let prefix = prose(0xBEEF, 64 << 10, 5000, 60);
    let mut target = prefix[..48 << 10].to_vec();
    target.extend_from_slice(&prose(0xF00D, 32 << 10, 5000, 60));
    let frame = compress_using_prefix(&target, &prefix, 19).unwrap();
    assert_eq!(decompress_using_prefix(&frame, &prefix).unwrap(), target);
    check(
        "L19 against a prefix",
        fingerprint(&[frame]),
        (0x64ac_b0f7_9db1_0e80, 5074),
    );
}

#[test]
fn level_19_long_copies_opt_fill() {
    let src = prose(0x5EED, 384 << 10, 5000, 60);
    let frame = compress_with(&src, opts(19)).unwrap();
    assert_eq!(decompress(&frame).unwrap(), src);
    check(
        "L19 long copies",
        fingerprint(&[frame]),
        (0x818b_c5ec_b1b0_bb9b, 32199),
    );
}

#[test]
fn level_19_costly_literals_opt_lit() {
    let src = records(0x5EED, 256 << 10, 8, 4);
    let frame = compress_with(&src, opts(19)).unwrap();
    assert_eq!(decompress(&frame).unwrap(), src);
    check(
        "L19 costly literals",
        fingerprint(&[frame]),
        (0x8ccf_6af6_60c1_30dc, 41460),
    );
}
