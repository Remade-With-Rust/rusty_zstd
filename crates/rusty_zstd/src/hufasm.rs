//! Huffman literals, up to three symbols at a lookup (x86-64: BMI2, AVX2).
//!
//! WHAT LIMITS A HUFFMAN DECODER is the chain through one stream: the bits say
//! which slot, the slot says how many bits to drop, and only then are the next
//! bits known. That is a shift, a load and a shift, seven cycles, whatever else
//! the loop does. Four streams run side by side, so what is left to gain is
//! symbols per lookup and the wait for a refill.
//!
//! * THE TABLE has up to three symbols in a slot and 11 to 13 bits of index
//!   ([`width`]), where C and the Rust decoder have two and 11.
//! * THE REFILL is loaded before the bits it replaces are used up, from an
//!   address that was known a whole group earlier.
//! * THE BUILD stamps the table out of smaller ones ([`stamp`]) and never looks
//!   at a slot. Slot by slot, the table cost more than it saved: from level 3 up
//!   a section's table takes about as long as its streams.
//! * A STREAM THAT ENDS EARLY leaves its lane to one that has not
//!   ([`Wide::decode4`]).
//!
//! `huffman.rs` remains the whole decoder on every other target and for small
//! sections, and the oracle in the tests. The two accept the same streams: each
//! must give exactly its symbols from exactly its bits.

use crate::error::Error;
use alloc::vec::Vec;
use core::arch::x86_64::*;

/// Below this many literals a section is quicker with one symbol a lookup: the
/// two are level at about 1,100 for text, and at 1,900 for x-ray, whose trees
/// have all 256 symbols and take longer to build.
const MIN_DST: usize = 1536;

/// Is this many literals enough to be decoded here?
pub(crate) fn takes(dst_size: usize) -> bool {
    dst_size >= MIN_DST
}

/// How many bits of index a section's table should have; `None` for a section,
/// or a CPU, that is not for this module.
///
/// Measured on 24 Silesia frames, build and tails included; always within 4% of
/// the best width a file. More bits pay when there are many literals to a table
/// and three symbols do not fit 11 or 12 bits; at 7.75 bits a symbol a second
/// symbol hardly ever fits, whatever the width.
///
/// 13 bits are 32 KiB, all of many a first-level data cache. They still win
/// there: x-ray at level 1 took 1.86 cycles a byte against 2.13 with 12 bits, on
/// a core with 32 KiB.
#[inline]
pub(crate) fn width(dst_size: usize, src_size: usize) -> Option<u8> {
    if !takes(dst_size) || !supported() {
        return None;
    }
    #[cfg(any(test, feature = "bench-arms"))]
    match arm() {
        0 => {}
        w @ 11..=13 => return Some(w),
        _ => return None,
    }
    // At least so many quarter bits a symbol?
    let quarters = |q: usize| 32 * src_size >= q * dst_size;
    Some(if dst_size < 12_000 || quarters(31) {
        11
    } else if dst_size >= 20_000 && quarters(23) {
        13
    } else {
        12
    })
}

/// 0 = [`width`] decides (shipping), 11..=13 = that width, else the Rust decoder.
#[cfg(any(test, feature = "bench-arms"))]
pub fn set_hufasm_arm(to: u8) {
    #[cfg(test)]
    ARM.set(to);
    #[cfg(not(test))]
    ARM.store(to, core::sync::atomic::Ordering::Relaxed);
}
#[cfg(any(test, feature = "bench-arms"))]
fn arm() -> u8 {
    #[cfg(test)]
    return ARM.get();
    #[cfg(not(test))]
    ARM.load(core::sync::atomic::Ordering::Relaxed)
}
// A test's own, so that no other test running beside it can flip it.
#[cfg(test)]
std::thread_local! {
    static ARM: core::cell::Cell<u8> = const { core::cell::Cell::new(0) };
}
#[cfg(all(not(test), feature = "bench-arms"))]
static ARM: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);

#[inline(always)]
fn supported() -> bool {
    crate::simd::has_avx2() && crate::simd::has_bmi2()
}

/// A tree's codes in the order the table has them: longest first, then by symbol.
struct Codes {
    order: [u8; 256],
    /// Codes of each length.
    count: [u16; 16],
    /// Shortest and longest.
    min: usize,
    max: usize,
    /// By symbol. Of a symbol without a code: anything.
    len: [u8; 256],
}

impl Codes {
    /// From the weights of `n` symbols, zeros after them; `log` is the longest
    /// code's length, and a code of weight `w` has `log + 1 - w` bits.
    fn new(weights: &[u8; 256], n: usize, log: usize) -> Option<Self> {
        // A counting sort in four lanes, a quarter of the symbols to each:
        // neighbours often share a weight, and to count the same one twice
        // running is to wait for the store.
        let part = n.div_ceil(4).min(64);
        let mut at = [[0u16; 16]; 4];
        let (a, rest) = weights.split_at(part);
        let (b, rest) = rest.split_at(part);
        let (c, rest) = rest.split_at(part);
        for (((a, b), c), d) in a.iter().zip(b).zip(c).zip(rest) {
            at[0][usize::from(a & 15)] += 1;
            at[1][usize::from(b & 15)] += 1;
            at[2][usize::from(c & 15)] += 1;
            at[3][usize::from(d & 15)] += 1;
        }
        let mut codes = Self {
            order: [0; 256],
            count: [0; 16],
            min: 0,
            max: 0,
            len: [0; 256],
        };
        // Counts to places: the heaviest weight's codes are shortest, and last.
        // After them come the symbols without a code.
        let mut place = 0;
        for w in (1..16).chain([0]) {
            let before = place;
            for lane in &mut at {
                place += core::mem::replace(&mut lane[w], place);
            }
            if (1..=log).contains(&w) {
                codes.count[(log + 1 - w) & 15] = place - before;
            } else if w > log && place > before {
                return None;
            }
        }
        for i in 0..part {
            for (q, lane) in at.iter_mut().enumerate() {
                let symbol = (part * q + i) & 255;
                let place = &mut lane[usize::from(weights[symbol] & 15)];
                codes.order[usize::from(*place) & 255] = symbol as u8;
                *place += 1;
            }
        }
        for (len, &w) in codes.len.iter_mut().zip(weights) {
            *len = (log as u8 + 1).wrapping_sub(w);
        }
        codes.min = (1..=log).find(|&l| codes.count[l & 15] > 0)?;
        codes.max = (1..=log).rev().find(|&l| codes.count[l & 15] > 0)?;
        // FOR MEMORY SAFETY: `stamp` writes each code's `2^(r - length)` slots
        // without looking where the table ends. Codes that fill it exactly are
        // what it rests on.
        let filled: usize = (1..=log)
            .map(|l| usize::from(codes.count[l & 15]) << (log - l))
            .sum();
        (filled == 1 << log).then_some(codes)
    }
}

/// The decode table.
///
/// A slot's low three bytes are its symbols, first one lowest; the top byte is
/// `bits | symbols << 6`. A slot of the table has one symbol or more: no code is
/// longer than the index.
///
/// `buf` is the `1 << bits` slots, [`SPILL`], the 256 code lengths, and then the
/// smaller tables the build made it from.
#[derive(Clone, Debug)]
pub(crate) struct Wide {
    buf: Vec<u32>,
    /// Bits of index; 0 = no table.
    bits: u8,
}

/// Slots after a table that writing it may touch: [`stamp`] writes eight at once.
const SPILL: usize = 8;

impl Wide {
    pub(crate) const NONE: Self = Self {
        buf: Vec::new(),
        bits: 0,
    };

    #[inline(always)]
    pub(crate) fn ready(&self) -> bool {
        self.bits != 0
    }

    #[cfg(test)]
    pub(crate) fn slots(&self) -> &[u32] {
        &self.buf[..1 << self.bits]
    }

    pub(crate) fn heap_bytes(&self) -> usize {
        4 * self.buf.capacity()
    }

    /// Forget the table and keep its memory.
    pub(crate) fn clear(&mut self) {
        self.bits = 0;
    }

    /// The table of a tree: the weights of its `n` symbols, with zeros after
    /// them, the length of its longest code, and the bits of index (11 to 13).
    #[inline(never)]
    pub(crate) fn build(
        &mut self,
        weights: &[u8; 256],
        n: usize,
        log: u8,
        bits: u8,
    ) -> Result<(), Error> {
        self.bits = 0;
        if !supported() || !(1..=11).contains(&log) || !(11..=13).contains(&bits) {
            return Err(Error::Corruption);
        }
        let codes = Codes::new(weights, n, usize::from(log)).ok_or(Error::Corruption)?;
        // SAFETY: AVX2 was just checked.
        unsafe { self.stamp_all(&codes, usize::from(bits))? };
        self.bits = bits;
        Ok(())
    }

    /// # Safety
    /// The CPU has AVX2.
    #[target_feature(enable = "avx2")]
    unsafe fn stamp_all(&mut self, codes: &Codes, table: usize) -> Result<(), Error> {
        // The table of a first symbol's slots holds what follows it, in up to
        // `second` bits; the table of those, a third symbol in up to `third`.
        let second = table - codes.min;
        let third = second.saturating_sub(codes.min);
        let seconds = (1 << table) + SPILL + 256 / 4;
        let thirds = seconds + (2 << second) + SPILL;
        let need = thirds + (2 << third) + SPILL;
        if self.buf.len() < need {
            // The old one goes first, and no more is asked for than this table
            // needs: 80.4 KiB at most, never two at a time.
            self.buf = Vec::new();
            self.buf
                .try_reserve_exact(need)
                .map_err(|_| crate::grow::ALLOC_FAILED)?;
            self.buf.resize(need, 0);
        }
        // Which of the smaller tables are asked for: bit `q`, the one of `q` bits.
        let mut want_second = 0u32;
        let mut want_third = 0u32;
        for l in codes.min..=codes.max {
            want_second |= u32::from(codes.count[l & 15] > 0) << (table - l);
        }
        for r in (0..=second).filter(|r| want_second >> r & 1 == 1) {
            for l in codes.min..=codes.max.min(r) {
                want_third |= u32::from(codes.count[l & 15] > 0) << (r - l);
            }
        }
        // SAFETY: AVX2 by this function's contract. `buf` has `need` slots: the
        // table, its spill and the lengths; then the tables of `q <= second`
        // bits, each at `2^q`, so all below `2 << second`, and a spill; then
        // those of `q <= third` bits likewise. They are written in rising order,
        // so what one spills the next overwrites, and the lengths go in after
        // the table. `Codes::new` checked that the codes fill a table exactly.
        unsafe {
            let slots = self.buf.as_mut_ptr();
            let seconds = slots.add(seconds);
            let thirds = slots.add(thirds);
            for q in (0..=third).filter(|q| want_third >> q & 1 == 1) {
                stamp::<false>(codes, q, thirds, thirds.add(1 << q));
            }
            for r in (0..=second).filter(|r| want_second >> r & 1 == 1) {
                stamp::<true>(codes, r, thirds, seconds.add(1 << r));
            }
            stamp::<true>(codes, table, seconds, slots);
            slots
                .add((1 << table) + SPILL)
                .cast::<[u8; 256]>()
                .write(codes.len);
        }
        Ok(())
    }

    /// Decode a section's four streams, each into its own output.
    #[inline]
    pub(crate) fn decode4(&self, src: [&[u8]; 4], dst: [&mut [u8]; 4]) -> Result<(), Error> {
        if !self.ready() {
            return Err(Error::Corruption);
        }
        // SAFETY: only `build` makes a table ready, and only after `supported`.
        unsafe { self.streams(src, dst) }
    }

    /// Decode one stream.
    #[inline]
    pub(crate) fn decode1(&self, src: &[u8], dst: &mut [u8]) -> Result<(), Error> {
        if !self.ready() {
            return Err(Error::Corruption);
        }
        let mut short = [0; 8];
        let s = Stream::new(src, dst, &mut short).ok_or(Error::Corruption)?;
        // SAFETY: as in `decode4`; `s` is a stream at its beginning.
        unsafe { self.finish(&s) }
    }

    /// # Safety
    /// The table is ready, so the CPU has BMI2 and LZCNT.
    #[target_feature(enable = "bmi2,lzcnt")]
    unsafe fn streams(&self, src: [&[u8]; 4], dst: [&mut [u8]; 4]) -> Result<(), Error> {
        let mut short = [[0u8; 8]; 4];
        let [d0, d1, d2, d3] = dst;
        let [b0, b1, b2, b3] = &mut short;
        let (Some(s0), Some(s1), Some(s2), Some(s3)) = (
            Stream::new(src[0], d0, b0),
            Stream::new(src[1], d1, b1),
            Stream::new(src[2], d2, b2),
            Stream::new(src[3], d3, b3),
        ) else {
            return Err(Error::Corruption);
        };
        let mut s = [s0, s1, s2, s3];
        // Lookups a refill allows: 5 of 11 bits, or 4 of 13, and the 7 bits a
        // window can start with, are 63 at most.
        let lookups = if self.bits <= 11 { 5 } else { 4 };
        let mut lanes = Lanes {
            at: [s[0].at, s[1].at, s[2].at, s[3].at],
            shift: 64 - u64::from(self.bits),
        };
        loop {
            // A stream runs while it is sure of `LIVE` groups or more. The
            // streams have equal numbers of symbols but not of bits a symbol, so
            // they end at different times, and the last ones used to finish one
            // by one: a fifth of the time on mozilla at level 1. Now the lane of
            // one that has ended doubles one that has not. It does the same work
            // and puts the same bytes in the same place, for nothing.
            let groups = [0, 1, 2, 3].map(|i| s[i].groups(lookups));
            let live = groups.map(|g| g >= LIVE);
            let Some(any) = live.iter().position(|&l| l) else {
                break;
            };
            if live.iter().filter(|&&l| l).count() < 2 {
                break;
            }
            let mut n = usize::MAX;
            for i in 0..4 {
                lanes.at[i] = s[if live[i] { i } else { any }].at;
                if live[i] {
                    n = n.min(groups[i]);
                }
            }
            // SAFETY: BMI2 by this function's contract. Every lane is a stream
            // with `n` groups or more to go.
            unsafe { run(self.buf.as_ptr(), &mut lanes, n) };
            for i in 0..4 {
                if live[i] {
                    s[i].at = lanes.at[i];
                }
            }
        }
        for s in &s {
            // SAFETY: the table is ready, and `s` is where the loop left it.
            unsafe { self.finish(s)? };
        }
        Ok(())
    }

    /// The rest of a stream, which must be exactly the rest of its symbols.
    ///
    /// # Safety
    /// The table is ready. `s` comes from [`Stream::new`], or from there through
    /// [`run`].
    #[target_feature(enable = "bmi2,lzcnt")]
    unsafe fn finish(&self, s: &Stream<'_>) -> Result<(), Error> {
        let bits = u32::from(self.bits);
        let slots = self.buf.as_ptr();
        // SAFETY: `build` put the lengths there.
        let len = unsafe { &*slots.add((1 << bits) + SPILL).cast::<[u8; 256]>() };
        let At {
            mut ip,
            mut op,
            mut used,
            ..
        } = s.at;
        loop {
            // Drop the bytes used, as long as there are bytes to take their
            // place; from there on the word fills with zeros.
            let spare = ip as usize - s.start as usize;
            let bytes = ((used / 8) as usize).min(spare);
            used -= 8 * bytes as u64;
            // SAFETY: `bytes <= spare`: `ip` stays in the stream, 8 bytes or
            // more before its end.
            let mut word = unsafe {
                ip = ip.sub(bytes);
                ip.cast::<u64>().read_unaligned()
            };
            if used >= 64 {
                // Nothing left. Right, if nothing is wanted.
                return s.verdict(ip, op, used);
            }
            word <<= used;
            let room = s.end as usize - op as usize;
            if room > 12 {
                for _ in 0..4 {
                    // SAFETY: an index of `bits` bits. Four lookups give 12
                    // symbols at most, so the last one's four bytes start 9 or
                    // less from here, and 13 are free.
                    unsafe {
                        let slot = *slots.add((word >> (64 - bits)) as usize);
                        op.cast::<u32>().write_unaligned(slot);
                        op = op.add((slot >> 30) as usize);
                        word <<= slot >> 24 & 63;
                        used += u64::from(slot >> 24 & 63);
                    }
                }
                continue;
            }
            for _ in 0..4 {
                let room = s.end as usize - op as usize;
                if room == 0 {
                    return s.verdict(ip, op, used);
                }
                // SAFETY: an index of `bits` bits.
                let slot = unsafe { *slots.add((word >> (64 - bits)) as usize) };
                // Near the end a slot may have more symbols than are wanted.
                // Then only its first one counts.
                let (n, took) = if (slot >> 30) as usize <= room {
                    ((slot >> 30) as usize, slot >> 24 & 63)
                } else {
                    (1, u32::from(len[usize::from(slot as u8)]))
                };
                // SAFETY: `n <= room` bytes are free, or four are.
                unsafe {
                    if room >= 4 {
                        op.cast::<u32>().write_unaligned(slot);
                    } else {
                        for i in 0..n {
                            *op.add(i) = (slot >> (8 * i)) as u8;
                        }
                    }
                    op = op.add(n);
                }
                word <<= took;
                used += u64::from(took);
            }
        }
    }
}

/// Every table of `r` bits, `2^r` slots at `to`: for each code of at most `r`
/// bits its symbol, and after it what a table of the bits left would give. Those
/// smaller tables are at `below`, the one of `q` bits at `2^q`. Without `MORE`,
/// the symbol alone.
///
/// A code of length `l` starts `2^(r - l)` slots, and in them the bits after it
/// count up from zero: they ARE the smaller table, each slot with one symbol put
/// in front. So nothing is looked up. The slots of longer codes come first and
/// stay empty: no symbol, no bits.
///
/// # Safety
/// The CPU has AVX2. `codes` fill their table exactly. `to` has room for `2^r`
/// slots and [`SPILL`]; `below` has, initialised, every table asked for and
/// eight slots from the start of each.
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn stamp<const MORE: bool>(codes: &Codes, r: usize, below: *const u32, mut to: *mut u32) {
    let top = r.min(codes.max);
    let mut order = &codes.order[..];
    for l in top + 1..=codes.max {
        order = &order[usize::from(codes.count[l & 15])..];
    }
    let mut empty = 1usize << r;
    for l in codes.min..=top {
        empty -= usize::from(codes.count[l & 15]) << (r - l);
    }
    // SAFETY: all writes are of eight slots from a multiple of eight inside a
    // run, and the runs add up to `2^r`; reads likewise, inside `2^(r - l)`
    // slots or the eight at their start.
    unsafe {
        // Symbols one byte up, the fourth byte (bits, count) where it is.
        let up = _mm256_broadcastsi128_si256(_mm_setr_epi8(
            -1, 0, 1, 3, -1, 4, 5, 7, -1, 8, 9, 11, -1, 12, 13, 15,
        ));
        let mut i = 0;
        while i < empty {
            _mm256_storeu_si256(to.add(i).cast(), _mm256_setzero_si256());
            i += 8;
        }
        to = to.add(empty);
        for l in (codes.min..=top).rev() {
            let run = 1usize << (r - l);
            let rest = below.add(run);
            let (symbols, others) = order.split_at(usize::from(codes.count[l & 15]));
            order = others;
            for &symbol in symbols {
                let first = (1 << 30 | (l as u32) << 24 | u32::from(symbol)) as i32;
                let first = _mm256_set1_epi32(first);
                let mut i = 0;
                loop {
                    let slots = if MORE {
                        let rest = _mm256_loadu_si256(rest.add(i).cast());
                        _mm256_add_epi32(_mm256_shuffle_epi8(rest, up), first)
                    } else {
                        first
                    };
                    _mm256_storeu_si256(to.add(i).cast(), slots);
                    i += 8;
                    if i >= run {
                        break;
                    }
                }
                to = to.add(run);
            }
        }
    }
}

/// Where a stream is. Streams are read from their end towards their start.
#[repr(C)]
#[derive(Clone, Copy)]
struct At {
    /// The eight bytes at `ip`, less the `used` bits on top, which are gone.
    word: u64,
    ip: *const u8,
    op: *mut u8,
    /// Below 8 between groups.
    used: u64,
}

struct Stream<'a> {
    at: At,
    start: *const u8,
    end: *mut u8,
    /// Zero bits in front of the first byte, of a stream shorter than a word.
    pad: u64,
    _borrows: core::marker::PhantomData<(&'a [u8], &'a mut [u8])>,
}

/// Fewer groups than this are left to [`Wide::finish`].
const LIVE: usize = 3;

impl<'a> Stream<'a> {
    /// `None` if there is no end mark: the highest one bit of the last byte.
    #[inline(always)]
    fn new(src: &'a [u8], dst: &'a mut [u8], short: &'a mut [u8; 8]) -> Option<Self> {
        let last = *src.last()?;
        if last == 0 {
            return None;
        }
        let (src, pad) = if src.len() < 8 {
            short[8 - src.len()..].copy_from_slice(src);
            (&short[..], 64 - 8 * src.len() as u64)
        } else {
            (src, 0)
        };
        let mut window = src.len() - 8;
        let mut used = u64::from(last.leading_zeros()) + 1;
        if used == 8 && window > 0 {
            window -= 1;
            used = 0;
        }
        let word = crate::simd::load_u64_le(src, window);
        let out = dst.as_mut_ptr_range();
        Some(Self {
            at: At {
                word: word << used,
                // From all of `src`, not from the window: `ip` moves below it.
                ip: src.as_ptr().wrapping_add(window),
                op: out.start,
                used,
            },
            start: src.as_ptr(),
            end: out.end,
            pad,
            _borrows: core::marker::PhantomData,
        })
    }

    /// Groups of `lookups` that surely fit both ends: a group takes 7 bytes of
    /// input or fewer and reads 8 below `ip`; it gives 3 symbols a lookup or
    /// fewer, and the last lookup writes four bytes.
    #[inline(always)]
    fn groups(&self, lookups: usize) -> usize {
        if self.at.used >= 8 {
            return 0;
        }
        let input = (self.at.ip as usize - self.start as usize).saturating_sub(8) / 7;
        let output = (self.end as usize - self.at.op as usize).saturating_sub(1);
        input.min(output / (3 * lookups))
    }

    /// At the end: every symbol wanted, from every bit there was?
    #[inline(always)]
    fn verdict(&self, ip: *const u8, op: *mut u8, used: u64) -> Result<(), Error> {
        let bits = 8 * (ip as u64 - self.start as u64) + 64;
        if op == self.end && used + self.pad == bits {
            Ok(())
        } else {
            Err(Error::Corruption)
        }
    }
}

#[repr(C)]
struct Lanes {
    at: [At; 4],
    /// 64 less the table's bits.
    shift: u64,
}

// REGISTERS, for the whole loop:
//   r8..r11   each lane's word         r12..r15  its `op << 6 | used`
//   rdi  table    rbx  64 - bits    rbp  6    rax  groups to go
//   rcx rdx rsi   scratch           [rsp + 8 * lane]  its ip
//
// `op << 6 | used`: a slot's top byte is `bits | symbols << 6`, so adding it
// moves both at once. (This module needs `std`, so it runs in a program, whose
// addresses have 56 bits at most. A kernel's would lose their top bits here.)
//
// `rbx` and `rbp` are loaded, and `6` as 32 bits: after a 64-bit `mov` of an
// immediate, Golden Cove takes two cycles more for every shift by it. C's loop
// pays that, once a symbol.

/// One lookup in one lane.
macro_rules! lookup {
    ($word:literal, $acc:literal) => {
        concat!(
            "shrx rcx, ",
            $word,
            ", rbx\n",
            "mov edx, [rdi + rcx*4]\n",
            "movzx ecx, byte ptr [rdi + rcx*4 + 3]\n",
            "shrx rsi, ",
            $acc,
            ", rbp\n",
            "shlx ",
            $word,
            ", ",
            $word,
            ", rcx\n",
            "add ",
            $acc,
            ", rcx\n",
            "mov [rsi], edx\n",
        )
    };
}
macro_rules! lookups {
    () => {
        concat!(
            lookup!("r8", "r12"),
            lookup!("r9", "r13"),
            lookup!("r10", "r14"),
            lookup!("r11", "r15")
        )
    };
}

/// Fill a word up from the eight bytes BELOW its window, whose address has been
/// known since the last refill; then drop the whole bytes used. `used` is the
/// number of empty bits, 63 at most: shifting by one and then by `63 - used`
/// puts the new ones right under the old.
macro_rules! refill {
    ($word:literal, $acc:literal, $lane:literal) => {
        concat!(
            "mov rsi, [rsp + 8*",
            $lane,
            "]\n",
            "mov rcx, [rsi - 8]\n",
            "shr rcx, 1\n",
            "mov rdx, ",
            $acc,
            "\n",
            "not rdx\n",
            "shrx rcx, rcx, rdx\n",
            "or ",
            $word,
            ", rcx\n",
            "mov rdx, ",
            $acc,
            "\n",
            "and edx, 0x38\n",
            "shr edx, 3\n",
            "sub rsi, rdx\n",
            "mov [rsp + 8*",
            $lane,
            "], rsi\n",
            "and ",
            $acc,
            ", -0x39\n",
        )
    };
}
macro_rules! enter {
    ($word:literal, $acc:literal, $lane:literal) => {
        concat!(
            "mov ",
            $word,
            ", [rsi + 32*",
            $lane,
            "]\n",
            "mov ",
            $acc,
            ", [rsi + 32*",
            $lane,
            " + 16]\n",
            "shl ",
            $acc,
            ", 6\n",
            "or ",
            $acc,
            ", [rsi + 32*",
            $lane,
            " + 24]\n",
        )
    };
}
macro_rules! leave {
    ($word:literal, $acc:literal, $lane:literal) => {
        concat!(
            "pop qword ptr [rsi + 32*",
            $lane,
            " + 8]\n",
            "mov [rsi + 32*",
            $lane,
            "], ",
            $word,
            "\n",
            "mov ecx, ",
            $acc,
            "d\n",
            "and ecx, 63\n",
            "mov [rsi + 32*",
            $lane,
            " + 24], rcx\n",
            "shr ",
            $acc,
            ", 6\n",
            "mov [rsi + 32*",
            $lane,
            " + 16], ",
            $acc,
            "\n",
        )
    };
}

/// The loop, with the lookups of one group.
macro_rules! groups {
    ($slots:expr, $lanes:expr, $groups:expr, $($lookups:expr),*) => {
        core::arch::asm!(
            "push rbx",
            "push rbp",
            "push rsi",
            enter!("r8", "r12", "0"),
            enter!("r9", "r13", "1"),
            enter!("r10", "r14", "2"),
            enter!("r11", "r15", "3"),
            "push qword ptr [rsi + 32*3 + 8]",
            "push qword ptr [rsi + 32*2 + 8]",
            "push qword ptr [rsi + 32*1 + 8]",
            "push qword ptr [rsi + 32*0 + 8]",
            "mov rbx, [rsi + 128]",
            "mov ebp, 6",
            ".p2align 6",
            "2:",
            $($lookups,)*
            refill!("r8", "r12", "0"),
            refill!("r9", "r13", "1"),
            refill!("r10", "r14", "2"),
            refill!("r11", "r15", "3"),
            "dec rax",
            "jnz 2b",
            "mov rsi, [rsp + 32]",
            leave!("r8", "r12", "0"),
            leave!("r9", "r13", "1"),
            leave!("r10", "r14", "2"),
            leave!("r11", "r15", "3"),
            "pop rsi",
            "pop rbp",
            "pop rbx",
            in("rdi") $slots,
            inout("rsi") $lanes => _,
            inout("rax") $groups => _,
            out("rcx") _,
            out("rdx") _,
            out("r8") _,
            out("r9") _,
            out("r10") _,
            out("r11") _,
            out("r12") _,
            out("r13") _,
            out("r14") _,
            out("r15") _,
        )
    };
}

/// Decode `groups` groups in all four lanes: five lookups and a refill, or four
/// if the table has more than 11 bits.
///
/// # Safety
/// The CPU has BMI2. `slots` is a ready table of `64 - lanes.shift` bits, 13 or
/// fewer. `groups >= 1`, and every lane is a stream, `used` below 8, with
/// [`Stream::groups`] at least that. Two lanes may be the same.
#[target_feature(enable = "bmi2")]
unsafe fn run(slots: *const u32, lanes: &mut Lanes, groups: usize) {
    const { assert!(core::mem::offset_of!(Lanes, shift) == 128) };
    const { assert!(core::mem::offset_of!(At, ip) == 8) };
    const { assert!(core::mem::offset_of!(At, op) == 16) };
    const { assert!(core::mem::offset_of!(At, used) == 24) };
    // SAFETY: by the contract above every load and store is inside a stream, its
    // output or the table. rbx, rbp and the stack are put back; everything else
    // is declared.
    unsafe {
        if lanes.shift >= 64 - 11 {
            groups!(
                slots,
                lanes,
                groups,
                lookups!(),
                lookups!(),
                lookups!(),
                lookups!(),
                lookups!()
            );
        } else {
            groups!(
                slots,
                lanes,
                groups,
                lookups!(),
                lookups!(),
                lookups!(),
                lookups!()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{set_hufasm_arm, width, Wide};
    use crate::huffman::{table_from_weights, Tables, WIDE_OVER_X2};
    use crate::{
        compress, compress_using_dict, decompress_using_dict, decompress_with_limit,
        DecompressOptions, Decompressor, Dictionary, Error,
    };
    use alloc::vec::Vec;

    /// Is this a CPU the module is for? Asked of the CPU, so that a [`width`]
    /// that always declines fails here and does not skip the tests.
    fn cpu() -> bool {
        if !super::supported() {
            std::eprintln!("SKIPPED: no AVX2 and BMI2 here");
            return false;
        }
        assert!(is_x86_feature_detected!("avx2") && width(super::MIN_DST, 1).is_some());
        true
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: usize) -> usize {
            ((self.next() >> 11) % n as u64) as usize
        }
    }

    /// A tree at random: weights, how many of them, the longest code's length.
    fn tree(r: &mut Rng) -> ([u8; 256], usize, u8) {
        let symbols = match r.below(4) {
            0 => 2 + r.below(6),
            1 => 2 + r.below(60),
            2 => 256,
            _ => 2 + r.below(255),
        };
        // Split a leaf until there are enough: any one, or one of the last few
        // for a lopsided tree.
        let near = [usize::MAX, 4, 1][r.below(3)];
        let mut lens = alloc::vec![1u8, 1];
        while lens.len() < symbols {
            let mut i = lens.len() - 1 - r.below(lens.len().min(near));
            if lens[i] == 11 {
                i = lens.iter().position(|&l| l < 11).unwrap();
            }
            lens[i] += 1;
            lens.push(lens[i]);
        }
        let log = *lens.iter().max().unwrap();
        let mut free: Vec<usize> = (0..256).collect();
        free.truncate(lens.len().max(1 + r.below(256)));
        let mut weights = [0u8; 256];
        for l in lens {
            weights[free.swap_remove(r.below(free.len()))] = log + 1 - l;
        }
        let n = weights.iter().rposition(|&w| w > 0).unwrap() + 1;
        (weights, n, log)
    }

    /// What the format says: for every `log` bits the symbol they start with
    /// and its length.
    fn by_definition(weights: &[u8; 256], log: u8) -> Vec<(u8, u8)> {
        let mut slots = Vec::new();
        for w in 1..=log {
            for s in (0..=255u8).filter(|&s| weights[usize::from(s)] == w) {
                slots.resize(slots.len() + (1 << (w - 1)), (s, log + 1 - w));
            }
        }
        assert_eq!(slots.len(), 1 << log);
        slots
    }

    /// A stream is written backwards, and ends with a one bit.
    fn encode(data: &[u8], slots: &[(u8, u8)]) -> Vec<u8> {
        let log = slots.len().ilog2() as usize;
        let mut codes = [(0usize, 0u8); 256];
        for (i, &(s, l)) in slots.iter().enumerate().rev() {
            codes[usize::from(s)] = (i >> (log - usize::from(l)), l);
        }
        let (mut out, mut word, mut n) = (Vec::new(), 0usize, 0);
        let last = core::iter::once((1, 1));
        for (code, l) in data
            .iter()
            .rev()
            .map(|&s| codes[usize::from(s)])
            .chain(last)
        {
            word |= code << n;
            n += l;
            while n >= 8 {
                out.push(word as u8);
                word >>= 8;
                n -= 8;
            }
        }
        if n > 0 {
            out.push(word as u8);
        }
        out
    }

    #[test]
    fn a_table_is_what_it_stands_for() {
        if !cpu() {
            return;
        }
        let mut r = Rng(0x9E37_79B9_7F4A_7C15);
        let mut wide = Wide::NONE;
        for round in 0..300 {
            let (weights, n, log) = tree(&mut r);
            let one = by_definition(&weights, log);
            for bits in 11..=13u8 {
                wide.build(&weights, n, log, bits).unwrap();
                for (i, &slot) in wide.slots().iter().enumerate() {
                    let (mut want, mut used) = (0u32, 0);
                    for k in 0..3 {
                        let rest = (i << used) & ((1 << bits) - 1);
                        let (symbol, l) = one[rest >> (bits - log)];
                        if used + l > bits {
                            break;
                        }
                        used += l;
                        want = (want & 0xFF_FFFF)
                            | u32::from(symbol) << (8 * k)
                            | (u32::from(used) | (k + 1) << 6) << 24;
                    }
                    assert_eq!(slot, want, "round {round}, {bits} bits, slot {i}");
                }
            }
            // Codes that do not fill a table exactly must not make one: the
            // build writes without looking.
            let mut bad = weights;
            let i = r.below(256);
            bad[i] = (bad[i] + 1 + r.below(15) as u8) & 15;
            assert!(wide.build(&bad, 256, log, 11).is_err(), "round {round}");
            assert!(!wide.ready());
            assert!(wide.decode1(&[1], &mut []).is_err());
        }
    }

    /// Against the Rust decoder: the same bytes for a good stream, the same
    /// verdict for a bad one, whatever the width.
    #[test]
    fn streams_decode_as_in_rust() {
        if !cpu() {
            return;
        }
        let mut r = Rng(0x2545_F491_4F6C_DD1D);
        let mut wide = Wide::NONE;
        let (mut good, mut bad) = (0, 0);
        for round in 0..1500 {
            let (weights, n, log) = tree(&mut r);
            let slots = by_definition(&weights, log);
            let oracle = table_from_weights(None, &mut weights.clone(), n - 1, false).unwrap();
            // 10 or more, for four quarters with something in each.
            let len = 10 + r.below([60, 700, 9000][round % 3]);
            let quarter = len.div_ceil(4);
            // Long codes in some quarters and short ones in others: the streams
            // end at different times.
            let from = [0; 4].map(|_| r.below(slots.len()));
            let data: Vec<u8> = (0..len)
                .map(|i| slots[from[i / quarter] + r.below(slots.len() - from[i / quarter])].0)
                .collect();
            let mut z: Vec<Vec<u8>> = data.chunks(quarter).map(|d| encode(d, &slots)).collect();
            for _ in 0..r.below(3) {
                let z = &mut z[r.below(4)];
                let at = r.below(z.len());
                match r.below(3) {
                    0 => z[at] ^= 1 << r.below(8),
                    1 => z.truncate(at.max(1)),
                    _ => z.insert(0, 0x5A),
                }
            }
            let mut want = alloc::vec![0u8; len];
            let mut ok = true;
            for (z, d) in z.iter().zip(want.chunks_mut(quarter)) {
                ok &= oracle.decode_stream(z, d).is_ok();
            }
            *if ok { &mut good } else { &mut bad } += 1;
            for bits in 11..=13 {
                wide.build(&weights, n, log, bits).unwrap();
                let mut got = alloc::vec![0u8; len];
                let mut parts = got.chunks_mut(quarter);
                let dst = [0; 4].map(|_| parts.next().unwrap());
                let src = [0, 1, 2, 3].map(|i| &z[i][..]);
                assert_eq!(wide.decode4(src, dst).is_ok(), ok, "round {round}, {bits}");
                assert!(!ok || got == want, "round {round}, {bits} bits");
                let mut one = alloc::vec![0u8; quarter];
                assert_eq!(
                    wide.decode1(&z[0], &mut one),
                    oracle.decode_stream(&z[0], &mut want[..quarter]),
                    "round {round}, {bits} bits, one stream"
                );
                assert!(!ok || one == want[..quarter]);
            }
        }
        assert!(good > 400 && bad > 400, "{good} good, {bad} bad");
    }

    /// Streams with far more symbols than are wanted. Then nothing but the
    /// output's end stops the loop: with codes of one bit it could go on for
    /// thousands of bytes. A good stream never tests that bound, because its
    /// input runs out first.
    #[test]
    fn a_stream_too_long_stays_in_its_output() {
        if !cpu() {
            return;
        }
        const GAP: usize = 64;
        let mut r = Rng(0xA076_1D64_78BD_642F);
        let mut weights = [0u8; 256];
        weights[..4].copy_from_slice(&[3, 2, 1, 1]);
        let slots = by_definition(&weights, 3);
        let mut wide = Wide::NONE;
        for bits in 11..=13 {
            wide.build(&weights, 4, 3, bits).unwrap();
            // Every slot has three symbols here. 45, 90 and 48 are whole groups
            // of five and four lookups: there the loop's last store ends one
            // byte past the output if the bound is off by one.
            for quarter in [1, 5, 12, 13, 45, 46, 48, 90, 100, 256, 400] {
                // Bit `i`: stream `i` is too long.
                for long in 0..16u8 {
                    let z = [0u8, 1, 2, 3].map(|i| {
                        if long >> i & 1 == 1 {
                            let mut z: Vec<u8> = (0..4096).map(|_| r.next() as u8).collect();
                            z[4095] |= 1;
                            z
                        } else {
                            let data: Vec<u8> = (0..quarter).map(|_| r.below(4) as u8).collect();
                            encode(&data, &slots)
                        }
                    });
                    let mut out = alloc::vec![0xAAu8; 4 * (quarter + GAP) + (32 << 10)];
                    let mut parts = out.chunks_mut(quarter + GAP);
                    let dst = [0; 4].map(|_| &mut parts.next().unwrap()[..quarter]);
                    let src = [0, 1, 2, 3].map(|i| &z[i][..]);
                    let ok = wide.decode4(src, dst).is_ok();
                    assert_eq!(ok, long == 0, "{bits} bits, {quarter}, {long:04b}");
                    let one = 4 * (quarter + GAP);
                    let ok = wide.decode1(&z[0], &mut out[one..one + quarter]).is_ok();
                    assert_eq!(ok, long & 1 == 0, "{bits} bits, {quarter}, one stream");
                    let gaps = out.chunks(quarter + GAP).take(5).map(|c| &c[quarter..]);
                    assert!(
                        gaps.flatten().all(|&b| b == 0xAA)
                            && out[one + quarter..].iter().all(|&b| b == 0xAA),
                        "{bits} bits, {quarter}, {long:04b}: wrote past an output"
                    );
                }
            }
        }
    }

    /// A dictionary's tree comes as X1 and X2, stretched to 11 bits. The table
    /// made from those is the one its weights would have given.
    #[test]
    fn a_table_from_a_dictionarys_is_the_same() {
        if !cpu() {
            return;
        }
        let mut r = Rng(0xE703_7ED1_A0B4_28DB);
        let mut want = Wide::NONE;
        for round in 0..200 {
            let (weights, n, log) = tree(&mut r);
            for bits in 11..=13 {
                want.build(&weights, n, log, bits).unwrap();
                for x2 in [false, true] {
                    let mut t = table_from_weights(None, &mut weights.clone(), n - 1, x2).unwrap();
                    // X2 is kept while a new table would cost more than it gains.
                    t.ensure(Tables::Wide(bits), WIDE_OVER_X2 - 1).unwrap();
                    assert_eq!(t.wide().ready(), !x2, "round {round}");
                    t.ensure(Tables::Wide(bits), WIDE_OVER_X2).unwrap();
                    assert!(
                        t.wide().slots() == want.slots(),
                        "round {round}, {bits} bits"
                    );
                }
            }
        }
    }

    /// Letters with a skew that changes, some matches between them.
    fn text(r: &mut Rng, n: usize) -> Vec<u8> {
        let mut v = Vec::new();
        while v.len() < n {
            let (first, spread) = (r.below(200), 1 + r.below(56));
            for _ in 0..r.below(9_000) {
                v.push((first + r.below(spread) * r.below(spread) / spread) as u8);
            }
            if v.len() > 5_000 {
                let at = r.below(v.len() - 3_000);
                v.extend_from_within(at..at + 40 + r.below(2_000));
            }
        }
        v.truncate(n);
        v
    }

    fn stream(z: &[u8]) -> Result<Vec<u8>, Error> {
        let (mut d, mut out, mut buf) = (Decompressor::new(), Vec::new(), [0u8; 4096]);
        let mut i = 0;
        loop {
            let e = (i + 5000).min(z.len());
            let st = d.stream(&z[i..e], &mut buf, e == z.len())?;
            i += st.input_consumed;
            out.extend_from_slice(&buf[..st.output_produced]);
            if st.done {
                return Ok(out);
            }
            if st.input_consumed == 0 && st.output_produced == 0 {
                return Err(Error::UnexpectedEof);
            }
        }
    }

    /// `f` with every width, with the choice there is in a release, and with
    /// the Rust decoder: one answer.
    fn all<T: PartialEq + core::fmt::Debug>(f: impl Fn() -> T) -> T {
        set_hufasm_arm(255);
        let want = f();
        for arm in [11, 12, 13, 0] {
            set_hufasm_arm(arm);
            assert!(f() == want, "arm {arm}");
        }
        want
    }

    #[test]
    fn frames_decode_as_in_rust() {
        cpu();
        let mut r = Rng(0xD1B5_4A32_D192_ED03);
        let opts = DecompressOptions {
            force_ignore_checksum: true,
            ..Default::default()
        };
        let hist = text(&mut r, 30_000);
        let dict = Dictionary::raw(hist);
        let mut frames = Vec::new();
        for (n, level) in [
            (900, 1),
            (5_000, 3),
            (20_000, 1),
            (70_000, 9),
            (300_000, 1),
            (300_000, 19),
        ] {
            let src = text(&mut r, n);
            let z = compress(&src, level).unwrap();
            assert!(all(|| decompress_with_limit(&z, opts, n)).as_deref() == Ok(&src[..]));
            assert!(all(|| stream(&z)).as_deref() == Ok(&src[..]));
            let zd = compress_using_dict(&src, &dict, level).unwrap();
            assert!(all(|| decompress_using_dict(&zd, &dict)).as_deref() == Ok(&src[..]));
            frames.push((z, n));
        }
        let (mut good, mut bad) = (0, 0);
        for _ in 0..600 {
            let (z, n) = &frames[r.below(4)];
            let mut z = z.clone();
            for _ in 0..1 + r.below(3) {
                let at = r.below(z.len());
                z[at] ^= 1 << r.below(8);
            }
            let ok = all(|| decompress_with_limit(&z, opts, *n)).is_ok();
            *if ok { &mut good } else { &mut bad } += 1;
        }
        // Many are still good: a flipped bit often makes another code of the
        // same length.
        assert!(good > 100 && bad > 100, "{good} good, {bad} bad");
    }
}
