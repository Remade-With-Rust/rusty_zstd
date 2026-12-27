//! A sequence's extra bits must decode at every bit alignment, even when one
//! sequence needs more of them than a 64-bit container holds after a refill.
//!
//! RFC 8878 reads a sequence's Offset, Match_Length and Literals_Length extra
//! bits back to back. With Offset_Code 27 (offsets of 2^27 and up, so a window
//! above 128 MiB), Match_Length_Code 52 (16 bits) and Literals_Length_Code 34
//! (15 bits) that is 58 bits in a row. A refilled 64-bit container can sit up
//! to 7 bits into its first byte, so those reads can need 65 bits: a decoder
//! has to refill again part-way through the sequence.
//!
//! Each frame here is built by hand from the RFC alone: a 256 MiB window,
//! about 128 MiB of history (one raw block of pseudo-random bytes, then RLE
//! blocks), and one compressed block of two sequences using the predefined
//! FSE tables, after 43 KB of Raw literals. The first sequence is the 58-bit one; the second is varied so
//! that the stream length, and with it the alignment the first sequence is
//! read at, takes all eight values. The expected output is computed by
//! executing the sequences byte by byte, independently of the decoder.
//!
//! When the pinned C oracle is on disk, each frame is also run through it to
//! prove the reference accepts it.
//!
//! 0.5.2 rejected one alignment in eight as corrupt. 0.5.3's reader handles
//! it, in both sequence loops; this pins that, end to end and with distinct
//! bits, so a bit read from the wrong refill shows up as a wrong byte. The
//! default run takes the assembly loop on x86-64 hosts with BMI2 and SSSE3
//! and on AArch64 hosts (Linux, macOS, Android), and the Rust loop everywhere
//! else; with `bench-arms`, `rust_loop_only` also runs the Rust loop on those
//! hosts.
//!
//! The literals are Raw because the assembly loop reads whole 8-byte words
//! and starts only where its first one lies `PASS_BYTES` (14) or more into
//! the block. Behind an RLE literals section the sequence stream begins 6
//! bytes in, a stream of two sequences is too short to make up the rest, and
//! the Rust loop decoded every one of these frames (0.5.5 and earlier). Each
//! literal is a different byte from its neighbours, so a literal copied from
//! the wrong place shows up too.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const BLOCK: usize = 128 * 1024;
const RLE_BLOCKS: usize = 1024;
const WINDOW_LOG: u32 = 28;

const LL_BASE: [u32; 36] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 18, 20, 22, 24, 28, 32, 40, 48, 64,
    128, 256, 512, 1024, 2048, 4096, 8192, 16384, 32768, 65536,
];
const LL_BITS: [u32; 36] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 3, 3, 4, 6, 7, 8, 9, 10, 11,
    12, 13, 14, 15, 16,
];
const ML_BASE: [u32; 53] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27,
    28, 29, 30, 31, 32, 33, 34, 35, 37, 39, 41, 43, 47, 51, 59, 67, 83, 99, 131, 259, 515, 1027,
    2051, 4099, 8195, 16387, 32771, 65539,
];
const ML_BITS: [u32; 53] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    1, 1, 1, 1, 2, 2, 3, 3, 4, 4, 5, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16,
];
// RFC 8878 3.1.1.3.2.2, default distributions.
const LL_DIST: [i32; 36] = [
    4, 3, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 1, 1, 1, 2, 2, 2, 2, 2, 2, 2, 2, 2, 3, 2, 1, 1, 1, 1, 1,
    -1, -1, -1, -1,
];
const ML_DIST: [i32; 53] = [
    1, 4, 3, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1, -1, -1,
];
const OF_DIST: [i32; 29] = [
    1, 1, 1, 1, 1, 1, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1,
];

/// One decoding-table cell: (symbol, Number_of_Bits, Baseline).
type Cell = (usize, u32, usize);

/// RFC 8878 4.1.1: build the decoding table for a normalized distribution.
fn fse_table(dist: &[i32], log: u32) -> Vec<Cell> {
    let size = 1usize << log;
    let mut sym = vec![usize::MAX; size];
    let mut next = vec![0u32; dist.len()];
    let mut high = size - 1;
    for (s, &p) in dist.iter().enumerate() {
        if p == -1 {
            sym[high] = s;
            high -= 1;
            next[s] = 1;
        }
    }
    let step = (size >> 1) + (size >> 3) + 3;
    let mut pos = 0usize;
    for (s, &p) in dist.iter().enumerate() {
        if p <= 0 {
            continue;
        }
        next[s] = p as u32;
        for _ in 0..p {
            sym[pos] = s;
            pos = (pos + step) & (size - 1);
            while pos > high {
                pos = (pos + step) & (size - 1);
            }
        }
    }
    assert_eq!(pos, 0, "spread must end where it started");
    (0..size)
        .map(|st| {
            let s = sym[st];
            let n = next[s];
            next[s] += 1;
            let nb = log - (31 - n.leading_zeros());
            (s, nb, ((n as usize) << nb) - size)
        })
        .collect()
}

/// The first state chain (depth-first) that decodes `syms`, skipping `skip` chains.
fn chain(t: &[Cell], syms: &[usize], skip: &mut usize) -> Option<Vec<usize>> {
    fn go(t: &[Cell], syms: &[usize], path: &mut Vec<usize>, skip: &mut usize) -> bool {
        if path.len() == syms.len() {
            if *skip == 0 {
                return true;
            }
            *skip -= 1;
            return false;
        }
        let candidates: Vec<usize> = match path.last() {
            None => (0..t.len()).collect(),
            Some(&st) => (t[st].2..t[st].2 + (1 << t[st].1)).collect(),
        };
        for c in candidates {
            if t[c].0 == syms[path.len()] {
                path.push(c);
                if go(t, syms, path, skip) {
                    return true;
                }
                path.pop();
            }
        }
        false
    }
    let mut path = Vec::new();
    go(t, syms, &mut path, skip).then_some(path)
}

fn code_of(base: &[u32], v: u32) -> usize {
    base.iter().rposition(|&b| b <= v).unwrap()
}

/// (Literals_Length, Match_Length, Offset_Value)
type Seq = (u32, u32, u32);

/// The sequence bitstream, reads packed so the first one sits under the end
/// mark. Returns the bytes and the number of payload bits.
fn bitstream(
    seqs: &[Seq],
    ll: &[usize],
    ml: &[usize],
    of: &[usize],
    t: [&[Cell]; 3],
) -> (Vec<u8>, u32) {
    let mut acc: u128 = 1;
    let mut nbits = 0u32;
    let mut put = |v: u64, n: u32| {
        assert!(n == 0 || v < (1u64 << n));
        acc = (acc << n) | u128::from(v);
        nbits += n;
    };
    put(ll[0] as u64, 6);
    put(of[0] as u64, 5);
    put(ml[0] as u64, 6);
    for (i, &(l, m, o)) in seqs.iter().enumerate() {
        let (lc, mc, oc) = (
            code_of(&LL_BASE, l),
            code_of(&ML_BASE, m),
            31 - o.leading_zeros(),
        );
        put(u64::from(o - (1 << oc)), oc);
        put(u64::from(m - ML_BASE[mc]), ML_BITS[mc]);
        put(u64::from(l - LL_BASE[lc]), LL_BITS[lc]);
        if i + 1 < seqs.len() {
            for (tab, sts) in [(t[0], ll), (t[1], ml), (t[2], of)] {
                let (_, nb, base) = tab[sts[i]];
                put((sts[i + 1] - base) as u64, nb);
            }
        }
    }
    let len = (nbits as usize + 1).div_ceil(8);
    (acc.to_le_bytes()[..len].to_vec(), nbits)
}

fn block_header(last: bool, kind: u32, size: usize) -> [u8; 3] {
    let h = ((size as u32) << 3) | (kind << 1) | u32::from(last);
    [h as u8, (h >> 8) as u8, (h >> 16) as u8]
}

fn pseudo_random(n: usize) -> Vec<u8> {
    let mut x: u64 = 0x2545_F491;
    (0..n)
        .map(|_| {
            x = x
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (x >> 56) as u8
        })
        .collect()
}

struct Case {
    frame: Vec<u8>,
    /// The output after the history: only the last block differs from the
    /// history's pattern, so only it is kept (the whole output is ~128 MiB).
    tail: Vec<u8>,
    payload_bits: u32,
}

/// The literal at `i`: consecutive literals differ.
fn lit_byte(i: usize) -> u8 {
    ((i as u32).wrapping_mul(0x9E37_79B1) >> 24) as u8
}

fn build(second: Seq, pick: usize, rand: &[u8]) -> Option<Case> {
    let hist = BLOCK * (1 + RLE_BLOCKS);
    let ll1 = 32768 + 0x2B5F; // code 34: 15 extra bits, lowest one set
    let ml1 = 65539 + 0x1A2B; // code 52: 16 extra bits
    let src1 = 5; // the match is copied from inside the random block
    let ov1 = (hist + ll1 as usize - src1 + 3) as u32;
    assert_eq!(31 - ov1.leading_zeros(), 27);
    assert!(((ov1 - 3) as usize) < (1 << WINDOW_LOG));
    let seqs = [(ll1, ml1, ov1), second];
    let lit_total = (ll1 + second.0) as usize;
    assert!(lit_total + (ml1 + second.1) as usize <= BLOCK);

    let (llt, mlt, oft) = (
        fse_table(&LL_DIST, 6),
        fse_table(&ML_DIST, 6),
        fse_table(&OF_DIST, 5),
    );
    let ll_syms: Vec<usize> = seqs.iter().map(|s| code_of(&LL_BASE, s.0)).collect();
    let ml_syms: Vec<usize> = seqs.iter().map(|s| code_of(&ML_BASE, s.1)).collect();
    let of_syms: Vec<usize> = seqs
        .iter()
        .map(|s| (31 - s.2.leading_zeros()) as usize)
        .collect();
    // `pick` walks the ML chains; the LL and OF chains stay at their first.
    let ll = chain(&llt, &ll_syms, &mut 0)?;
    let of = chain(&oft, &of_syms, &mut 0)?;
    let ml = chain(&mlt, &ml_syms, &mut { pick })?;
    let (stream, payload_bits) = bitstream(&seqs, &ll, &ml, &of, [&llt, &mlt, &oft]);

    let lits: Vec<u8> = (0..lit_total).map(lit_byte).collect();
    let mut body = vec![
        (3 << 2) | (((lit_total & 0xF) as u8) << 4), // Raw literals, 20-bit size
        (lit_total >> 4) as u8,
        (lit_total >> 12) as u8,
    ];
    body.extend_from_slice(&lits);
    body.extend_from_slice(&[
        2,    // Number_of_Sequences
        0x00, // all three tables Predefined_Mode
    ]);
    body.extend_from_slice(&stream);

    let mut frame = 0xFD2F_B528u32.to_le_bytes().to_vec();
    frame.extend_from_slice(&[0x00, ((WINDOW_LOG - 10) << 3) as u8]);
    frame.extend_from_slice(&block_header(false, 0, BLOCK));
    frame.extend_from_slice(rand);
    for _ in 0..RLE_BLOCKS {
        frame.extend_from_slice(&block_header(false, 1, BLOCK));
        frame.push(0x5A);
    }
    frame.extend_from_slice(&block_header(true, 2, body.len()));
    frame.extend_from_slice(&body);

    // RFC 8878 3.1.2, executed byte by byte over a virtual output: the random
    // block, then the RLE history, then the tail being built.
    let mut tail: Vec<u8> = Vec::new();
    let mut lit_at = 0;
    for &(l, m, o) in &seqs {
        tail.extend_from_slice(&lits[lit_at..lit_at + l as usize]);
        lit_at += l as usize;
        let off = (o - 3) as usize;
        for _ in 0..m {
            let at = hist + tail.len() - off;
            let b = if at < BLOCK {
                rand[at]
            } else if at < hist {
                0x5A
            } else {
                tail[at - hist]
            };
            tail.push(b);
        }
    }
    Some(Case {
        frame,
        tail,
        payload_bits,
    })
}

fn find_oracle() -> Option<PathBuf> {
    let p = PathBuf::from(std::env::var_os("RUSTY_ZSTD_ORACLE")?);
    p.is_file().then_some(p)
}

fn c_accepts(oracle: &Path, frame: &[u8], tag: &str) -> bool {
    let path = std::env::temp_dir().join(format!("rzstd-longoff-{tag}-{}.zst", std::process::id()));
    fs::write(&path, frame).unwrap();
    let ok = Command::new(oracle)
        .args(["-t", "-q", "--memory=256MB"])
        .arg(&path)
        .output()
        .expect("spawn zstd")
        .status
        .success();
    let _ = fs::remove_file(&path);
    ok
}

/// The eight cases, one per alignment of the payload length mod 8.
fn cases(rand: &[u8]) -> Vec<(usize, Seq, Case)> {
    // Second-sequence shapes: Match_Length_Codes with 0..=7 extra bits, and
    // Literals_Length 16 for the residue none of them reaches alone.
    let shapes: [Seq; 8] = [
        (5, 4, 100),
        (5, 35, 100),
        (5, 43, 100),
        (5, 51, 100),
        (5, 67, 100),
        (5, 99, 100),
        (5, 131, 100),
        (16, 99, 100),
    ];
    let mut out: Vec<(usize, Seq, Case)> = Vec::new();
    for &shape in &shapes {
        for pick in 0..4 {
            let Some(case) = build(shape, pick, rand) else {
                continue;
            };
            let r = (case.payload_bits % 8) as usize;
            if out.iter().all(|c| c.0 != r) {
                out.push((r, shape, case));
            }
        }
    }
    out.sort_by_key(|c| c.0);
    assert_eq!(
        out.iter().map(|c| c.0).collect::<Vec<_>>(),
        (0..8).collect::<Vec<_>>(),
        "every alignment mod 8 must be covered"
    );
    out
}

fn check_all(cases: &[(usize, Seq, Case)], rand: &[u8]) {
    let hist = BLOCK * (1 + RLE_BLOCKS);
    let opts = rusty_zstd::DecompressOptions {
        window_max: 1 << WINDOW_LOG,
        ..Default::default()
    };
    for (r, shape, case) in cases {
        let got = rusty_zstd::decompress_with(&case.frame, opts)
            .unwrap_or_else(|e| panic!("residue {r} (seq 2 {shape:?}): {e:?}"));
        assert_eq!(got.len(), hist + case.tail.len(), "residue {r}: length");
        assert!(got[..BLOCK] == *rand, "residue {r}: random block");
        assert!(
            got[BLOCK..hist].iter().all(|&b| b == 0x5A),
            "residue {r}: RLE history"
        );
        assert!(got[hist..] == case.tail[..], "residue {r}: last block");
    }
}

/// The sequence-loop arm is process-wide and cargo runs the tests of one
/// binary in parallel, so each test holds this while it decodes.
#[cfg(feature = "bench-arms")]
static ARM: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn fifty_eight_extra_bits_decode_at_every_alignment() {
    #[cfg(feature = "bench-arms")]
    let _arm = ARM
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let rand = pseudo_random(BLOCK);
    let cases = cases(&rand);
    if let Some(o) = find_oracle() {
        for (r, _, case) in &cases {
            assert!(
                c_accepts(&o, &case.frame, &format!("r{r}")),
                "C oracle rejects residue {r}"
            );
        }
    }
    check_all(&cases, &rand);
}

/// The same frames through the Rust sequence loop, on a host where the
/// default run takes the assembly one.
#[cfg(feature = "bench-arms")]
#[test]
fn rust_loop_only() {
    let _arm = ARM
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    rusty_zstd::set_seqasm_arm(false);
    let rand = pseudo_random(BLOCK);
    let cases = cases(&rand);
    check_all(&cases, &rand);
    rusty_zstd::set_seqasm_arm(true);
}
